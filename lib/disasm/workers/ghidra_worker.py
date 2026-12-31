"""Tern / omp Ghidra 12+ worker: drives one PyGhidra program over an NDJSON v2 socket protocol.

Launched as `ghidra_worker.py --socket PATH` (Unix socket) or `ghidra_worker.py --port-file PATH`
(loopback TCP; the bound port is written atomically to PATH). The supervisor connects, sends
`{"token": $OMP_DISASM_WORKER_TOKEN}` as its first line, then speaks:

Request:   {"id": int, "method": str, "params": dict}
Interrupt: {"interrupt": int}
Response:  {"id", "ok": true, "result", "dirty"} | {"id", "ok": false, "error": {"type", "message"}}

A dropped connection does not close the program: the supervisor reconnects after a restart.
With no connection for `_ORPHAN_S` the worker saves and exits.
"""

import _thread
import ast
import bisect
import hashlib
import io
import json
import os
import queue
import re
import signal
import socket
import struct
import sys
import threading
import time
import traceback
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path


def _listen():
    """Bind the protocol listener before the slow JVM start so the supervisor can connect at once."""
    args = sys.argv[1:]
    if len(args) == 2 and args[0] == "--socket":
        try:
            os.unlink(args[1])
        except FileNotFoundError:
            pass
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.bind(args[1])
        sock.listen(4)
        return sock
    if len(args) == 2 and args[0] == "--port-file":
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.bind(("127.0.0.1", 0))
        sock.listen(4)
        tmp = args[1] + ".tmp"
        with open(tmp, "w") as f:
            f.write(str(sock.getsockname()[1]))
        os.replace(tmp, args[1])
        return sock
    raise SystemExit("usage: ghidra_worker.py --socket PATH | --port-file PATH")


_TOKEN = os.environ.pop("OMP_DISASM_WORKER_TOKEN", "")
_listener = _listen()

# Set by SIGTERM: the main loop saves and exits once the running request (if any) finishes.
_terminate = False


def _on_sigterm(signum, frame):
    global _terminate
    _terminate = True


# SIGTERM must not kill us mid-request or mid-save: it only asks the main loop to save and exit
# at the next request boundary. -Xrs keeps the JVM from replacing this disposition when it starts.
signal.signal(signal.SIGTERM, _on_sigterm)

import jpype  # noqa: E402
import pyghidra  # noqa: E402
from pyghidra.launcher import HeadlessPyGhidraLauncher  # noqa: E402

PROJECT = None
PROGRAM = None
CONSUMER = None
FLAT = None
MONITOR = None
DECOMP = None
NS = {}

_EXEC_FILE = "<ghidra-exec>"
_OVERVIEW_ENTRY_LIMIT = 50
_JAVA_READY = False
_DATABASE_PATH = None
_GHIDRA_VERSION = "12"
_BINARY_SHA256 = None

# Cached linear disassembly virtual-row index; cleared on any mutation.
_LINEAR_CACHE = None

# Patched bytes tracked in-session: ea -> (original_byte, patched_byte).
_PATCHED_BYTES = {}

# Fallback in-memory item colors when Ghidra property map is unavailable: ea -> 0xRRGGBB.
_ITEM_COLORS = {}

# Loaded external GDT type library names in this session.
_LOADED_TYPE_LIBS = set()

# Row kind tags stored compactly in the linear index.
_ROW_SEG_HEADER = 0
_ROW_FUNC_HEADER = 1
_ROW_ANTERIOR = 2
_ROW_LABEL = 3
_ROW_INSN = 4
_ROW_DATA = 5
_ROW_FOLDED = 6
_ROW_POSTERIOR = 7

_C_KEYWORDS = frozenset({
    "auto", "break", "case", "const", "continue", "default", "do",
    "else", "enum", "extern", "for", "goto", "if",
    "inline", "register", "restrict", "return",
    "sizeof", "static", "struct", "switch", "typedef", "union",
    "volatile", "while", "true", "false",
    "NULL", "nullptr",
})
_C_TYPE_WORDS = frozenset({
    "void", "bool", "_Bool", "char", "short", "int", "long", "signed", "unsigned",
    "float", "double", "int8_t", "uint8_t", "int16_t", "uint16_t", "int32_t", "uint32_t",
    "int64_t", "uint64_t", "size_t", "ssize_t", "ptrdiff_t", "intptr_t", "uintptr_t",
    "byte", "word", "dword", "qword", "uint", "ulong", "ushort", "uchar",
    "undefined", "undefined1", "undefined2", "undefined4", "undefined8", "undefined16",
    "code", "pointer", "BOOL", "BYTE", "WORD", "DWORD", "QWORD", "HANDLE", "PVOID", "LPVOID",
})
_ASM_KEYWORDS = frozenset({
    "ptr", "byte", "word", "dword", "qword", "oword", "tbyte", "fword",
    "xmmword", "ymmword", "zmmword", "short", "near", "far", "offset",
})
_ASM_CHUNK_RE = re.compile(
    r'("(?:\\.|[^"\\])*"|\'(?:\\.|[^\'\\])*\'|-?0x[0-9a-fA-F]+\b|\b[0-9][0-9a-fA-F]*[hH]\b|\b[0-9]+\b|[A-Za-z_.@?$][A-Za-z0-9_.@?$]*|\s+|.)'
)
_C_CHUNK_RE = re.compile(
    r'("(?:\\.|[^"\\])*"|\'(?:\\.|[^\'\\])*\'|0x[0-9a-fA-F]+[uUlL]*|\b[0-9]+[uUlL]*\b|[A-Za-z_][A-Za-z0-9_]*|::|->|<<|>>|<=|>=|==|!=|&&|\|\||\s+|.)'
)


def _strip_ctrl(text):
    """Strip any stray ASCII control bytes (< 0x20 except tab) from emitted token text."""
    s = str(text)
    if not s or all(ord(c) >= 0x20 or c == "\t" for c in s):
        return s
    return "".join(c for c in s if ord(c) >= 0x20 or c == "\t")


def _jclass_opt(name):
    """Load an optional Java class, returning None if unavailable."""
    try:
        return jpype.JClass(name)
    except Exception:
        return None


def _init_java():
    """Bind Java classes once, only after the launcher has started the JVM."""
    global _JAVA_READY, MONITOR, _GHIDRA_VERSION
    global ConsoleTaskMonitor, TaskMonitorAdapter, ProjectLocator, FlatProgramAPI
    global GhidraProgramUtilities, DecompInterface, SourceType, RefType, CommentType
    global DefinedStringIterator, StringDataInstance, FunctionSignatureParser
    global ApplyFunctionSignatureCmd, DataTypeParser, AllowedDataTypes
    global DataUtilities, ClearDataMode, DisassembleCommand, CreateFunctionCmd
    global AutoAnalysisManager, BasicBlockModel, CodeUnitFormat, AddressSet
    global Register, Scalar, Address, Instruction, Data
    global Structure, Union, EnumDataType, TypeDef, PointerDataType, ArrayDataType
    global ByteDataType, WordDataType, DWordDataType, QWordDataType, StringDataType
    global Undefined, DataTypeConflictHandler, HighFunctionDBUtil
    global ClangToken, ClangLine, ClangFuncNameToken, ClangVariableToken
    global ClangTypeToken, ClangFieldToken, ClangCommentToken, ClangLabelToken
    global ClangOpToken, ClangSyntaxToken, ClangBreak, DecompilerUtils
    global CParser, ClearCmd, ClearOptions, DemanglerUtil, Application
    global UnicodeDataType, Unicode32DataType, PascalString255DataType
    global PascalStringDataType, PascalUnicodeDataType
    global TerminatedStringDataType, TerminatedUnicodeDataType, TerminatedUnicode32DataType
    global FloatDataType, DoubleDataType, AlignmentDataType
    global UnsignedInteger16DataType, Undefined16DataType
    global Assemblers, DeleteFunctionCmd, LocalVariableImpl, VariableStorage
    global CallDepthChangeInfo, FileDataTypeManager, JavaFile
    global OriginalFileExporter, BinaryExporter
    if _JAVA_READY:
        return
    ConsoleTaskMonitor = _jclass_opt("ghidra.util.task.ConsoleTaskMonitor")
    TaskMonitorAdapter = jpype.JClass("ghidra.util.task.TaskMonitorAdapter")
    ProjectLocator = jpype.JClass("ghidra.framework.model.ProjectLocator")
    FlatProgramAPI = jpype.JClass("ghidra.program.flatapi.FlatProgramAPI")
    GhidraProgramUtilities = jpype.JClass("ghidra.program.util.GhidraProgramUtilities")
    DecompInterface = jpype.JClass("ghidra.app.decompiler.DecompInterface")
    SourceType = jpype.JClass("ghidra.program.model.symbol.SourceType")
    RefType = jpype.JClass("ghidra.program.model.symbol.RefType")
    CommentType = jpype.JClass("ghidra.program.model.listing.CommentType")
    DefinedStringIterator = jpype.JClass("ghidra.program.util.DefinedStringIterator")
    StringDataInstance = jpype.JClass("ghidra.program.model.data.StringDataInstance")
    FunctionSignatureParser = jpype.JClass("ghidra.app.util.parser.FunctionSignatureParser")
    ApplyFunctionSignatureCmd = jpype.JClass("ghidra.app.cmd.function.ApplyFunctionSignatureCmd")
    DataTypeParser = jpype.JClass("ghidra.util.data.DataTypeParser")
    AllowedDataTypes = jpype.JClass("ghidra.util.data.DataTypeParser$AllowedDataTypes")
    DataUtilities = jpype.JClass("ghidra.program.model.data.DataUtilities")
    ClearDataMode = jpype.JClass("ghidra.program.model.data.DataUtilities$ClearDataMode")
    DisassembleCommand = jpype.JClass("ghidra.app.cmd.disassemble.DisassembleCommand")
    CreateFunctionCmd = jpype.JClass("ghidra.app.cmd.function.CreateFunctionCmd")
    AutoAnalysisManager = jpype.JClass("ghidra.app.plugin.core.analysis.AutoAnalysisManager")
    BasicBlockModel = jpype.JClass("ghidra.program.model.block.BasicBlockModel")
    CodeUnitFormat = jpype.JClass("ghidra.program.model.listing.CodeUnitFormat")
    AddressSet = jpype.JClass("ghidra.program.model.address.AddressSet")
    Register = jpype.JClass("ghidra.program.model.lang.Register")
    Scalar = jpype.JClass("ghidra.program.model.scalar.Scalar")
    Address = jpype.JClass("ghidra.program.model.address.Address")
    Instruction = jpype.JClass("ghidra.program.model.listing.Instruction")
    Data = jpype.JClass("ghidra.program.model.listing.Data")
    Structure = jpype.JClass("ghidra.program.model.data.Structure")
    Union = jpype.JClass("ghidra.program.model.data.Union")
    EnumDataType = jpype.JClass("ghidra.program.model.data.Enum")
    TypeDef = jpype.JClass("ghidra.program.model.data.TypeDef")
    PointerDataType = jpype.JClass("ghidra.program.model.data.PointerDataType")
    ArrayDataType = jpype.JClass("ghidra.program.model.data.ArrayDataType")
    ByteDataType = jpype.JClass("ghidra.program.model.data.ByteDataType")
    WordDataType = jpype.JClass("ghidra.program.model.data.WordDataType")
    DWordDataType = jpype.JClass("ghidra.program.model.data.DWordDataType")
    QWordDataType = jpype.JClass("ghidra.program.model.data.QWordDataType")
    StringDataType = jpype.JClass("ghidra.program.model.data.StringDataType")
    Undefined = jpype.JClass("ghidra.program.model.data.Undefined")
    DataTypeConflictHandler = jpype.JClass("ghidra.program.model.data.DataTypeConflictHandler")
    HighFunctionDBUtil = _jclass_opt("ghidra.program.model.pcode.HighFunctionDBUtil")
    ClangToken = _jclass_opt("ghidra.app.decompiler.ClangToken")
    ClangLine = _jclass_opt("ghidra.app.decompiler.ClangLine")
    ClangFuncNameToken = _jclass_opt("ghidra.app.decompiler.ClangFuncNameToken")
    ClangVariableToken = _jclass_opt("ghidra.app.decompiler.ClangVariableToken")
    ClangTypeToken = _jclass_opt("ghidra.app.decompiler.ClangTypeToken")
    ClangFieldToken = _jclass_opt("ghidra.app.decompiler.ClangFieldToken")
    ClangCommentToken = _jclass_opt("ghidra.app.decompiler.ClangCommentToken")
    ClangLabelToken = _jclass_opt("ghidra.app.decompiler.ClangLabelToken")
    ClangOpToken = _jclass_opt("ghidra.app.decompiler.ClangOpToken")
    ClangSyntaxToken = _jclass_opt("ghidra.app.decompiler.ClangSyntaxToken")
    ClangBreak = _jclass_opt("ghidra.app.decompiler.ClangBreak")
    DecompilerUtils = _jclass_opt("ghidra.app.decompiler.component.DecompilerUtils")
    CParser = _jclass_opt("ghidra.app.util.cparser.C.CParser")
    ClearCmd = _jclass_opt("ghidra.app.plugin.core.clear.ClearCmd")
    ClearOptions = _jclass_opt("ghidra.app.plugin.core.clear.ClearOptions")
    DemanglerUtil = _jclass_opt("ghidra.app.util.demangler.DemanglerUtil")
    Application = _jclass_opt("ghidra.framework.Application")
    UnicodeDataType = _jclass_opt("ghidra.program.model.data.UnicodeDataType")
    Unicode32DataType = _jclass_opt("ghidra.program.model.data.Unicode32DataType")
    PascalString255DataType = _jclass_opt("ghidra.program.model.data.PascalString255DataType")
    PascalStringDataType = _jclass_opt("ghidra.program.model.data.PascalStringDataType")
    PascalUnicodeDataType = _jclass_opt("ghidra.program.model.data.PascalUnicodeDataType")
    TerminatedStringDataType = _jclass_opt("ghidra.program.model.data.TerminatedStringDataType")
    TerminatedUnicodeDataType = _jclass_opt("ghidra.program.model.data.TerminatedUnicodeDataType")
    TerminatedUnicode32DataType = _jclass_opt("ghidra.program.model.data.TerminatedUnicode32DataType")
    FloatDataType = _jclass_opt("ghidra.program.model.data.FloatDataType")
    DoubleDataType = _jclass_opt("ghidra.program.model.data.DoubleDataType")
    AlignmentDataType = _jclass_opt("ghidra.program.model.data.AlignmentDataType")
    UnsignedInteger16DataType = _jclass_opt("ghidra.program.model.data.UnsignedInteger16DataType")
    Undefined16DataType = _jclass_opt("ghidra.program.model.data.Undefined16DataType")
    Assemblers = _jclass_opt("ghidra.app.plugin.assembler.Assemblers")
    DeleteFunctionCmd = _jclass_opt("ghidra.app.cmd.function.DeleteFunctionCmd")
    LocalVariableImpl = _jclass_opt("ghidra.program.model.listing.LocalVariableImpl")
    VariableStorage = _jclass_opt("ghidra.program.model.listing.VariableStorage")
    CallDepthChangeInfo = _jclass_opt("ghidra.program.model.listing.CallDepthChangeInfo")
    FileDataTypeManager = _jclass_opt("ghidra.program.model.data.FileDataTypeManager")
    JavaFile = _jclass_opt("java.io.File")
    OriginalFileExporter = _jclass_opt("ghidra.app.util.exporter.OriginalFileExporter")
    BinaryExporter = _jclass_opt("ghidra.app.util.exporter.BinaryExporter")

    if ConsoleTaskMonitor is not None:
        MONITOR = ConsoleTaskMonitor()
    else:
        MONITOR = TaskMonitorAdapter(True)

    if Application is not None:
        try:
            ver = str(Application.getApplicationVersion()).strip()
            if ver:
                _GHIDRA_VERSION = ver
        except Exception:
            pass
    _JAVA_READY = True


def _clear_monitor():
    if MONITOR is not None:
        try:
            MONITOR.clearCancelled()
        except Exception:
            pass


def _invalidate_caches():
    global _LINEAR_CACHE
    _LINEAR_CACHE = None


# ---------------------------------------------------------------------------
# Shared helpers (also preloaded into the exec namespace)
# ---------------------------------------------------------------------------


def _program():
    if PROGRAM is None:
        raise RuntimeError("no Ghidra program open")
    return PROGRAM


def _iter(iterator):
    if iterator is None:
        return
    while iterator.hasNext():
        yield iterator.next()


def _text(lines):
    return "\n".join(str(line).expandtabs(4) for line in lines)


def _hex(ea):
    return f"0x{ea:x}"


def _regex(pattern):
    if not pattern:
        return None
    try:
        return re.compile(pattern, re.IGNORECASE)
    except re.error:
        return re.compile(re.escape(pattern), re.IGNORECASE)


def _address(ea):
    # JPype otherwise selects the int overload and rejects 64-bit Mach-O addresses.
    return FLAT.toAddr(jpype.JLong(int(ea)))


def _addr_ea(addr):
    return int(addr.getOffset()) & 0xFFFFFFFFFFFFFFFF


def _ram_blocks(program=None):
    """Return non-overlay, default-memory-space blocks sorted by start EA."""
    prog = program or _program()
    default_space = prog.getAddressFactory().getDefaultAddressSpace()
    blocks = []
    for block in prog.getMemory().getBlocks():
        if block.isOverlay():
            continue
        start = block.getStart()
        if start.getAddressSpace() != default_space:
            continue
        blocks.append(block)
    blocks.sort(key=lambda b: _addr_ea(b.getStart()))
    return blocks


def _all_blocks(program=None):
    """Return mapped RAM blocks (falling back to all blocks if none in default space)."""
    prog = program or _program()
    blocks = _ram_blocks(prog)
    if blocks:
        return blocks
    out = list(prog.getMemory().getBlocks())
    out.sort(key=lambda b: _addr_ea(b.getStart()))
    return out


def _seg_name(ea):
    block = _program().getMemory().getBlock(_address(ea))
    return str(block.getName()) if block is not None else ""


def _file_offset_of(address):
    try:
        info = _program().getMemory().getAddressSourceInfo(address)
        if info is not None:
            off = int(info.getFileOffset())
            if off >= 0:
                return off
    except Exception:
        pass
    return None


def _demangle(name):
    if not name or DemanglerUtil is None:
        return None
    try:
        demangled = DemanglerUtil.demangle(_program(), name)
        if demangled is not None:
            s = str(demangled.getSignature(False))
            if s and s != name:
                return s
    except Exception:
        pass
    return None


def _normalize_arch(program):
    proc = str(program.getLanguage().getProcessor()).strip().lower()
    bits = int(program.getDefaultPointerSize()) * 8
    if proc in ("x86", "x86-64", "x86_64", "amd64", "i386"):
        return "x86_64" if bits == 64 else "x86"
    if proc in ("aarch64", "arm64"):
        return "arm64"
    if proc.startswith("arm"):
        return "arm64" if bits == 64 else "arm"
    if proc.startswith("riscv"):
        return "riscv64" if bits == 64 else "riscv32"
    if proc.startswith("mips"):
        return "mips64" if bits == 64 else "mips"
    if proc.startswith("powerpc") or proc.startswith("ppc"):
        return "ppc64" if bits == 64 else "ppc"
    if proc:
        return proc
    return f"unknown{bits}"


def _normalize_format(program):
    raw = str(program.getExecutableFormat() or "").strip()
    low = raw.lower()
    bits = int(program.getDefaultPointerSize()) * 8
    if "mach-o" in low:
        return "Mach-O"
    if "elf" in low:
        return "ELF64" if bits == 64 else "ELF32"
    if "portable executable" in low or low == "pe":
        return "PE32+" if bits == 64 else "PE32"
    if "wasm" in low or "webassembly" in low:
        return "WebAssembly"
    return raw or "Raw"


def resolve(t):
    """Resolve a symbol name, "0x" address string or int ea to an int ea."""
    program = _program()
    if isinstance(t, bool):
        raise TypeError(f"invalid target: {t!r}")
    if isinstance(t, int):
        ea = t
    elif isinstance(t, str):
        s = t.strip()
        if s[:2].lower() != "0x":
            table = program.getSymbolTable()
            for name in (s, "_" + s):
                for symbol in table.getGlobalSymbols(name):
                    return _addr_ea(symbol.getAddress())
            try:
                ea = int(s, 16)
            except ValueError:
                raise LookupError(f"unknown symbol or address: {s}") from None
        else:
            try:
                ea = int(s, 16)
            except ValueError:
                raise LookupError(f"unknown symbol or address: {s}") from None
    else:
        raise TypeError(f"invalid target: {t!r}")
    if not program.getMemory().contains(_address(ea)):
        raise LookupError(f"unknown symbol or address: {_hex(ea)}")
    return ea


def _parse_ea_loose(val):
    """Parse an EA (int or hex string) without requiring memory containment."""
    if isinstance(val, bool):
        raise TypeError(f"invalid address: {val!r}")
    if isinstance(val, int):
        return val
    if isinstance(val, str):
        s = val.strip()
        return int(s, 16) if s.lower().startswith("0x") else int(s, 0)
    raise TypeError(f"invalid address: {val!r}")


def func(t):
    """The Ghidra function containing the target."""
    ea = resolve(t)
    f = _program().getFunctionManager().getFunctionContaining(_address(ea))
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    return f


def name_of(ea):
    """Name at int ea, or its hex address when unnamed."""
    symbol = _program().getSymbolTable().getPrimarySymbol(_address(ea))
    return str(symbol.getName()) if symbol is not None else _hex(ea)


def _func_name(address):
    f = _program().getFunctionManager().getFunctionContaining(address)
    return str(f.getName()) if f is not None else None


def _asm_lines(f):
    return [
        f"0x{_addr_ea(ins.getAddress()):x}  {ins}"
        for ins in _iter(_program().getListing().getInstructions(f.getBody(), True))
    ]


def asm(t):
    """Disassembly of the function containing the target."""
    return _text(_asm_lines(func(t)))


def _ensure_decomp():
    """Open and cache a DecompInterface for the current program."""
    global DECOMP
    if DECOMP is not None:
        return DECOMP, None
    decomp = DecompInterface()
    try:
        if not decomp.openProgram(_program()):
            msg = str(decomp.getLastMessage())
            decomp.dispose()
            return None, msg or "decompiler failed to open program"
    except BaseException as e:
        decomp.dispose()
        return None, str(e)
    DECOMP = decomp
    return DECOMP, None


def _can_decompile():
    decomp, _ = _ensure_decomp()
    return decomp is not None


def pseudocode(t):
    """Ghidra pseudocode of the function; falls back to disassembly."""
    f = func(t)
    start = _addr_ea(f.getEntryPoint())
    end = _addr_ea(f.getBody().getMaxAddress()) + 1
    header = f"// {f.getName()} @ 0x{start:x}-0x{end:x}"
    try:
        decomp, err = _ensure_decomp()
        if decomp is None:
            return _text([header, f"// decompiler unavailable: {err}; showing disassembly", *_asm_lines(f)])
        result = decomp.decompileFunction(f, 60, MONITOR)
        if not result.decompileCompleted():
            return _text([
                header,
                f"// decompilation failed: {result.getErrorMessage()}; showing disassembly",
                *_asm_lines(f),
            ])
        return _text([header, *str(result.getDecompiledFunction().getC()).splitlines()])
    except Exception as e:
        return _text([header, f"// decompiler unavailable: {e}; showing disassembly", *_asm_lines(f)])


def _xrefs_to(ea):
    return (
        ref for ref in _iter(_program().getReferenceManager().getReferencesTo(_address(ea)))
        if ref.getReferenceType() != RefType.FALL_THROUGH
    )


def _xref_count_to(address):
    cnt = 0
    for ref in _iter(_program().getReferenceManager().getReferencesTo(address)):
        if ref.getReferenceType() != RefType.FALL_THROUGH:
            cnt += 1
    return cnt


def _xrefs_from(t):
    ea = resolve(t)
    program = _program()
    address = _address(ea)
    f = program.getFunctionManager().getFunctionAt(address)
    sources = (
        (ins.getAddress() for ins in _iter(program.getListing().getInstructions(f.getBody(), True)))
        if f is not None else (address,)
    )
    for source in sources:
        for ref in program.getReferenceManager().getReferencesFrom(source):
            if ref.getReferenceType() != RefType.FALL_THROUGH:
                yield ref


def xrefs_to(t):
    """Cross-references to the target: [{"from", "type", "func"}]."""
    return [
        {"from": _addr_ea(ref.getFromAddress()), "type": str(ref.getReferenceType()),
         "func": _func_name(ref.getFromAddress())}
        for ref in _xrefs_to(resolve(t))
    ]


def xrefs_from(t):
    """Cross-references from the target (whole body for a function start): [{"to", "type", "func"}]."""
    return [
        {"to": _addr_ea(ref.getToAddress()), "type": str(ref.getReferenceType()),
         "func": _func_name(ref.getToAddress())}
        for ref in _xrefs_from(t)
    ]


def _unique(names):
    return list(dict.fromkeys(name for name in names if name))


def callers(t):
    """Unique names of functions calling or jumping to the target."""
    return _unique(
        _func_name(ref.getFromAddress()) for ref in _xrefs_to(resolve(t))
        if ref.getReferenceType().isCall() or ref.getReferenceType().isJump()
    )


def callees(t):
    """Unique names of functions called from the function body."""
    return _unique(str(f.getName()) for f in func(t).getCalledFunctions(MONITOR))


def _funcs():
    return _iter(_program().getFunctionManager().getFunctions(True))


def functions(pattern=None):
    """[(ea, name)] of all functions, optionally filtered by case-insensitive regex."""
    rx = _regex(pattern)
    out = []
    for f in _funcs():
        name = str(f.getName())
        if rx is None or rx.search(name):
            out.append((_addr_ea(f.getEntryPoint()), name))
    return out


def strings(pattern=None):
    """[(ea, text)] of all defined strings, optionally filtered by case-insensitive regex."""
    rx = _regex(pattern)
    out = []
    for data in _iter(DefinedStringIterator.forProgram(_program())):
        value = StringDataInstance.getStringDataInstance(data).getStringValue()
        if value is None:
            continue
        text = str(value)
        if rx is None or rx.search(text):
            out.append((_addr_ea(data.getAddress()), text))
    return out


def imports(pattern=None):
    """[(ea or None, library, name)] of all imports, regex-filtered on "library!name"."""
    rx = _regex(pattern)
    out = []
    program = _program()
    manager = program.getExternalManager()
    refs = program.getReferenceManager()
    for library in manager.getExternalLibraryNames():
        for location in _iter(manager.getExternalLocations(library)):
            name = str(location.getLabel())
            lib = str(library)
            if rx is not None and not rx.search(f"{lib}!{name}"):
                continue
            ea = None
            for ref in _iter(refs.getReferencesTo(location.getExternalSpaceAddress())):
                ea = _addr_ea(ref.getFromAddress())
                break
            out.append((ea, lib, name))
    return out


def read_bytes(t, size):
    """Raw bytes at the target."""
    return bytes(b & 0xFF for b in FLAT.getBytes(_address(resolve(t)), int(size)))


def hexdump(t, size=64):
    """Classic 16-bytes-per-line hex dump at the target."""
    ea = resolve(t)
    data = read_bytes(ea, size)
    lines = []
    for off in range(0, len(data), 16):
        chunk = data[off:off + 16]
        hexpart = " ".join(f"{b:02x}" for b in chunk)
        ascii_part = "".join(chr(b) if 32 <= b < 127 else "." for b in chunk)
        lines.append(f"0x{ea + off:x}  {hexpart:<47}  |{ascii_part}|")
    return _text(lines)


def rename(t, name):
    """Rename the target; returns {"ea", "old", "new"}."""
    ea = resolve(t)
    program = _program()
    address = _address(ea)
    table = program.getSymbolTable()
    symbol = table.getPrimarySymbol(address)
    old = str(symbol.getName()) if symbol is not None else ""
    with pyghidra.transaction(program, "omp rename"):
        f = program.getFunctionManager().getFunctionAt(address)
        if f is not None:
            f.setName(name, SourceType.USER_DEFINED)
        elif symbol is not None:
            symbol.setName(name, SourceType.USER_DEFINED)
        else:
            table.createLabel(address, name, SourceType.USER_DEFINED)
    _invalidate_caches()
    return {"ea": _hex(ea), "old": old, "new": name_of(ea)}


def comment(t, text, repeatable=False):
    """Set an address comment, and the function comment at a function start."""
    ea = resolve(t)
    program = _program()
    address = _address(ea)
    value = text if text else None
    with pyghidra.transaction(program, "omp comment"):
        kind = CommentType.REPEATABLE if repeatable else CommentType.EOL
        program.getListing().setComment(address, kind, value)
        f = program.getFunctionManager().getFunctionAt(address)
        if f is not None:
            if repeatable:
                f.setRepeatableComment(value)
            else:
                f.setComment(value)
    _invalidate_caches()
    return {"ea": _hex(ea)}


def set_type(t, decl):
    """Apply a C function prototype at an entry point, or a data type expression elsewhere."""
    ea = resolve(t)
    program = _program()
    address = _address(ea)
    dtm = program.getDataTypeManager()
    declaration = decl.rstrip("; ")
    with pyghidra.transaction(program, "omp set_type"):
        f = program.getFunctionManager().getFunctionAt(address)
        if f is not None:
            signature = FunctionSignatureParser(dtm, None).parse(f.getSignature(), declaration)
            cmd = ApplyFunctionSignatureCmd(address, signature, SourceType.USER_DEFINED)
            if not cmd.applyTo(program):
                raise ValueError(str(cmd.getStatusMsg()))
            applied = str(f.getSignature())
        else:
            data_type = DataTypeParser(dtm, dtm, None, AllowedDataTypes.FIXED_LENGTH).parse(declaration)
            DataUtilities.createData(program, address, data_type, -1, ClearDataMode.CLEAR_ALL_CONFLICT_DATA)
            applied = str(data_type.getDisplayName())
    _invalidate_caches()
    return {"ea": _hex(ea), "type": applied}


def make_function(t):
    """Disassemble and create a function at the target; returns {"ea", "name"}."""
    ea = resolve(t)
    program = _program()
    address = _address(ea)
    with pyghidra.transaction(program, "omp make_function"):
        if program.getListing().getInstructionAt(address) is None:
            cmd = DisassembleCommand(address, None, True)
            if not cmd.applyTo(program):
                raise ValueError(str(cmd.getStatusMsg()))
        cmd = CreateFunctionCmd(address)
        if not cmd.applyTo(program):
            raise ValueError(str(cmd.getStatusMsg()))
        AutoAnalysisManager.getAnalysisManager(program).startAnalysis(MONITOR, False)
        _clear_monitor()
    _invalidate_caches()
    return {"ea": _hex(ea), "name": str(func(ea).getName())}


def help_ghidra():
    """One line per preloaded helper and the available program objects."""
    return "\n".join([
        "program/currentProgram: Ghidra Program; project, flat, monitor, pyghidra, jpype",
        *(f"{h.__name__}{_signature(h)}: {h.__doc__}" for h in _HELPERS),
    ])


def _signature(fn):
    code = fn.__code__
    names = code.co_varnames[:code.co_argcount]
    defaults = fn.__defaults__ or ()
    first_default = len(names) - len(defaults)
    parts = [n if i < first_default else f"{n}={defaults[i - first_default]!r}" for i, n in enumerate(names)]
    return f"({', '.join(parts)})"


_HELPERS = (
    resolve, func, pseudocode, asm, xrefs_to, xrefs_from, callers, callees,
    functions, strings, imports, name_of, hexdump, read_bytes, rename, comment,
    set_type, make_function, help_ghidra,
)


# ---------------------------------------------------------------------------
# Token helpers & Instruction / Data formatting
# ---------------------------------------------------------------------------


def _tok(text, kind="plain", target=None, ident=None, op_index=None, lvar_name=None):
    t = {"text": _strip_ctrl(text), "kind": kind}
    if target is not None:
        t["target"] = int(target)
    if ident is not None:
        t["ident"] = str(ident)
    if op_index is not None:
        t["op_index"] = int(op_index)
    if lvar_name is not None:
        t["lvar_name"] = str(lvar_name)
    return t


def _get_item_color(addr):
    """Return optional 0xRRGGBB user color attached to `addr`."""
    program = _program()
    ea = _addr_ea(addr)
    try:
        pm = program.getUsrPropertyManager()
        if pm is not None:
            cmap = pm.getIntPropertyMap("Colors")
            if cmap is not None and cmap.hasProperty(addr):
                return int(cmap.getInt(addr)) & 0xFFFFFF
    except Exception:
        pass
    return _ITEM_COLORS.get(ea)


def _set_item_color_in_tx(program, addr, rgb):
    """Set or clear the 0xRRGGBB color at `addr` inside an active transaction."""
    ea = _addr_ea(addr)
    try:
        pm = program.getUsrPropertyManager()
        if pm is not None:
            cmap = pm.getIntPropertyMap("Colors")
            if rgb is None:
                if cmap is not None:
                    cmap.remove(addr)
            else:
                if cmap is None:
                    cmap = pm.createIntPropertyMap("Colors")
                cmap.add(addr, int(rgb) & 0xFFFFFF)
    except Exception:
        pass
    if rgb is None:
        _ITEM_COLORS.pop(ea, None)
    else:
        _ITEM_COLORS[ea] = int(rgb) & 0xFFFFFF


def _read_bytes_safe(address, count):
    """Read up to `count` bytes starting at `address`, returning a Python list of 0..255."""
    program = _program()
    mem = program.getMemory()
    block = mem.getBlock(address)
    if block is None or not block.isInitialized():
        return []
    avail = _addr_ea(block.getEnd()) - _addr_ea(address) + 1
    n = min(int(count), max(0, int(avail)))
    if n <= 0:
        return []
    buf = jpype.JArray(jpype.JByte)(n)
    try:
        got = int(mem.getBytes(address, buf))
    except Exception:
        return []
    return [int(buf[i]) & 0xFF for i in range(got)]


def _hex_bytes_str(address, size, max_len=16):
    raw = _read_bytes_safe(address, min(int(size), max_len))
    return " ".join(f"{b:02x}" for b in raw)


def _is_import_address(addr):
    program = _program()
    if addr.isExternalAddress():
        return True
    f = program.getFunctionManager().getFunctionAt(addr)
    if f is not None and (f.isExternal() or f.isThunk()):
        return True
    block = program.getMemory().getBlock(addr)
    if block is not None and block.isExternalBlock():
        return True
    return False


def _symbol_token_for_addr(addr, fallback_text=None):
    program = _program()
    ea = _addr_ea(addr)
    sym = program.getSymbolTable().getPrimarySymbol(addr)
    is_imp = _is_import_address(addr)
    if sym is not None:
        name = str(sym.getName())
        kind = "import" if is_imp else "symbol"
        return _tok(name, kind, target=ea, ident=f"sym:{name}")
    text = fallback_text if fallback_text is not None else _hex(ea)
    return _tok(text, "import" if is_imp else "address", target=ea)


def _tokenize_asm_text(text, op_refs, tokens):
    """Sub-tokenize a plain/compound operand string into semantic disassembly tokens."""
    program = _program()
    symtab = program.getSymbolTable()
    for m in _ASM_CHUNK_RE.finditer(_strip_ctrl(text)):
        part = m.group(0)
        if not part:
            continue
        if part.isspace():
            tokens.append(_tok(part, "plain"))
            continue
        if part[0] in ('"', "'"):
            tokens.append(_tok(part, "string_lit"))
            continue
        if part[0].isdigit() or (part.startswith("-0x") and len(part) > 3):
            target_ea = None
            kind = "immediate"
            for ref in op_refs:
                to_addr = ref.getToAddress()
                if to_addr is not None and to_addr.getAddressSpace().isMemorySpace():
                    target_ea = _addr_ea(to_addr)
                    kind = "import" if _is_import_address(to_addr) else "address"
                    break
            tokens.append(_tok(part, kind, target=target_ea))
            continue
        if all(ch in "[](),+-*:#$@=>!~^&|<>." for ch in part):
            tokens.append(_tok(part, "punctuation"))
            continue
        low = part.lower()
        if low in _ASM_KEYWORDS:
            tokens.append(_tok(part, "keyword"))
            continue
        if program.getRegister(part) is not None or program.getRegister(part.upper()) is not None:
            tokens.append(_tok(part, "register", ident=f"reg:{low}"))
            continue
        target_ea = None
        is_imp = False
        for sym in symtab.getGlobalSymbols(part):
            a = sym.getAddress()
            if a is not None and a.getAddressSpace().isMemorySpace():
                target_ea = _addr_ea(a)
                is_imp = _is_import_address(a)
                break
        if target_ea is not None:
            tokens.append(_tok(part, "import" if is_imp else "symbol", target=target_ea, ident=f"sym:{part}"))
        else:
            tokens.append(_tok(part, "symbol"))


def _tokenize_operand_item(item, op_refs, tokens):
    """Recursively convert one element of Ghidra's operand representation list into Tokens."""
    if item is None:
        return
    if isinstance(item, Register):
        name = str(item.getName())
        tokens.append(_tok(name, "register", ident=f"reg:{name.lower()}"))
        return
    if isinstance(item, Address):
        tokens.append(_symbol_token_for_addr(item))
        return
    if isinstance(item, Scalar):
        s = str(item)
        # Check whether an operand reference gives this scalar a navigation target.
        target_ea = None
        target_kind = "immediate"
        for ref in op_refs:
            to_addr = ref.getToAddress()
            if to_addr is not None and to_addr.getAddressSpace().isMemorySpace():
                target_ea = _addr_ea(to_addr)
                if _is_import_address(to_addr):
                    target_kind = "import"
                else:
                    target_kind = "address"
                break
        tokens.append(_tok(s, target_kind, target=target_ea))
        return
    # Handle nested Java Lists (e.g. memory expressions `[rbp - 0x10]`)
    if hasattr(item, "iterator") and not isinstance(item, (str, bytes)):
        for sub in item:
            _tokenize_operand_item(sub, op_refs, tokens)
        return
    # Character or String or LabelString / VariableOffset
    cls_name = type(item).__name__
    text = _strip_ctrl(item)
    if not text:
        return
    if "LabelString" in cls_name:
        target_ea = None
        is_imp = False
        for ref in op_refs:
            to_addr = ref.getToAddress()
            if to_addr is not None:
                if to_addr.getAddressSpace().isMemorySpace():
                    target_ea = _addr_ea(to_addr)
                is_imp = _is_import_address(to_addr)
                break
        tokens.append(_tok(text, "import" if is_imp else "symbol", target=target_ea, ident=f"sym:{text}"))
        return
    if "VariableOffset" in cls_name:
        tokens.append(_tok(text, "variable", ident=f"lvar:{text}"))
        return
    if text.strip() == "":
        tokens.append(_tok(text, "plain"))
        return
    if all(ch in "[](),+-*:#$@=>!~^&|<>. " for ch in text):
        tokens.append(_tok(text, "punctuation"))
        return
    _tokenize_asm_text(text, op_refs, tokens)


def _string_preview_from_refs(ins):
    """If an instruction references a defined string, return a concise preview."""
    program = _program()
    listing = program.getListing()
    for ref in ins.getReferencesFrom():
        to_addr = ref.getToAddress()
        if to_addr is None or not to_addr.getAddressSpace().isMemorySpace():
            continue
        data = listing.getDefinedDataAt(to_addr)
        if data is not None and StringDataInstance.isString(data):
            val = StringDataInstance.getStringDataInstance(data).getStringValue()
            if val is not None:
                s = str(val)
                if len(s) > 64:
                    s = s[:61] + "..."
                return json.dumps(s, ensure_ascii=False)
    return None


def _format_instruction_line(ins, row_idx, seg_name):
    program = _program()
    addr = ins.getAddress()
    ea = _addr_ea(addr)
    size = int(ins.getLength())
    flow = ins.getFlowType()
    is_call = bool(flow.isCall())
    is_cond = bool(flow.isConditional())
    is_branch = is_call or bool(flow.isJump()) or bool(flow.isTerminal())

    mnem = str(ins.getMnemonicString())
    tokens = [_tok(mnem, "branch_mnemonic" if is_branch else "mnemonic")]

    num_ops = int(ins.getNumOperands())
    if num_ops > 0:
        tokens.append(_tok(" ", "plain"))
        for i in range(num_ops):
            if i > 0:
                tokens.append(_tok(", ", "punctuation"))
            op_start = len(tokens)
            op_refs = list(ins.getOperandReferences(i))
            try:
                rep_list = CodeUnitFormat.DEFAULT.getOperandRepresentationList(ins, i)
            except Exception:
                rep_list = None
            if rep_list is None:
                try:
                    rep_list = ins.getDefaultOperandRepresentationList(i)
                except Exception:
                    rep_list = None
            if rep_list is not None:
                for item in rep_list:
                    _tokenize_operand_item(item, op_refs, tokens)
            else:
                op_str = str(ins.getDefaultOperandRepresentation(i))
                _tokenize_asm_text(op_str, op_refs, tokens)
            for tok in tokens[op_start:]:
                tok["op_index"] = i

    # Determine intra-function or direct jump branch target
    branch_to = None
    if not is_call and (bool(flow.isJump()) or is_cond):
        flows = ins.getFlows()
        if flows is not None and len(flows) > 0:
            dst = flows[0]
            if dst is not None and dst.getAddressSpace().isMemorySpace():
                branch_to = _addr_ea(dst)

    listing = program.getListing()
    eol = listing.getComment(CommentType.EOL, addr)
    rpt = listing.getComment(CommentType.REPEATABLE, addr)
    cmt = str(eol) if eol else (str(rpt) if rpt else None)
    if cmt is None:
        cmt = _string_preview_from_refs(ins)

    patched = any((ea + off) in _PATCHED_BYTES for off in range(size))

    return {
        "row_idx": int(row_idx),
        "ea": ea,
        "seg": seg_name,
        "kind": "instruction",
        "bytes": _hex_bytes_str(addr, size),
        "size": size,
        "label": None,
        "tokens": tokens,
        "comment": cmt,
        "xref_count": _xref_count_to(addr),
        "branch_to": branch_to,
        "is_cond": is_cond,
        "is_call": is_call,
        "patched": patched,
        "color": _get_item_color(addr),
    }


def _format_data_line(data, row_idx, seg_name):
    program = _program()
    addr = data.getAddress()
    ea = _addr_ea(addr)
    size = int(data.getLength())
    mnem = str(data.getMnemonicString())
    tokens = []

    if StringDataInstance.isString(data):
        sdi = StringDataInstance.getStringDataInstance(data)
        val = sdi.getStringValue()
        text = json.dumps(str(val) if val is not None else "", ensure_ascii=False)
        tokens.append(_tok(mnem or "ds", "directive"))
        tokens.append(_tok(" ", "plain"))
        tokens.append(_tok(text, "string_lit"))
    else:
        tokens.append(_tok(mnem or "db", "directive"))
        val = data.getValue()
        rep = str(data.getDefaultValueRepresentation())
        if rep:
            tokens.append(_tok(" ", "plain"))
            if isinstance(val, Address) and val.getAddressSpace().isMemorySpace():
                tokens.append(_symbol_token_for_addr(val, rep))
            elif isinstance(val, Scalar):
                tokens.append(_tok(rep, "immediate"))
            elif (rep.startswith('"') and rep.endswith('"')) or (rep.startswith("'") and rep.endswith("'")):
                tokens.append(_tok(rep, "string_lit"))
            elif rep.startswith("0x") or rep.startswith("-0x") or rep.rstrip("hH").isdigit():
                tokens.append(_tok(rep, "immediate"))
            else:
                tokens.append(_tok(rep, "plain"))

    listing = program.getListing()
    eol = listing.getComment(CommentType.EOL, addr)
    rpt = listing.getComment(CommentType.REPEATABLE, addr)
    cmt = str(eol) if eol else (str(rpt) if rpt else None)
    patched = any((ea + off) in _PATCHED_BYTES for off in range(min(size, 64)))

    return {
        "row_idx": int(row_idx),
        "ea": ea,
        "seg": seg_name,
        "kind": "data",
        "bytes": _hex_bytes_str(addr, size),
        "size": size,
        "label": None,
        "tokens": tokens,
        "comment": cmt,
        "xref_count": _xref_count_to(addr),
        "branch_to": None,
        "is_cond": False,
        "is_call": False,
        "patched": patched,
        "color": _get_item_color(addr),
    }


# ---------------------------------------------------------------------------
# Cached Linear Disassembly Index
# ---------------------------------------------------------------------------


def _ensure_linear_index():
    """Build (or return cached) compact virtual-row index across all RAM blocks."""
    global _LINEAR_CACHE
    if _LINEAR_CACHE is not None:
        return _LINEAR_CACHE

    program = _program()
    listing = program.getListing()
    symtab = program.getSymbolTable()
    fm = program.getFunctionManager()
    blocks = _all_blocks(program)

    # Pre-collect function entries, comment addresses, and non-default labels in bulk sets.
    func_entries = set()
    for f in _iter(fm.getFunctions(True)):
        func_entries.add(_addr_ea(f.getEntryPoint()))

    pre_addrs = set()
    for a in _iter(listing.getCommentAddressIterator(CommentType.PRE, True)):
        pre_addrs.add(_addr_ea(a))
    for a in _iter(listing.getCommentAddressIterator(CommentType.PLATE, True)):
        pre_addrs.add(_addr_ea(a))

    post_addrs = set()
    for a in _iter(listing.getCommentAddressIterator(CommentType.POST, True)):
        post_addrs.add(_addr_ea(a))

    label_addrs = set()
    for sym in _iter(symtab.getAllSymbols(True)):
        a = sym.getAddress()
        if a is not None and a.getAddressSpace().isMemorySpace() and sym.isPrimary():
            label_addrs.add(_addr_ea(a))

    rows = []          # list of (kind_code, ea, size, seg_idx)
    row_eas = []       # parallel monotonic ea list for bisect
    seg_spans = []     # list of LinearSegmentSpan dicts
    seg_meta = []      # per-segment metadata (name, start, end, perm, cls)

    for seg_idx, block in enumerate(blocks):
        seg_name = str(block.getName())
        start_addr = block.getStart()
        end_addr = block.getEnd()
        start_ea = _addr_ea(start_addr)
        end_ea = _addr_ea(end_addr) + 1
        perm = "".join(
            c if ok else "-"
            for c, ok in (("r", block.isRead()), ("w", block.isWrite()), ("x", block.isExecute()))
        )
        cls = _block_class(block)
        seg_meta.append((seg_name, start_ea, end_ea, perm, cls))

        seg_start_row = len(rows)
        rows.append((_ROW_SEG_HEADER, start_ea, 0, seg_idx))
        row_eas.append(start_ea)

        aset = AddressSet(start_addr, end_addr)
        # Merge defined instructions and defined data in address order (skipping raw undefined bytes).
        ins_it = listing.getInstructions(aset, True)
        dat_it = listing.getDefinedData(aset, True)

        cur_ins = ins_it.next() if ins_it.hasNext() else None
        cur_dat = dat_it.next() if dat_it.hasNext() else None

        # Collect sorted label EAs within this segment for breaking undefined gaps at labels.
        seg_labels = sorted(ea for ea in label_addrs if start_ea <= ea < end_ea)
        lbl_pos = 0

        def _emit_undefined_gap(gap_start, gap_end):
            nonlocal lbl_pos
            pos = gap_start
            while lbl_pos < len(seg_labels) and seg_labels[lbl_pos] < pos:
                lbl_pos += 1
            while pos < gap_end:
                next_cut = gap_end
                if lbl_pos < len(seg_labels) and seg_labels[lbl_pos] < gap_end:
                    if seg_labels[lbl_pos] == pos:
                        if pos in pre_addrs:
                            rows.append((_ROW_ANTERIOR, pos, 0, seg_idx))
                            row_eas.append(pos)
                        rows.append((_ROW_LABEL, pos, 0, seg_idx))
                        row_eas.append(pos)
                        lbl_pos += 1
                        if lbl_pos < len(seg_labels) and seg_labels[lbl_pos] < gap_end:
                            next_cut = seg_labels[lbl_pos]
                    else:
                        next_cut = seg_labels[lbl_pos]
                run_len = next_cut - pos
                if run_len > 0:
                    rows.append((_ROW_FOLDED, pos, run_len, seg_idx))
                    row_eas.append(pos)
                    pos = next_cut

        cursor = start_ea
        while cur_ins is not None or cur_dat is not None:
            if cur_ins is not None and (
                cur_dat is None or _addr_ea(cur_ins.getAddress()) <= _addr_ea(cur_dat.getAddress())
            ):
                ea = _addr_ea(cur_ins.getAddress())
                length = int(cur_ins.getLength())
                kind = _ROW_INSN
                cur_ins = ins_it.next() if ins_it.hasNext() else None
            else:
                ea = _addr_ea(cur_dat.getAddress())
                length = int(cur_dat.getLength())
                kind = _ROW_DATA
                cur_dat = dat_it.next() if dat_it.hasNext() else None

            if ea > cursor:
                _emit_undefined_gap(cursor, ea)

            if ea in func_entries:
                rows.append((_ROW_FUNC_HEADER, ea, 0, seg_idx))
                row_eas.append(ea)
            if ea in pre_addrs:
                rows.append((_ROW_ANTERIOR, ea, 0, seg_idx))
                row_eas.append(ea)
            if ea in label_addrs and ea not in func_entries:
                rows.append((_ROW_LABEL, ea, 0, seg_idx))
                row_eas.append(ea)

            rows.append((kind, ea, length, seg_idx))
            row_eas.append(ea)

            if ea in post_addrs:
                rows.append((_ROW_POSTERIOR, ea, 0, seg_idx))
                row_eas.append(ea)

            cursor = max(cursor, ea + max(length, 1))

        if cursor < end_ea:
            _emit_undefined_gap(cursor, end_ea)

        seg_spans.append({
            "name": seg_name,
            "start_ea": start_ea,
            "end_ea": end_ea,
            "start_row": seg_start_row,
            "row_count": len(rows) - seg_start_row,
        })

    _LINEAR_CACHE = {
        "rows": rows,
        "row_eas": row_eas,
        "segments": seg_spans,
        "seg_meta": seg_meta,
    }
    return _LINEAR_CACHE


def _materialize_linear_row(cache, row_idx):
    kind_code, ea, size, seg_idx = cache["rows"][row_idx]
    seg_name, seg_start, seg_end, seg_perm, seg_cls = cache["seg_meta"][seg_idx]
    program = _program()
    listing = program.getListing()
    addr = _address(ea)

    if kind_code == _ROW_SEG_HEADER:
        return {
            "row_idx": int(row_idx),
            "ea": ea,
            "seg": seg_name,
            "kind": "segment_header",
            "bytes": "",
            "size": 0,
            "label": seg_name,
            "tokens": [
                _tok(f"; === Segment {seg_name}  0x{seg_start:x}..0x{seg_end:x} ({seg_perm} {seg_cls}) ===", "comment"),
            ],
            "comment": None,
            "xref_count": 0,
            "branch_to": None,
            "is_cond": False,
            "is_call": False,
            "patched": False,
        }

    if kind_code == _ROW_FUNC_HEADER:
        f = program.getFunctionManager().getFunctionAt(addr)
        fname = str(f.getName()) if f is not None else name_of(ea)
        proto = str(f.getPrototypeString(False, False)) if f is not None else fname
        return {
            "row_idx": int(row_idx),
            "ea": ea,
            "seg": seg_name,
            "kind": "function_header",
            "bytes": "",
            "size": 0,
            "label": fname,
            "tokens": [
                _tok("; ", "comment"),
                _tok(proto, "symbol", target=ea, ident=f"func:{fname}"),
            ],
            "comment": None,
            "xref_count": _xref_count_to(addr),
            "branch_to": None,
            "is_cond": False,
            "is_call": False,
            "patched": False,
        }

    if kind_code == _ROW_ANTERIOR:
        plate = listing.getComment(CommentType.PLATE, addr)
        pre = listing.getComment(CommentType.PRE, addr)
        parts = [str(p) for p in (plate, pre) if p]
        text = " | ".join(line.strip() for part in parts for line in part.splitlines() if line.strip())
        return {
            "row_idx": int(row_idx),
            "ea": ea,
            "seg": seg_name,
            "kind": "anterior",
            "bytes": "",
            "size": 0,
            "label": None,
            "tokens": [_tok(f"; {text}", "comment")],
            "comment": None,
            "xref_count": 0,
            "branch_to": None,
            "is_cond": False,
            "is_call": False,
            "patched": False,
        }

    if kind_code == _ROW_LABEL:
        sym = program.getSymbolTable().getPrimarySymbol(addr)
        lbl = str(sym.getName()) if sym is not None else f"loc_{ea:x}"
        return {
            "row_idx": int(row_idx),
            "ea": ea,
            "seg": seg_name,
            "kind": "label",
            "bytes": "",
            "size": 0,
            "label": lbl,
            "tokens": [_tok(f"{lbl}:", "label", target=ea, ident=f"sym:{lbl}")],
            "comment": None,
            "xref_count": _xref_count_to(addr),
            "branch_to": None,
            "is_cond": False,
            "is_call": False,
            "patched": False,
        }

    if kind_code == _ROW_POSTERIOR:
        post = listing.getComment(CommentType.POST, addr)
        text = " | ".join(line.strip() for line in str(post or "").splitlines() if line.strip())
        return {
            "row_idx": int(row_idx),
            "ea": ea,
            "seg": seg_name,
            "kind": "posterior",
            "bytes": "",
            "size": 0,
            "label": None,
            "tokens": [_tok(f"; {text}", "comment")],
            "comment": None,
            "xref_count": 0,
            "branch_to": None,
            "is_cond": False,
            "is_call": False,
            "patched": False,
        }

    if kind_code == _ROW_INSN:
        ins = listing.getInstructionAt(addr)
        if ins is not None:
            return _format_instruction_line(ins, row_idx, seg_name)

    if kind_code == _ROW_DATA:
        data = listing.getDefinedDataAt(addr)
        if data is not None:
            return _format_data_line(data, row_idx, seg_name)

    # Folded undefined run (or fallback if item changed)
    raw_preview = _hex_bytes_str(addr, min(size, 8), max_len=8)
    return {
        "row_idx": int(row_idx),
        "ea": ea,
        "seg": seg_name,
        "kind": "folded",
        "bytes": raw_preview,
        "size": int(size),
        "label": None,
        "tokens": [
            _tok("db", "directive"),
            _tok(" ", "plain"),
            _tok(str(size), "immediate"),
            _tok(" ", "plain"),
            _tok("dup", "directive"),
            _tok("(?)", "punctuation"),
            _tok(f"  ; 0x{ea:x}..0x{ea + size:x} ({size} unexplored bytes)", "comment"),
        ],
        "comment": None,
        "xref_count": _xref_count_to(addr),
        "branch_to": None,
        "is_cond": False,
        "is_call": False,
        "patched": False,
    }


# ---------------------------------------------------------------------------
# Objective-C helpers & Legacy Text Views (preserved from /work/pi)
# ---------------------------------------------------------------------------


def _entries():
    return _iter(_program().getSymbolTable().getExternalEntryPointIterator())


def _view_overview():
    program = _program()
    blocks = _all_blocks(program)
    entries = list(_entries())
    funcs = list(_funcs())
    base = _addr_ea(program.getImageBase())
    entry = _addr_ea(entries[0]) if entries else base
    min_ea = _addr_ea(blocks[0].getStart()) if blocks else _addr_ea(program.getMinAddress())
    max_ea = _addr_ea(blocks[-1].getEnd()) + 1 if blocks else _addr_ea(program.getMaxAddress()) + 1
    lines = [
        f"{program.getName()} — {program.getExecutableFormat()}, {program.getLanguage().getProcessor()} {program.getDefaultPointerSize() * 8}-bit",
        f"base 0x{base:x} entry 0x{entry:x} range 0x{min_ea:x}-0x{max_ea:x}",
        f"md5 {program.getExecutableMD5()} sha256 {program.getExecutableSHA256()}",
        f"segments ({len(blocks)}):",
    ]
    for block in blocks:
        perm = "".join(c if enabled else "-" for c, enabled in (
            ("r", block.isRead()), ("w", block.isWrite()), ("x", block.isExecute()),
        ))
        lines.append(f"  {block.getName()} 0x{_addr_ea(block.getStart()):x}-0x{_addr_ea(block.getEnd()) + 1:x} {perm} ")
    lines.append(f"entry points ({len(entries)}):")
    for address in entries[:_OVERVIEW_ENTRY_LIMIT]:
        ea = _addr_ea(address)
        lines.append(f"  0x{ea:x} {name_of(ea)}")
    if len(entries) > _OVERVIEW_ENTRY_LIMIT:
        lines.append(f"  … {len(entries) - _OVERVIEW_ENTRY_LIMIT} more (:exports)")
    lines.append(f"counts: {len(funcs)} functions, {len(imports())} imports, {len(entries)} exports, {len(strings())} strings")
    lines.append(f"functions ({len(funcs)}):")
    for f in funcs:
        lines.append(f"  0x{_addr_ea(f.getEntryPoint()):x}  {int(f.getBody().getNumAddresses()):>6}  {f.getName()}")
    return _text(lines)


def _view_imports():
    return _text(f"{_hex(ea) if ea is not None else '-'}  {lib}!{name}" for ea, lib, name in imports())


def _view_exports():
    return _text(f"0x{_addr_ea(address):x}  {name_of(_addr_ea(address))}" for address in _entries())


def _view_strings():
    return _text(f"0x{ea:x}  {json.dumps(s, ensure_ascii=False)}" for ea, s in strings())


def _view_xrefs(target):
    ea = resolve(target)
    refs = xrefs_to(ea)
    lines = [f"xrefs to {name_of(ea)} (0x{ea:x}): {len(refs)}"]
    for ref in refs:
        lines.append(f"0x{ref['from']:x}  {ref['type']}  in {ref['func'] or '-'}")
    return _text(lines)


_TARGET_VIEWS = {"pseudocode": pseudocode, "asm": asm, "xrefs": _view_xrefs}
_PLAIN_VIEWS = {
    "overview": _view_overview,
    "imports": _view_imports,
    "exports": _view_exports,
    "strings": _view_strings,
}


def _has_objc_metadata(program):
    return any(str(block.getName()).startswith("__objc_") for block in program.getMemory().getBlocks())


def _seed_objc_types(program):
    """Cache-extracted images may lack the typedefs required by the message analyzer."""
    Objc2Constants = jpype.JClass("ghidra.app.util.bin.format.objc.objc2.Objc2Constants")
    TypedefDataType = jpype.JClass("ghidra.program.model.data.TypedefDataType")
    VoidDataType = jpype.JClass("ghidra.program.model.data.VoidDataType")
    CharDataType = jpype.JClass("ghidra.program.model.data.CharDataType")
    types = program.getDataTypeManager()
    category = Objc2Constants.CATEGORY_PATH
    added = False
    with pyghidra.transaction(program, "omp: Objective-C types"):
        for name, base in (("ID", VoidDataType.dataType), ("SEL", CharDataType.dataType)):
            if types.getDataType(category, name) is None:
                pointer = PointerDataType(base, program.getDefaultPointerSize())
                types.addDataType(TypedefDataType(category, name, pointer), DataTypeConflictHandler.DEFAULT_HANDLER)
                added = True
    return added


def _repair_objc_retain(program):
    """The arm64 retain fixups incorrectly preserve x0 instead of returning xN."""
    output = program.getRegister("x0")
    if output is None:
        return
    VoidDataType = jpype.JClass("ghidra.program.model.data.VoidDataType")
    ParameterImpl = jpype.JClass("ghidra.program.model.listing.ParameterImpl")
    ReturnParameterImpl = jpype.JClass("ghidra.program.model.listing.ReturnParameterImpl")
    VariableStorage = jpype.JClass("ghidra.program.model.listing.VariableStorage")
    FunctionUpdateType = jpype.JClass("ghidra.program.model.listing.Function$FunctionUpdateType")
    List = jpype.JClass("java.util.List")
    pointer = PointerDataType(VoidDataType.dataType, program.getDefaultPointerSize())
    with pyghidra.transaction(program, "omp: Objective-C retain registers"):
        for function in _iter(program.getFunctionManager().getFunctions(True)):
            match = re.fullmatch(r"_objc_retain_x([0-9]+)", str(function.getName()))
            if (match is None or function.getCallFixup() is None or
                    function.getSignatureSource() == SourceType.USER_DEFINED):
                continue
            input_register = program.getRegister("x" + match.group(1))
            if input_register is None:
                continue
            function.setCallFixup(None)
            parameter = ParameterImpl("object", pointer, VariableStorage(program, input_register), program)
            result = ReturnParameterImpl(pointer, VariableStorage(program, output), program)
            function.updateFunction("default", result, List.of(parameter),
                                    FunctionUpdateType.CUSTOM_STORAGE, True, SourceType.ANALYSIS)


# ---------------------------------------------------------------------------
# Metadata & Segments Helpers
# ---------------------------------------------------------------------------


def _block_class(block):
    if block.isExternalBlock():
        return "EXTERN"
    if not block.isInitialized():
        return "BSS"
    if block.isExecute():
        return "CODE"
    if not block.isWrite():
        return "CONST"
    return "DATA"


def _segments_list():
    program = _program()
    bits = int(program.getDefaultPointerSize()) * 8
    out = []
    for block in _all_blocks(program):
        perm = "".join(
            c if ok else "-"
            for c, ok in (("r", block.isRead()), ("w", block.isWrite()), ("x", block.isExecute()))
        )
        file_offset = None
        try:
            infos = block.getSourceInfos()
            if infos is not None and len(infos) > 0:
                off = int(infos[0].getFileBytesOffset())
                if off >= 0:
                    file_offset = off
        except Exception:
            pass
        out.append({
            "name": str(block.getName()),
            "start_ea": _addr_ea(block.getStart()),
            "end_ea": _addr_ea(block.getEnd()) + 1,
            "file_offset": file_offset,
            "perm": perm,
            "class": _block_class(block),
            "bitness": bits,
        })
    return out


def _collect_local_types():
    """Collect local structs, unions, enums, and typedefs deduplicated by name."""
    dtm = _program().getDataTypeManager()
    seen = {}
    for dt in _iter(dtm.getAllDataTypes()):
        if isinstance(dt, Structure):
            kind = "struct"
        elif isinstance(dt, Union):
            kind = "union"
        elif isinstance(dt, EnumDataType):
            kind = "enum"
        elif isinstance(dt, TypeDef):
            kind = "typedef"
        else:
            continue
        name = str(dt.getName())
        if not name:
            continue
        # Prefer program-local categories over generic/builtin duplicates.
        if name not in seen or str(dt.getCategoryPath()) == "/":
            seen[name] = (dt, kind)
    return seen


def _binary_meta():
    program = _program()
    blocks = _all_blocks(program)
    base = _addr_ea(program.getImageBase())
    min_ea = _addr_ea(blocks[0].getStart()) if blocks else _addr_ea(program.getMinAddress())
    max_ea = _addr_ea(blocks[-1].getEnd()) + 1 if blocks else _addr_ea(program.getMaxAddress()) + 1
    entries = list(_entries())
    entry_ea = _addr_ea(entries[0]) if entries else base

    # Item counts
    func_count = int(program.getFunctionManager().getFunctionCount())
    str_count = sum(1 for _ in _iter(DefinedStringIterator.forProgram(program)))
    ext_mgr = program.getExternalManager()
    imp_count = sum(
        1 for lib in ext_mgr.getExternalLibraryNames()
        for _ in _iter(ext_mgr.getExternalLocations(lib))
    )
    type_count = len(_collect_local_types())
    names_count = sum(
        1 for sym in _iter(program.getSymbolTable().getAllSymbols(True))
        if sym.getAddress() is not None and sym.getAddress().getAddressSpace().isMemorySpace()
    )
    problems_count = 0
    try:
        bm = program.getBookmarkManager()
        for btype in ("Error", "Warning"):
            for bk in _iter(bm.getBookmarksIterator(btype)):
                a = bk.getAddress()
                if a is not None and a.getAddressSpace().isMemorySpace():
                    problems_count += 1
    except Exception:
        pass

    can_decomp = _can_decompile()
    il_levels = ["pseudocode", "pcode"] if can_decomp else ["pcode"]

    sha = str(program.getExecutableSHA256() or "").strip() or _BINARY_SHA256
    return {
        "backend": "ghidra",
        "backend_label": f"Ghidra {_GHIDRA_VERSION}",
        "module": str(program.getName()),
        "format": _normalize_format(program),
        "arch": _normalize_arch(program),
        "bitness": int(program.getDefaultPointerSize()) * 8,
        "endian": "big" if program.getLanguage().isBigEndian() else "little",
        "base_ea": base,
        "min_ea": min_ea,
        "max_ea": max_ea,
        "entry_ea": entry_ea,
        "db_path": _DATABASE_PATH,
        "sha256": sha,
        "fat": None,
        "capabilities": {
            "decompiler": can_decomp,
            "il_levels": il_levels,
            "undo": True,
            "patch_bytes": True,
            "edit_types": True,
            "python_repl": True,
            "microcode": True,
            "assemble": True,
            "stack_frames": True,
            "segment_edit": True,
            "lvar_mapping": False,
            "type_libs": True,
            "signatures": False,
            "export_files": True,
        },
        "counts": {
            "functions": func_count,
            "strings": str_count,
            "types": type_count,
            "imports": imp_count,
            "exports": len(entries),
            "segments": len(blocks),
            "names": names_count,
            "problems": problems_count,
        },
    }


def _file_sha256(path):
    try:
        h = hashlib.sha256()
        with open(path, "rb") as f:
            while True:
                chunk = f.read(1 << 20)
                if not chunk:
                    break
                h.update(chunk)
        return h.hexdigest()
    except OSError:
        return None


# ---------------------------------------------------------------------------
# RPC methods (NDJSON v2)
# ---------------------------------------------------------------------------


def _rpc_open(params):
    global PROJECT, PROGRAM, CONSUMER, FLAT, _DATABASE_PATH, _BINARY_SHA256
    if PROJECT is not None:
        raise RuntimeError("a project is already open in this worker")

    launcher = HeadlessPyGhidraLauncher(install_dir=Path(os.environ["GHIDRA_INSTALL_DIR"]))
    launcher.add_vmargs("-Xrs")
    launcher.start()
    _init_java()

    raw_path = params.get("path") or params.get("binary")
    if not raw_path:
        raise ValueError("open requires 'path'")
    binary = os.path.abspath(raw_path)
    directory = os.path.dirname(binary)
    project_directory = (
        params.get("project_dir")
        or params.get("project")
        or os.environ.get("OMP_GHIDRA_PROJECT_DIR")
        or directory
    )
    os.makedirs(project_directory, exist_ok=True)
    name = params.get("program_name") or os.path.basename(binary)
    is_new = bool(params.get("new", False))

    # The supervisor holds its OS database lock, so only stale project locks can remain here.
    lock_path = str(ProjectLocator(project_directory, "omp").getProjectLockFile())
    for stale in (lock_path, lock_path + "~"):
        try:
            os.unlink(stale)
        except FileNotFoundError:
            pass

    PROJECT = pyghidra.open_project(project_directory, "omp", create=True)
    existing_file = PROJECT.getProjectData().getFile("/" + name)
    if existing_file is not None and is_new:
        try:
            existing_file.delete()
            existing_file = None
        except Exception:
            pass
    if existing_file is None:
        with pyghidra.program_loader().project(PROJECT).source(binary).projectFolderPath("/").name(name).load() as results:
            results.save(MONITOR)

    PROGRAM, CONSUMER = pyghidra.consume_program(PROJECT, "/" + name)
    _DATABASE_PATH = os.path.join(project_directory, "omp.gpr")
    _BINARY_SHA256 = _file_sha256(binary)

    with pyghidra.transaction(PROGRAM, "omp: analysis"):
        macho = str(PROGRAM.getExecutableFormat()) == "Mac OS X Mach-O"
        seeded = _seed_objc_types(PROGRAM) if macho and _has_objc_metadata(PROGRAM) else False
        if not GhidraProgramUtilities.isAnalyzed(PROGRAM) or seeded:
            pyghidra.analyze(PROGRAM, MONITOR)
            # PyGhidra cancels the supplied monitor on successful analysis completion.
            _clear_monitor()
        if macho:
            _repair_objc_retain(PROGRAM)
    if PROGRAM.isChanged():
        PROGRAM.save("omp: analysis", MONITOR)

    FLAT = FlatProgramAPI(PROGRAM)
    _PATCHED_BYTES.clear()
    _ITEM_COLORS.clear()
    _LOADED_TYPE_LIBS.clear()
    _invalidate_caches()

    NS.clear()
    NS.update({
        "__name__": "__ghidra_exec__", "__builtins__": __builtins__,
        "program": PROGRAM, "currentProgram": PROGRAM, "project": PROJECT,
        "flat": FLAT, "monitor": MONITOR, "pyghidra": pyghidra, "jpype": jpype,
    })
    NS.update({h.__name__: h for h in _HELPERS})
    return _binary_meta()


def _rpc_status(params):
    if PROGRAM is None:
        return {"open": False, "dirty": False}
    return {"open": True, "dirty": bool(PROGRAM.isChanged()), **_binary_meta()}


def _rpc_nav_band(params):
    program = _program()
    bucket_count = max(1, min(4096, int(params.get("buckets", 512))))
    blocks = _all_blocks(program)
    segments = _segments_list()
    if not blocks:
        return {"min_ea": 0, "max_ea": 0, "buckets": [], "segments": segments}

    min_ea = _addr_ea(blocks[0].getStart())
    max_ea = _addr_ea(blocks[-1].getEnd()) + 1
    span = max(1, max_ea - min_ea)

    # Precompute block spans for fast bucket lookup
    block_spans = [
        (
            _addr_ea(b.getStart()),
            _addr_ea(b.getEnd()) + 1,
            b.isExternalBlock() or str(b.getName()).lower() in (
                "external", ".plt", ".plt.got", ".got", ".got.plt", ".iat",
                "__stubs", "__stub_helper", "__la_symbol_ptr", "__got",
            ),
        )
        for b in blocks
    ]

    fm = program.getFunctionManager()
    listing = program.getListing()
    buckets = []

    for i in range(bucket_count):
        b_start = min_ea + (span * i) // bucket_count
        b_end = min_ea + (span * (i + 1)) // bucket_count
        if b_end <= b_start:
            b_end = b_start + 1

        # Find overlapping block
        matched_block = None
        for bs, be, is_ext in block_spans:
            if bs < b_end and be > b_start:
                matched_block = (bs, be, is_ext)
                break

        if matched_block is None:
            kind = "hole"
        elif matched_block[2]:
            kind = "external"
        else:
            sample_ea = max(b_start, matched_block[0])
            mid_ea = (sample_ea + min(b_end, matched_block[1])) // 2
            sample_addr = _address(mid_ea)
            f = fm.getFunctionContaining(sample_addr)
            if f is None:
                f = fm.getFunctionContaining(_address(sample_ea))
            if f is not None:
                if f.isExternal() or f.isThunk():
                    kind = "external"
                elif f.getSignatureSource() == SourceType.IMPORTED:
                    kind = "library_func"
                else:
                    kind = "regular_func"
            else:
                cu = listing.getCodeUnitContaining(sample_addr)
                if cu is None:
                    cu = listing.getCodeUnitContaining(_address(sample_ea))
                if isinstance(cu, Instruction):
                    kind = "instruction"
                elif isinstance(cu, Data) and cu.isDefined():
                    if StringDataInstance.isString(cu):
                        kind = "string"
                    else:
                        kind = "data"
                else:
                    kind = "unexplored"

        buckets.append({"kind": kind, "start_ea": b_start, "end_ea": b_end})

    return {
        "min_ea": min_ea,
        "max_ea": max_ea,
        "buckets": buckets,
        "segments": segments,
    }


def _rpc_linear_metrics(params):
    cache = _ensure_linear_index()
    return {
        "total_rows": len(cache["rows"]),
        "segments": cache["segments"],
    }


def _rpc_linear_slice(params):
    cache = _ensure_linear_index()
    total = len(cache["rows"])
    start_row = max(0, int(params.get("start_row", 0)))
    count = max(0, min(2000, int(params.get("count", 100))))
    end_row = min(total, start_row + count)
    rows = [_materialize_linear_row(cache, idx) for idx in range(start_row, end_row)]
    return {
        "start_row": start_row,
        "total_rows": total,
        "rows": rows,
    }


def _rpc_linear_locate(params):
    ea = _parse_ea_loose(params["ea"])
    cache = _ensure_linear_index()
    rows = cache["rows"]
    row_eas = cache["row_eas"]
    if not rows:
        return {"row_idx": None}

    idx = bisect.bisect_left(row_eas, ea)
    # Prefer the actual instruction/data/folded row at `ea` over banners/labels if multiple share `ea`.
    if idx < len(rows) and row_eas[idx] == ea:
        best = idx
        j = idx
        while j < len(rows) and row_eas[j] == ea:
            if rows[j][0] in (_ROW_INSN, _ROW_DATA, _ROW_FOLDED):
                best = j
                break
            j += 1
        return {"row_idx": best}

    # Check if `ea` falls inside the previous row's address span `[r_ea, r_ea + r_size)`.
    if idx > 0:
        prev = idx - 1
        _, r_ea, r_size, _ = rows[prev]
        if r_ea <= ea < r_ea + max(r_size, 1):
            return {"row_idx": prev}
        # Walk back past zero-size posterior rows that share the previous item's EA.
        k = prev
        while k >= 0 and rows[k][2] == 0 and rows[k][1] == r_ea:
            k -= 1
        if k >= 0:
            _, k_ea, k_size, _ = rows[k]
            if k_ea <= ea < k_ea + max(k_size, 1):
                return {"row_idx": k}

    # Clamp to nearest mapped row if within overall range
    if idx < len(rows):
        return {"row_idx": idx}
    return {"row_idx": len(rows) - 1}


def _rpc_cfg(params):
    f = func(params["func_ea"])
    program = _program()
    listing = program.getListing()
    symtab = program.getSymbolTable()

    func_ea = _addr_ea(f.getEntryPoint())
    model = BasicBlockModel(program)
    raw_blocks = list(_iter(model.getCodeBlocksContaining(f.getBody(), MONITOR)))
    raw_blocks.sort(key=lambda b: _addr_ea(b.getMinAddress()))

    start_to_id = {}
    for idx, b in enumerate(raw_blocks):
        start_to_id[_addr_ea(b.getMinAddress())] = idx

    entry_id = 0
    for idx, b in enumerate(raw_blocks):
        if b.contains(f.getEntryPoint()):
            entry_id = idx
            break

    blocks_out = []
    edges_out = []
    seen_edges = set()

    for idx, b in enumerate(raw_blocks):
        b_start = _addr_ea(b.getMinAddress())
        b_end = _addr_ea(b.getMaxAddress()) + 1
        sym = symtab.getPrimarySymbol(b.getMinAddress())
        label = str(sym.getName()) if sym is not None else f"loc_{b_start:x}"
        seg_name = _seg_name(b_start)

        lines = []
        last_ins = None
        for ins in _iter(listing.getInstructions(b, True)):
            lines.append(_format_instruction_line(ins, len(lines), seg_name))
            last_ins = ins

        blocks_out.append({
            "id": idx,
            "start_ea": b_start,
            "end_ea": b_end,
            "label": label,
            "lines": lines,
        })

        last_cond = bool(last_ins.getFlowType().isConditional()) if last_ins is not None else False
        for ref in _iter(b.getDestinations(MONITOR)):
            flow = ref.getFlowType()
            if flow.isCall():
                continue
            dst_addr = ref.getDestinationAddress()
            if dst_addr is None:
                continue
            dst_ea = _addr_ea(dst_addr)
            dst_id = start_to_id.get(dst_ea)
            if dst_id is None:
                # Match destination inside a block if BasicBlockModel split differently
                for cand_id, cand_b in enumerate(raw_blocks):
                    if cand_b.contains(dst_addr):
                        dst_id = cand_id
                        break
            if dst_id is None:
                continue

            if flow.isConditional():
                ekind = "true"
            elif flow.isFallthrough():
                ekind = "false" if last_cond else "unconditional"
            elif flow.isComputed() and flow.isJump():
                ekind = "switch"
            else:
                ekind = "unconditional"

            key = (idx, dst_id, ekind)
            if key not in seen_edges:
                seen_edges.add(key)
                edges_out.append({"from": idx, "to": dst_id, "kind": ekind})

    return {
        "func_ea": func_ea,
        "func_name": str(f.getName()),
        "entry_id": entry_id,
        "blocks": blocks_out,
        "edges": edges_out,
    }


def _rpc_call_graph(params):
    program = _program()
    ea = resolve(params["ea"])
    depth = max(1, min(4, int(params.get("depth", 2))))
    direction = str(params.get("dir", "both")).lower()
    want_callers = direction in ("both", "callers")
    want_callees = direction in ("both", "callees")

    fm = program.getFunctionManager()
    center_func = fm.getFunctionContaining(_address(ea))
    center_ea = _addr_ea(center_func.getEntryPoint()) if center_func is not None else ea

    nodes = []
    ea_to_id = {}
    edges = []
    seen_edges = set()
    max_nodes = 200

    def _add_func_node(f):
        fea = _addr_ea(f.getEntryPoint())
        if fea in ea_to_id:
            return ea_to_id[fea]
        if len(nodes) >= max_nodes:
            return None
        nid = len(nodes)
        ea_to_id[fea] = nid
        kind = "import" if (f.isExternal() or f.isThunk()) else "func"
        nodes.append({
            "id": nid,
            "ea": fea,
            "name": str(f.getName()),
            "kind": kind,
            "is_center": fea == center_ea,
        })
        return nid

    if center_func is None:
        # Non-function symbol center: include symbol node + calling functions
        ea_to_id[center_ea] = 0
        nodes.append({
            "id": 0,
            "ea": center_ea,
            "name": name_of(center_ea),
            "kind": "data",
            "is_center": True,
        })
        if want_callers:
            for ref in _xrefs_to(center_ea):
                cf = fm.getFunctionContaining(ref.getFromAddress())
                if cf is not None:
                    cid = _add_func_node(cf)
                    if cid is not None and (cid, 0) not in seen_edges:
                        seen_edges.add((cid, 0))
                        edges.append({"from": cid, "to": 0, "kind": "unconditional"})
        return {"center_ea": center_ea, "nodes": nodes, "edges": edges}

    _add_func_node(center_func)
    frontier = [(center_func, 0)]
    visited = {center_ea}

    while frontier and len(nodes) < max_nodes:
        cur_f, d = frontier.pop(0)
        if d >= depth:
            continue
        cur_id = ea_to_id[_addr_ea(cur_f.getEntryPoint())]
        if want_callers:
            for caller in cur_f.getCallingFunctions(MONITOR):
                cid = _add_func_node(caller)
                if cid is None:
                    continue
                if (cid, cur_id) not in seen_edges:
                    seen_edges.add((cid, cur_id))
                    edges.append({"from": cid, "to": cur_id, "kind": "unconditional"})
                cea = _addr_ea(caller.getEntryPoint())
                if cea not in visited:
                    visited.add(cea)
                    frontier.append((caller, d + 1))
        if want_callees:
            for callee in cur_f.getCalledFunctions(MONITOR):
                cid = _add_func_node(callee)
                if cid is None:
                    continue
                if (cur_id, cid) not in seen_edges:
                    seen_edges.add((cur_id, cid))
                    edges.append({"from": cur_id, "to": cid, "kind": "unconditional"})
                cea = _addr_ea(callee.getEntryPoint())
                if cea not in visited:
                    visited.add(cea)
                    frontier.append((callee, d + 1))

    return {
        "center_ea": center_ea,
        "nodes": nodes,
        "edges": edges,
    }


def _classify_clang_token(tok, text):
    """Map a Ghidra ClangToken to (TokenKind, target_ea, ident, lvar_name)."""
    program = _program()
    target = None
    ident = None

    if ClangCommentToken is not None and isinstance(tok, ClangCommentToken):
        return "comment", None, None, None

    if ClangFuncNameToken is not None and isinstance(tok, ClangFuncNameToken):
        pcode_op = None
        try:
            pcode_op = tok.getPcodeOp()
        except Exception:
            pass
        if pcode_op is not None and pcode_op.getNumInputs() > 0:
            inp0 = pcode_op.getInput(0)
            if inp0 is not None:
                a = inp0.getAddress()
                if a is not None and a.getAddressSpace().isMemorySpace():
                    target = _addr_ea(a)
        if target is None:
            for sym in program.getSymbolTable().getGlobalSymbols(text):
                if sym.getAddress().getAddressSpace().isMemorySpace():
                    target = _addr_ea(sym.getAddress())
                    break
        is_imp = target is not None and _is_import_address(_address(target))
        return ("import" if is_imp else "symbol"), target, f"func:{text}", None

    if ClangTypeToken is not None and isinstance(tok, ClangTypeToken):
        return "type_name", None, f"type:{text}", None

    if ClangFieldToken is not None and isinstance(tok, ClangFieldToken):
        return "field", None, f"field:{text}", None

    if ClangLabelToken is not None and isinstance(tok, ClangLabelToken):
        a = tok.getMinAddress()
        if a is not None and a.getAddressSpace().isMemorySpace():
            target = _addr_ea(a)
        return "label", target, f"sym:{text}", None

    if ClangVariableToken is not None and isinstance(tok, ClangVariableToken):
        # Check whether this variable token is actually a string/number constant or global symbol.
        if (text.startswith('"') and text.endswith('"')) or (text.startswith("'") and text.endswith("'")):
            return "string_lit", None, None, None
        lvar_name = text
        try:
            hv = tok.getHighVariable()
            if hv is not None:
                sym = hv.getSymbol()
                if sym is not None and sym.isGlobal():
                    storage = sym.getStorage()
                    if storage is not None and storage.getMinAddress() is not None:
                        a = storage.getMinAddress()
                        if a.getAddressSpace().isMemorySpace():
                            target = _addr_ea(a)
                    return "symbol", target, f"sym:{text}", None
                hv_name = str(hv.getName() or "").strip()
                if hv_name:
                    lvar_name = hv_name
        except Exception:
            pass
        if text.startswith("0x") or text.startswith("-0x") or text.lstrip("-").isdigit():
            return "immediate", None, None, None
        return "variable", None, f"lvar:{lvar_name}", lvar_name

    if ClangOpToken is not None and isinstance(tok, ClangOpToken):
        return "punctuation", None, None, None

    # ClangSyntaxToken or generic ClangToken
    try:
        stype = int(tok.getSyntaxType())
        if ClangToken is not None:
            if stype == int(ClangToken.KEYWORD_COLOR):
                return "keyword", None, None, None
            if stype == int(ClangToken.COMMENT_COLOR):
                return "comment", None, None, None
            if stype == int(ClangToken.TYPE_COLOR):
                return "type_name", None, f"type:{text}", None
            if stype == int(ClangToken.FUNCTION_COLOR):
                return "symbol", None, f"func:{text}", None
            if stype == int(ClangToken.VARIABLE_COLOR) or stype == int(ClangToken.PARAMETER_COLOR):
                return "variable", None, f"lvar:{text}", text
            if stype == int(ClangToken.GLOBAL_COLOR):
                return "symbol", None, f"sym:{text}", None
            if stype == int(ClangToken.CONST_COLOR):
                if text.startswith('"') or text.startswith("'"):
                    return "string_lit", None, None, None
                return "immediate", None, None, None
    except Exception:
        pass

    stripped = text.strip()
    if not stripped:
        return "plain", None, None, None
    if stripped in _C_KEYWORDS:
        return "keyword", None, None, None
    if stripped in _C_TYPE_WORDS:
        return "type_name", None, f"type:{stripped}", None
    if stripped.startswith('"') or stripped.startswith("'"):
        return "string_lit", None, None, None
    if stripped.startswith("0x") or stripped.startswith("-0x") or stripped.isdigit():
        return "immediate", None, None, None
    if all(ch in "[](){};,+-*/%&|^!~=<>?:." for ch in stripped):
        return "punctuation", None, None, None
    return "plain", None, None, None


def _tokenize_c_line(raw, lvar_names=None):
    """Fallback C syntax tokenizer when Ghidra ClangToken markup is unavailable."""
    cleaned = _strip_ctrl(raw)
    if not cleaned:
        return []
    out = []
    # Split off trailing // comment outside quotes
    cmt_idx = -1
    in_q = None
    esc = False
    for idx, ch in enumerate(cleaned):
        if esc:
            esc = False
            continue
        if in_q is not None:
            if ch == "\\":
                esc = True
            elif ch == in_q:
                in_q = None
            continue
        if ch in ('"', "'"):
            in_q = ch
        elif ch == "/" and idx + 1 < len(cleaned) and cleaned[idx + 1] == "/":
            cmt_idx = idx
            break
    code_part = cleaned[:cmt_idx] if cmt_idx >= 0 else cleaned
    cmt_part = cleaned[cmt_idx:] if cmt_idx >= 0 else ""

    after_member = False
    for m in _C_CHUNK_RE.finditer(code_part):
        part = m.group(0)
        if part.isspace():
            out.append(_tok(part, "plain"))
            continue
        if part in (".", "->"):
            out.append(_tok(part, "punctuation"))
            after_member = True
            continue
        if part[0] in ('"', "'"):
            out.append(_tok(part, "string_lit"))
            after_member = False
            continue
        if part[0].isdigit():
            out.append(_tok(part, "immediate"))
            after_member = False
            continue
        if part[0].isalpha() or part[0] == "_":
            if after_member:
                out.append(_tok(part, "field", ident=f"field:{part}"))
            elif part in _C_KEYWORDS:
                out.append(_tok(part, "keyword"))
            elif part in _C_TYPE_WORDS:
                out.append(_tok(part, "type_name", ident=f"type:{part}"))
            elif lvar_names and part in lvar_names:
                out.append(_tok(part, "variable", ident=f"lvar:{part}", lvar_name=part))
            else:
                out.append(_tok(part, "plain"))
            after_member = False
            continue
        out.append(_tok(part, "punctuation"))
        after_member = False
    if cmt_part:
        out.append(_tok(cmt_part, "comment"))
    return out


def _walk_clang_lines_fallback(markup):
    """Fallback line splitter if DecompilerUtils.toLines is unavailable."""
    lines = [[]]

    def _visit(node):
        if ClangBreak is not None and isinstance(node, ClangBreak):
            indent = " " * (int(node.getIndent()) * 2)
            lines.append([("indent", indent)])
            return
        if hasattr(node, "numChildren") and int(node.numChildren()) > 0:
            for i in range(int(node.numChildren())):
                _visit(node.Child(i))
        elif ClangToken is not None and isinstance(node, ClangToken):
            lines[-1].append(("tok", node))

    _visit(markup)
    return lines


def _extract_lvars(high_func, f=None):
    lvars = []
    if high_func is None:
        return lvars
    lsm = high_func.getLocalSymbolMap()
    if lsm is None:
        return lvars

    # Map DB variables by name for comment / user-defined metadata enrichment.
    db_vars_by_name = {}
    if f is not None:
        try:
            for v in f.getAllVariables():
                db_vars_by_name[str(v.getName())] = v
        except Exception:
            pass

    for sym in _iter(lsm.getSymbols()):
        name = str(sym.getName())
        dt = sym.getDataType()
        ty = str(dt.getDisplayName()) if dt is not None else ""
        is_arg = bool(sym.isParameter())
        storage = sym.getStorage()
        location = str(storage) if storage is not None else ""
        stack_off = None
        if storage is not None:
            try:
                if storage.isStackStorage():
                    stack_off = int(storage.getStackOffset())
            except Exception:
                pass
        cmt = None
        is_user_name = False
        is_user_type = False
        try:
            is_user_name = bool(sym.isNameLocked())
        except Exception:
            pass
        try:
            is_user_type = bool(sym.isTypeLocked())
        except Exception:
            pass
        db_var = db_vars_by_name.get(name)
        if db_var is not None:
            try:
                raw_cmt = db_var.getComment()
                if raw_cmt:
                    cmt = str(raw_cmt)
            except Exception:
                pass
            try:
                if db_var.getSource() == SourceType.USER_DEFINED:
                    is_user_name = True
            except Exception:
                pass
        lvars.append({
            "name": name,
            "ty": ty,
            "location": location,
            "is_arg": is_arg,
            "stack_off": stack_off,
            "comment": cmt,
            "mapped_to": None,
            "is_user_name": is_user_name,
            "is_user_type": is_user_type,
        })
    return lvars


_CAST_QUALIFIERS = frozenset({
    "*", "const", "volatile", "struct", "union", "enum",
    "signed", "unsigned", "long", "short", "restrict",
})
_CAST_PREFIX_ALLOW = frozenset({
    "=", "(", "[", ",", "?", ":", "+", "-", "*", "/", "%", "&", "|", "^",
    "!", "~", "<", ">", "<=", ">=", "==", "!=", "&&", "||", "<<", ">>",
    "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<=", ">>=",
    "return", "case",
})
_CAST_SUFFIX_FORBID = frozenset({";", ")", ",", "{", "}", "]", ":"})


def _strip_casts_from_line_items(items):
    """Strip simple C type casts `(Type *)` from a list of `(token_dict, ea_opt)` pairs."""
    n = len(items)
    out = []
    i = 0
    while i < n:
        tok, _ = items[i]
        if tok["text"] == "(":
            # Verify preceding non-whitespace token permits a cast expression.
            prev_tok = None
            for prev, _ in reversed(out):
                if prev["text"].strip():
                    prev_tok = prev
                    break
            can_precede = (
                prev_tok is None
                or prev_tok["text"].strip() in _CAST_PREFIX_ALLOW
            )
            if can_precede:
                j = i + 1
                has_type = False
                valid_cast = True
                while j < n and items[j][0]["text"] != ")":
                    inner = items[j][0]
                    t = inner["text"].strip()
                    if not t:
                        j += 1
                        continue
                    if inner["kind"] == "type_name" or t in _C_TYPE_WORDS:
                        has_type = True
                    elif t in _CAST_QUALIFIERS or all(c == "*" for c in t):
                        pass
                    else:
                        valid_cast = False
                        break
                    j += 1
                if valid_cast and has_type and j < n and items[j][0]["text"] == ")":
                    # Verify a cast operand follows the closing parenthesis.
                    k = j + 1
                    while k < n and not items[k][0]["text"].strip():
                        k += 1
                    if k < n and items[k][0]["text"].strip() not in _CAST_SUFFIX_FORBID:
                        i = j + 1
                        # Consume one space immediately after the stripped cast.
                        if i < n and items[i][0]["text"] == " ":
                            i += 1
                        continue
        out.append(items[i])
        i += 1
    return out


_DECL_NON_START = frozenset({
    "if", "else", "for", "while", "do", "switch", "case", "default",
    "return", "goto", "break", "continue", "{", "}",
})


def _is_c_decl_line(items):
    """Heuristic check for a leading local variable declaration line inside a function body."""
    non_ws = [t for t, _ in items if t["text"].strip()]
    if len(non_ws) < 3:
        return False
    if non_ws[-1]["text"].strip() != ";":
        return False
    first = non_ws[0]
    ftext = first["text"].strip()
    if ftext in _DECL_NON_START or ftext.startswith("//") or ftext.startswith("/*"):
        return False
    full = "".join(t["text"] for t, _ in items)
    if "=" in full:
        return False
    if first["kind"] == "type_name" or ftext in _C_TYPE_WORDS or ftext in (
        "struct", "union", "enum", "const", "static", "volatile", "unsigned", "signed", "register"
    ):
        return True
    return False


def _collapse_decl_lines(raw_lines):
    """Collapse leading local variable declarations after the opening `{` into a summary line."""
    brace_idx = None
    for idx, items in enumerate(raw_lines[:20]):
        text = "".join(t["text"] for t, _ in items).strip()
        if text == "{":
            brace_idx = idx
            break
    if brace_idx is None:
        return raw_lines
    start = brace_idx + 1
    end = start
    while end < len(raw_lines) and _is_c_decl_line(raw_lines[end]):
        end += 1
    count = end - start
    if count < 1:
        return raw_lines
    indent = "  "
    if raw_lines[start] and raw_lines[start][0][0]["text"].isspace():
        indent = raw_lines[start][0][0]["text"]
    plural = "s" if count != 1 else ""
    summary = [
        (_tok(indent, "plain"), None),
        (_tok(f"/* ... {count} local declaration{plural} collapsed */", "comment"), None),
    ]
    return raw_lines[:start] + [summary] + raw_lines[end:]


def _finalize_pseudo_lines(raw_lines, options):
    """Apply DecompileOptions and build `(lines_out, ea_map)` with exact column spans."""
    if options.get("hide_casts"):
        raw_lines = [_strip_casts_from_line_items(items) for items in raw_lines]
    if options.get("collapse_decls"):
        raw_lines = _collapse_decl_lines(raw_lines)

    lines_out = []
    ea_map = []
    for line_idx, items in enumerate(raw_lines):
        tokens = []
        col = 0
        line_ea = None
        for tok, tea in items:
            text = tok["text"]
            tokens.append(tok)
            if tea is not None:
                if line_ea is None:
                    line_ea = tea
                ea_map.append({
                    "ea": tea,
                    "line": line_idx,
                    "col_start": col,
                    "col_end": col + len(text),
                })
            col += len(text)
        lines_out.append({
            "line": line_idx,
            "ea": line_ea,
            "tokens": tokens,
        })
    return lines_out, ea_map


def _tokenize_varnode(vn):
    if vn is None:
        return []
    program = _program()
    addr = vn.getAddress()
    sz = int(vn.getSize())
    space = addr.getAddressSpace()
    if vn.isRegister() or space.isRegisterSpace():
        reg = program.getRegister(vn)
        rname = str(reg.getName()) if reg is not None else f"reg_{_addr_ea(addr):x}:{sz}"
        return [_tok(rname, "register", ident=f"reg:{rname.lower()}")]
    if vn.isConstant() or space.isConstantSpace():
        val = int(vn.getOffset()) & 0xFFFFFFFFFFFFFFFF
        return [_tok(f"0x{val:x}:{sz}", "immediate")]
    if vn.isUnique() or space.isUniqueSpace():
        uname = f"u_{int(vn.getOffset()):x}:{sz}"
        return [_tok(uname, "variable", ident=f"pcode:{uname}", lvar_name=uname)]
    if space.isStackSpace():
        off = int(addr.getOffset())
        sname = f"stack[{off:+#x}]:{sz}"
        return [_tok(sname, "variable", ident=f"stack:{off}")]
    if space.isMemorySpace():
        ea = _addr_ea(addr)
        return [_symbol_token_for_addr(addr, f"ram:0x{ea:x}:{sz}")]
    return [_tok(str(vn), "plain")]


def _tokenize_pcode_op(op):
    mnem = str(op.getMnemonic())
    is_branch = mnem in ("BRANCH", "CBRANCH", "BRANCHIND", "CALL", "CALLIND", "CALLOTHER", "RETURN")
    toks = [_tok("  ", "plain")]
    out = op.getOutput()
    if out is not None:
        toks.extend(_tokenize_varnode(out))
        toks.append(_tok(" = ", "punctuation"))
    toks.append(_tok(mnem, "branch_mnemonic" if is_branch else "mnemonic"))
    n_in = int(op.getNumInputs())
    if n_in > 0:
        toks.append(_tok(" ", "plain"))
        for i in range(n_in):
            if i > 0:
                toks.append(_tok(", ", "punctuation"))
            toks.extend(_tokenize_varnode(op.getInput(i)))
    return toks


def _decompile_pcode(f, il_level, no_cache=False):
    program = _program()
    func_ea = _addr_ea(f.getEntryPoint())
    signature = str(f.getPrototypeString(False, False))
    lines_out = []
    ea_map = []
    lvars = []
    notice = None

    high_func = None
    if il_level != "raw_pcode":
        decomp, _ = _ensure_decomp()
        if decomp is not None:
            try:
                if no_cache and hasattr(decomp, "flushCache"):
                    decomp.flushCache()
                res = decomp.decompileFunction(f, 60, MONITOR)
                if res.decompileCompleted():
                    high_func = res.getHighFunction()
                    df = res.getDecompiledFunction()
                    if df is not None and df.getSignature():
                        signature = str(df.getSignature()).strip()
                    lvars = _extract_lvars(high_func, f)
            except Exception:
                high_func = None

    if high_func is not None:
        bbs = list(high_func.getBasicBlocks())
        bbs.sort(key=lambda b: _addr_ea(b.getStart()))
        for bb in bbs:
            bstart = _addr_ea(bb.getStart())
            lbl_tok = _tok(f"block_0x{bstart:x}:", "label", target=bstart, ident=f"sym:block_0x{bstart:x}")
            line_idx = len(lines_out)
            lines_out.append({"line": line_idx, "ea": bstart, "tokens": [lbl_tok]})
            for op in _iter(bb.getIterator()):
                op_ea = None
                seq = op.getSeqnum()
                if seq is not None:
                    taddr = seq.getTarget()
                    if taddr is not None and taddr.getAddressSpace().isMemorySpace():
                        op_ea = _addr_ea(taddr)
                toks = _tokenize_pcode_op(op)
                line_idx = len(lines_out)
                lines_out.append({"line": line_idx, "ea": op_ea, "tokens": toks})
                if op_ea is not None:
                    ea_map.append({
                        "ea": op_ea,
                        "line": line_idx,
                        "col_start": 0,
                        "col_end": sum(len(t["text"]) for t in toks),
                    })
    else:
        notice = "Showing raw instruction P-Code"
        for ins in _iter(program.getListing().getInstructions(f.getBody(), True)):
            iea = _addr_ea(ins.getAddress())
            hdr_tok = _tok(f"; 0x{iea:x}: {ins}", "comment")
            lines_out.append({"line": len(lines_out), "ea": iea, "tokens": [hdr_tok]})
            for op in ins.getPcode():
                toks = _tokenize_pcode_op(op)
                line_idx = len(lines_out)
                lines_out.append({"line": line_idx, "ea": iea, "tokens": toks})
                ea_map.append({
                    "ea": iea,
                    "line": line_idx,
                    "col_start": 0,
                    "col_end": sum(len(t["text"]) for t in toks),
                })

    return {
        "func_ea": func_ea,
        "func_name": str(f.getName()),
        "il_level": il_level,
        "signature": signature,
        "lines": lines_out,
        "ea_map": ea_map,
        "lvars": lvars,
        "notice": notice,
    }


def _decompile_fallback(f, notice):
    program = _program()
    func_ea = _addr_ea(f.getEntryPoint())
    seg_name = _seg_name(func_ea)
    lines = []
    ea_map = []
    for idx, ins in enumerate(_iter(program.getListing().getInstructions(f.getBody(), True))):
        dline = _format_instruction_line(ins, idx, seg_name)
        text_len = sum(len(t["text"]) for t in dline["tokens"])
        lines.append({
            "line": idx,
            "ea": dline["ea"],
            "tokens": dline["tokens"],
        })
        ea_map.append({
            "ea": dline["ea"],
            "line": idx,
            "col_start": 0,
            "col_end": text_len,
        })
    return {
        "func_ea": func_ea,
        "func_name": str(f.getName()),
        "il_level": "pseudocode",
        "signature": str(f.getPrototypeString(False, False)),
        "lines": lines,
        "ea_map": ea_map,
        "lvars": [],
        "notice": notice,
    }


def _do_decompile(func_target, il_level=None, options=None):
    f = func(func_target)
    func_ea = _addr_ea(f.getEntryPoint())
    opts = options if isinstance(options, dict) else {}
    level = str(il_level or "pseudocode").lower()
    no_cache = bool(opts.get("no_cache", False))

    if level in ("pcode", "microcode", "raw_pcode"):
        return _decompile_pcode(f, level, no_cache=no_cache)

    decomp, err = _ensure_decomp()
    if decomp is None:
        return _decompile_fallback(f, f"Decompiler unavailable: {err}; showing disassembly")

    try:
        if no_cache and hasattr(decomp, "flushCache"):
            decomp.flushCache()
        res = decomp.decompileFunction(f, 60, MONITOR)
    except Exception as e:
        return _decompile_fallback(f, f"Decompiler error: {e}; showing disassembly")

    if not res.decompileCompleted():
        msg = str(res.getErrorMessage() or "unknown error")
        return _decompile_fallback(f, f"Decompilation failed: {msg}; showing disassembly")

    markup = res.getCCodeMarkup()
    high_func = res.getHighFunction()
    decomp_func = res.getDecompiledFunction()
    signature = str(decomp_func.getSignature()).strip() if decomp_func is not None else str(f.getPrototypeString(False, False))
    lvars = _extract_lvars(high_func, f)
    lvar_names = {lv["name"] for lv in lvars}

    raw_lines = []

    if markup is not None and DecompilerUtils is not None:
        clang_lines = DecompilerUtils.toLines(markup)
        for cl in clang_lines:
            items = []
            indent = str(cl.getIndentString() or "")
            if indent:
                items.append((_tok(indent, "plain"), None))
            for tok in cl.getAllTokens():
                text = str(tok.getText())
                if not text:
                    continue
                kind, target, ident, lvar_name = _classify_clang_token(tok, text)
                tok_dict = _tok(text, kind, target=target, ident=ident, lvar_name=lvar_name)
                tea = None
                min_addr = tok.getMinAddress()
                if min_addr is not None and min_addr.getAddressSpace().isMemorySpace():
                    tea = _addr_ea(min_addr)
                items.append((tok_dict, tea))
            raw_lines.append(items)
    elif markup is not None:
        walked = _walk_clang_lines_fallback(markup)
        for witems in walked:
            items = []
            for tag, obj in witems:
                if tag == "indent":
                    if obj:
                        items.append((_tok(obj, "plain"), None))
                else:
                    text = str(obj.getText())
                    if not text:
                        continue
                    kind, target, ident, lvar_name = _classify_clang_token(obj, text)
                    tok_dict = _tok(text, kind, target=target, ident=ident, lvar_name=lvar_name)
                    tea = None
                    min_addr = obj.getMinAddress()
                    if min_addr is not None and min_addr.getAddressSpace().isMemorySpace():
                        tea = _addr_ea(min_addr)
                    items.append((tok_dict, tea))
            raw_lines.append(items)
    else:
        c_code = str(decomp_func.getC()) if decomp_func is not None else ""
        for line_idx, raw in enumerate(c_code.splitlines()):
            toks = _tokenize_c_line(raw, lvar_names=lvar_names)
            tea = func_ea if line_idx == 0 else None
            raw_lines.append([(t, tea if i == 0 else None) for i, t in enumerate(toks)])

    lines_out, ea_map = _finalize_pseudo_lines(raw_lines, opts)

    return {
        "func_ea": func_ea,
        "func_name": str(f.getName()),
        "il_level": "pseudocode",
        "signature": signature,
        "lines": lines_out,
        "ea_map": ea_map,
        "lvars": lvars,
        "notice": None,
    }


def _rpc_decompile(params):
    return _do_decompile(params["func_ea"], params.get("il_level"), None)


def _rpc_decompile_ex(params):
    return _do_decompile(params["func_ea"], params.get("il_level"), params.get("options") or {})


# Largest page a list RPC returns.
_MAX_PAGE = 20000


def _rpc_list_functions(params):
    offset = max(0, int(params.get("offset", 0)))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit", 200))))
    rx = _regex(params.get("filter"))
    sort = str(params.get("sort", "address")).lower()
    need_all_xrefs = sort == "xrefs_desc"

    named_only = bool(params.get("named_only"))

    entries = []
    for f in _funcs():
        # A thunk's own symbol is a default one; it shows its target's name.
        target = f.getThunkedFunction(True) if named_only and f.isThunk() else f
        if named_only and target.getSymbol().getSource() == SourceType.DEFAULT:
            continue
        name = str(f.getName())
        demangled = _demangle(name)
        if rx is not None and not (rx.search(name) or (demangled and rx.search(demangled))):
            continue
        entry = f.getEntryPoint()
        ea = _addr_ea(entry)
        body = f.getBody()
        end_ea = _addr_ea(body.getMaxAddress()) + 1 if not body.isEmpty() else ea
        size = int(body.getNumAddresses())
        xrefs = _xref_count_to(entry) if need_all_xrefs else None
        entries.append((f, ea, end_ea, name, demangled, size, xrefs))

    if sort == "name":
        entries.sort(key=lambda e: e[3].lower())
    elif sort == "size_desc":
        entries.sort(key=lambda e: (-e[5], e[1]))
    elif sort == "xrefs_desc":
        entries.sort(key=lambda e: (-(e[6] or 0), e[1]))
    else:
        entries.sort(key=lambda e: e[1])

    total = len(entries)
    page = entries[offset:offset + limit]
    items = []
    for f, ea, end_ea, name, demangled, size, xrefs in page:
        flags = []
        if f.isThunk():
            flags.append("thunk")
        if f.isExternal() or f.getSignatureSource() == SourceType.IMPORTED:
            flags.append("lib")
        if f.hasNoReturn():
            flags.append("noreturn")
        if f.getSignatureSource() == SourceType.USER_DEFINED:
            flags.append("user")
        items.append({
            "ea": ea,
            "end_ea": end_ea,
            "name": name,
            "demangled": demangled,
            "size": size,
            "seg": _seg_name(ea),
            "flags": flags,
            "xrefs": xrefs if xrefs is not None else _xref_count_to(f.getEntryPoint()),
        })

    return {"total": total, "offset": offset, "items": items}


def _string_encoding(data, sdi):
    try:
        dt_name = str(data.getDataType().getName()).lower()
        if "pascal" in dt_name:
            return "pascal"
        charset = str(sdi.getCharsetName() or "").lower()
        if "utf-16be" in charset or "utf16be" in charset:
            return "utf16be"
        if "utf-16" in charset or "utf16" in charset or "unicode" in dt_name:
            return "utf16le"
        if "utf-8" in charset or "utf8" in charset:
            return "utf8"
    except Exception:
        pass
    return "ascii"


def _rpc_list_strings(params):
    offset = max(0, int(params.get("offset", 0)))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit", 200))))
    rx = _regex(params.get("filter"))
    sort = str(params.get("sort", "address")).lower()
    need_all_xrefs = sort == "xrefs_desc"

    entries = []
    for data in _iter(DefinedStringIterator.forProgram(_program())):
        sdi = StringDataInstance.getStringDataInstance(data)
        val = sdi.getStringValue()
        if val is None:
            continue
        text = str(val)
        if rx is not None and not rx.search(text):
            continue
        addr = data.getAddress()
        ea = _addr_ea(addr)
        length = int(data.getLength())
        xrefs = _xref_count_to(addr) if need_all_xrefs else None
        entries.append((data, sdi, addr, ea, text, length, xrefs))

    if sort == "name":
        entries.sort(key=lambda e: e[4].lower())
    elif sort == "size_desc":
        entries.sort(key=lambda e: (-e[5], e[3]))
    elif sort == "xrefs_desc":
        entries.sort(key=lambda e: (-(e[6] or 0), e[3]))
    else:
        entries.sort(key=lambda e: e[3])

    total = len(entries)
    page = entries[offset:offset + limit]
    items = []
    for data, sdi, addr, ea, text, length, xrefs in page:
        items.append({
            "ea": ea,
            "text": text,
            "len": length,
            "encoding": _string_encoding(data, sdi),
            "seg": _seg_name(ea),
            "xrefs": xrefs if xrefs is not None else _xref_count_to(addr),
        })

    return {"total": total, "offset": offset, "items": items}


def _rpc_list_imports(params):
    offset = max(0, int(params.get("offset", 0)))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit", 200))))
    rx = _regex(params.get("filter"))

    program = _program()
    ext_mgr = program.getExternalManager()
    refs = program.getReferenceManager()

    rows = []
    for library in ext_mgr.getExternalLibraryNames():
        lib = str(library)
        for loc in _iter(ext_mgr.getExternalLocations(library)):
            name = str(loc.getLabel())
            if rx is not None and not rx.search(f"{lib}!{name}"):
                continue
            ext_addr = loc.getExternalSpaceAddress()
            ea = None
            xref_cnt = 0
            for ref in _iter(refs.getReferencesTo(ext_addr)):
                if ea is None and ref.getFromAddress().getAddressSpace().isMemorySpace():
                    ea = _addr_ea(ref.getFromAddress())
                xref_cnt += 1
            if ea is None:
                ea = _addr_ea(ext_addr)
            else:
                # Include calls to the thunk/slot itself
                xref_cnt = max(xref_cnt, _xref_count_to(_address(ea)))
            rows.append({
                "ea": ea,
                "module": lib,
                "name": name,
                "ordinal": None,
                "xrefs": xref_cnt,
            })

    rows.sort(key=lambda r: (r["module"].lower(), r["name"].lower(), r["ea"]))
    total = len(rows)
    return {"total": total, "offset": offset, "items": rows[offset:offset + limit]}


def _rpc_list_exports(params):
    offset = max(0, int(params.get("offset", 0)))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit", 200))))
    rx = _regex(params.get("filter"))

    rows = []
    for addr in _entries():
        ea = _addr_ea(addr)
        name = name_of(ea)
        if rx is not None and not rx.search(name):
            continue
        rows.append({
            "ea": ea,
            "name": name,
            "ordinal": None,
            "forwarder": None,
        })

    rows.sort(key=lambda r: r["ea"])
    total = len(rows)
    return {"total": total, "offset": offset, "items": rows[offset:offset + limit]}


def _rpc_list_segments(params):
    return _segments_list()


def _type_member_count(dt, kind):
    if kind in ("struct", "union"):
        return int(dt.getNumDefinedComponents())
    if kind == "enum":
        return int(dt.getCount())
    return 0


def _rpc_list_types(params):
    offset = max(0, int(params.get("offset", 0)))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit", 200))))
    rx = _regex(params.get("filter"))

    seen = _collect_local_types()
    rows = []
    for name, (dt, kind) in seen.items():
        if rx is not None and not rx.search(name):
            continue
        size = max(0, int(dt.getLength())) if not dt.isZeroLength() else 0
        align = max(1, int(dt.getAlignment()))
        rows.append({
            "name": name,
            "kind": kind,
            "size": size,
            "align": align,
            "member_count": _type_member_count(dt, kind),
        })

    rows.sort(key=lambda r: r["name"].lower())
    total = len(rows)
    return {"total": total, "offset": offset, "items": rows[offset:offset + limit]}


def _find_type_by_name(name):
    seen = _collect_local_types()
    if name in seen:
        return seen[name]
    dtm = _program().getDataTypeManager()
    for dt in _iter(dtm.getAllDataTypes()):
        if str(dt.getName()) == name:
            if isinstance(dt, Structure):
                return dt, "struct"
            if isinstance(dt, Union):
                return dt, "union"
            if isinstance(dt, EnumDataType):
                return dt, "enum"
            if isinstance(dt, TypeDef):
                return dt, "typedef"
    raise LookupError(f"type not found: {name}")


def _rpc_type_detail(params):
    name = str(params["name"])
    dt, kind = _find_type_by_name(name)
    size = max(0, int(dt.getLength())) if not dt.isZeroLength() else 0
    align = max(1, int(dt.getAlignment()))
    members = []

    if kind in ("struct", "union"):
        kw = "struct" if kind == "struct" else "union"
        decl_lines = [f"{kw} {name} {{"]
        for comp in dt.getDefinedComponents():
            off = int(comp.getOffset())
            fname = str(comp.getFieldName() or f"field_0x{off:x}")
            fty = str(comp.getDataType().getDisplayName())
            fsize = max(0, int(comp.getLength()))
            fcmt = str(comp.getComment()) if comp.getComment() else None
            members.append({
                "offset": off,
                "name": fname,
                "ty": fty,
                "size": fsize,
                "comment": fcmt,
            })
            line = f"    {fty} {fname}; // +0x{off:x} (size {fsize})"
            if fcmt:
                line += f" - {fcmt}"
            decl_lines.append(line)
        decl_lines.append("};")
        c_decl = "\n".join(decl_lines)
    elif kind == "enum":
        decl_lines = [f"enum {name} {{"]
        for ename in dt.getNames():
            en = str(ename)
            val = int(dt.getValue(en))
            ecmt = str(dt.getComment(en)) if dt.getComment(en) else None
            members.append({
                "offset": val & 0xFFFFFFFFFFFFFFFF,
                "name": en,
                "ty": "",
                "size": size,
                "comment": ecmt,
            })
            decl_lines.append(f"    {en} = 0x{val & 0xFFFFFFFFFFFFFFFF:x},")
        decl_lines.append("};")
        c_decl = "\n".join(decl_lines)
    else:
        base = str(dt.getDataType().getDisplayName()) if dt.getDataType() is not None else "void"
        c_decl = f"typedef {base} {name};"

    return {
        "name": name,
        "kind": kind,
        "size": size,
        "align": align,
        "c_decl": c_decl,
        "members": members,
    }


def _ref_kind_label(ref):
    rt = ref.getReferenceType()
    if rt.isCall():
        return "call"
    if rt.isJump():
        return "jump"
    if rt.isWrite():
        return "write"
    if rt.isRead():
        return "read"
    if rt.isData():
        return "data"
    return "offset"


def _preview_at(addr):
    program = _program()
    cu = program.getListing().getCodeUnitAt(addr)
    if cu is not None:
        return str(cu)
    return name_of(_addr_ea(addr))


def _rpc_xrefs(params):
    ea = resolve(params["ea"])
    to_list = []
    for ref in _xrefs_to(ea):
        from_addr = ref.getFromAddress()
        if not from_addr.getAddressSpace().isMemorySpace():
            continue
        to_list.append({
            "ea": _addr_ea(from_addr),
            "func": _func_name(from_addr),
            "kind": _ref_kind_label(ref),
            "preview": _preview_at(from_addr),
        })

    from_list = []
    for ref in _xrefs_from(ea):
        to_addr = ref.getToAddress()
        if not to_addr.getAddressSpace().isMemorySpace():
            continue
        from_list.append({
            "ea": _addr_ea(to_addr),
            "func": _func_name(to_addr),
            "kind": _ref_kind_label(ref),
            "preview": _preview_at(to_addr),
        })

    return {
        "ea": ea,
        "name": name_of(ea),
        "to": to_list,
        "from": from_list,
    }


def _rpc_read_bytes(params):
    ea = _parse_ea_loose(params["ea"])
    size = max(0, min(1 << 20, int(params.get("size", 256))))
    addr = _address(ea)
    raw = _read_bytes_safe(addr, size)
    return {
        "ea": ea,
        "bytes": raw,
        "file_offset": _file_offset_of(addr),
    }


def _rpc_ea_info(params):
    program = _program()
    ea = _parse_ea_loose(params["ea"])
    addr = _address(ea)
    listing = program.getListing()
    sym = program.getSymbolTable().getPrimarySymbol(addr)
    sym_name = str(sym.getName()) if sym is not None else None
    demangled = _demangle(sym_name) if sym_name else None

    f = program.getFunctionManager().getFunctionContaining(addr)
    func_name = str(f.getName()) if f is not None else None
    func_ea = _addr_ea(f.getEntryPoint()) if f is not None else None

    ty = None
    f_at = program.getFunctionManager().getFunctionAt(addr)
    if f_at is not None:
        ty = str(f_at.getPrototypeString(False, False))
    else:
        data = listing.getDefinedDataContaining(addr)
        if data is not None and data.isDefined():
            ty = str(data.getDataType().getDisplayName())

    eol = listing.getComment(CommentType.EOL, addr)
    rpt = listing.getComment(CommentType.REPEATABLE, addr)
    plate = listing.getComment(CommentType.PLATE, addr)
    pre = listing.getComment(CommentType.PRE, addr)
    post = listing.getComment(CommentType.POST, addr)
    ant_parts = [str(p) for p in (plate, pre) if p]
    anterior = "\n".join(ant_parts) if ant_parts else None
    posterior = str(post) if post else None

    func_flags = None
    if f is not None:
        ff = 0
        if f.hasNoReturn():
            ff |= 0x01  # FUNC_NORET
        if f.isExternal() or f.getSignatureSource() == SourceType.IMPORTED:
            ff |= 0x04  # FUNC_LIB
        if f.isThunk():
            ff |= 0x80  # FUNC_THUNK
        func_flags = ff

    return {
        "ea": ea,
        "file_offset": _file_offset_of(addr),
        "seg": _seg_name(ea),
        "name": sym_name,
        "demangled": demangled,
        "func_name": func_name,
        "func_ea": func_ea,
        "ty": ty,
        "comment": str(eol) if eol else None,
        "rpt_comment": str(rpt) if rpt else None,
        "raw_bytes": _read_bytes_safe(addr, 16),
        "anterior": anterior,
        "posterior": posterior,
        "item_color": _get_item_color(addr),
        "func_flags": func_flags,
    }


def _parse_hex_pattern(query):
    tokens = query.strip().split()
    if not tokens:
        raise ValueError("empty byte pattern")
    vals = []
    masks = []
    for tok in tokens:
        if tok in ("?", "??", "**"):
            vals.append(0)
            masks.append(0)
        else:
            b = int(tok, 16)
            if not 0 <= b <= 0xFF:
                raise ValueError(f"invalid hex byte: {tok}")
            vals.append(b - 256 if b >= 128 else b)
            masks.append(-1)
    return jpype.JArray(jpype.JByte)(vals), jpype.JArray(jpype.JByte)(masks)


def _rpc_search(params):
    program = _program()
    kind = str(params.get("kind", "text")).lower()
    query = str(params.get("query", "")).strip()
    limit = max(1, min(2000, int(params.get("limit", 200))))
    if not query:
        return []

    hits = []
    seen = set()

    def _add_hit(ea, preview):
        if ea in seen or len(hits) >= limit:
            return
        seen.add(ea)
        addr = _address(ea)
        ctx = _func_name(addr) or _seg_name(ea)
        hits.append({"ea": ea, "context": ctx, "preview": preview})

    if kind == "bytes":
        vals, masks = _parse_hex_pattern(query)
        mem = program.getMemory()
        for block in _all_blocks(program):
            if not block.isInitialized():
                continue
            cur = block.getStart()
            end = block.getEnd()
            while cur is not None and cur.compareTo(end) <= 0 and len(hits) < limit:
                found = mem.findBytes(cur, end, vals, masks, True, MONITOR)
                if found is None:
                    break
                fea = _addr_ea(found)
                _add_hit(fea, _hex_bytes_str(found, len(vals)))
                if found.compareTo(end) >= 0:
                    break
                cur = found.add(1)
        return hits

    if kind == "immediate":
        target_val = int(query, 0)
        target_u64 = target_val & 0xFFFFFFFFFFFFFFFF
        for ins in _iter(program.getListing().getInstructions(True)):
            if len(hits) >= limit:
                break
            matched = False
            for i in range(int(ins.getNumOperands())):
                for obj in ins.getOpObjects(i):
                    if isinstance(obj, Scalar):
                        sv = int(obj.getSignedValue())
                        uv = int(obj.getUnsignedValue())
                        if sv == target_val or uv == target_u64:
                            matched = True
                            break
                if matched:
                    break
            if matched:
                _add_hit(_addr_ea(ins.getAddress()), str(ins))
        return hits

    # Default: text search across symbols, strings, comments, and instructions
    rx = _regex(query)
    for sym in _iter(program.getSymbolTable().getAllSymbols(True)):
        if len(hits) >= limit:
            return hits
        name = str(sym.getName())
        if rx.search(name):
            a = sym.getAddress()
            if a is not None and a.getAddressSpace().isMemorySpace():
                _add_hit(_addr_ea(a), name)

    for data in _iter(DefinedStringIterator.forProgram(program)):
        if len(hits) >= limit:
            return hits
        val = StringDataInstance.getStringDataInstance(data).getStringValue()
        if val is not None and rx.search(str(val)):
            _add_hit(_addr_ea(data.getAddress()), json.dumps(str(val), ensure_ascii=False))

    listing = program.getListing()
    for ctype in (CommentType.EOL, CommentType.PRE, CommentType.POST, CommentType.REPEATABLE):
        for addr in _iter(listing.getCommentAddressIterator(ctype, True)):
            if len(hits) >= limit:
                return hits
            cmt = listing.getComment(ctype, addr)
            if cmt and rx.search(str(cmt)):
                _add_hit(_addr_ea(addr), str(cmt))

    if len(hits) < limit:
        for ins in _iter(listing.getInstructions(True)):
            if len(hits) >= limit:
                break
            s = str(ins)
            if rx.search(s):
                _add_hit(_addr_ea(ins.getAddress()), s)

    return hits


def _rpc_patched_bytes(params):
    program = _program()
    out = {}
    # Chunked scan of file-backed modified bytes persisted in Ghidra's FileBytes.
    # Compares 64 KiB blocks in C-speed Python bytes so unmodified chunks skip immediately.
    max_scan_bytes = 64 * 1024 * 1024
    max_patches = 65536
    chunk_size = 64 * 1024
    scanned = 0
    try:
        orig_buf = jpype.JArray(jpype.JByte)(chunk_size)
        mod_buf = jpype.JArray(jpype.JByte)(chunk_size)
        for block in _all_blocks(program):
            if not block.isInitialized() or scanned >= max_scan_bytes or len(out) >= max_patches:
                continue
            for info in block.getSourceInfos():
                if scanned >= max_scan_bytes or len(out) >= max_patches:
                    break
                fb = info.getFileBytes()
                if fb is None:
                    continue
                base_off = int(info.getFileBytesOffset())
                length = int(info.getLength())
                start_ea = _addr_ea(info.getMinAddress())
                if length <= 0 or base_off < 0:
                    continue
                if hasattr(fb, "getOriginalBytes") and hasattr(fb, "getModifiedBytes"):
                    pos = 0
                    while pos < length and scanned < max_scan_bytes and len(out) < max_patches:
                        n = min(chunk_size, length - pos, max_scan_bytes - scanned)
                        if n == chunk_size:
                            ob, mb = orig_buf, mod_buf
                        else:
                            ob = jpype.JArray(jpype.JByte)(n)
                            mb = jpype.JArray(jpype.JByte)(n)
                        got_o = int(fb.getOriginalBytes(jpype.JLong(base_off + pos), ob))
                        got_m = int(fb.getModifiedBytes(jpype.JLong(base_off + pos), mb))
                        got = min(got_o, got_m, n)
                        if got <= 0:
                            break
                        raw_o = bytes(ob)[:got]
                        raw_m = bytes(mb)[:got]
                        if raw_o != raw_m:
                            for idx in range(got):
                                if raw_o[idx] != raw_m[idx]:
                                    out[start_ea + pos + idx] = (raw_o[idx], raw_m[idx])
                                    if len(out) >= max_patches:
                                        break
                        pos += got
                        scanned += got
                elif hasattr(fb, "getOriginalByte") and hasattr(fb, "getModifiedByte"):
                    limit = min(length, max_scan_bytes - scanned)
                    for i in range(limit):
                        orig = int(fb.getOriginalByte(jpype.JLong(base_off + i))) & 0xFF
                        mod = int(fb.getModifiedByte(jpype.JLong(base_off + i))) & 0xFF
                        if orig != mod:
                            out[start_ea + i] = (orig, mod)
                            if len(out) >= max_patches:
                                break
                    scanned += limit
    except Exception:
        pass

    for ea, pair in _PATCHED_BYTES.items():
        out[ea] = pair

    return [
        {"ea": ea, "original": orig, "patched": mod}
        for ea, (orig, mod) in sorted(out.items())
    ]


# ---------------------------------------------------------------------------
# Mutations (all transactional for undo/redo)
# ---------------------------------------------------------------------------


def _mutation(ea, summary, invalidated):
    return {
        "ea": int(ea) if ea is not None else None,
        "summary": summary,
        "invalidated": list(invalidated),
    }


def _rpc_rename(params):
    target = params["target"]
    name = str(params["name"]).strip()
    if not name:
        raise ValueError("new name must not be empty")
    res = rename(target, name)
    ea = int(res["ea"], 16)
    return _mutation(ea, f"Renamed {res['old'] or _hex(ea)} to {res['new']}", ["disasm", "cfg", "pseudo", "functions", "tables"])


def _rpc_rename_lvar(params):
    f = func(params["func_ea"])
    func_ea = _addr_ea(f.getEntryPoint())
    old_name = str(params["old_name"]).strip()
    new_name = str(params["new_name"]).strip()
    if not old_name or not new_name:
        raise ValueError("old_name and new_name must not be empty")

    program = _program()
    renamed = False
    decomp, _ = _ensure_decomp()
    if decomp is not None and HighFunctionDBUtil is not None:
        res = decomp.decompileFunction(f, 60, MONITOR)
        if res.decompileCompleted() and res.getHighFunction() is not None:
            lsm = res.getHighFunction().getLocalSymbolMap()
            for sym in _iter(lsm.getSymbols()):
                if str(sym.getName()) == old_name:
                    with pyghidra.transaction(program, f"omp rename_lvar {old_name}"):
                        HighFunctionDBUtil.updateDBVariable(sym, new_name, None, SourceType.USER_DEFINED)
                    renamed = True
                    break

    if not renamed:
        for var in f.getAllVariables():
            if str(var.getName()) == old_name:
                with pyghidra.transaction(program, f"omp rename_lvar {old_name}"):
                    var.setName(new_name, SourceType.USER_DEFINED)
                renamed = True
                break

    if not renamed:
        raise LookupError(f"local variable '{old_name}' not found in {f.getName()}")

    _invalidate_caches()
    return _mutation(func_ea, f"Renamed local {old_name} to {new_name}", ["pseudo", "disasm"])


def _rpc_comment(params):
    target = params.get("ea") if params.get("ea") is not None else params.get("target")
    ea = resolve(target)
    text = str(params.get("text", ""))
    repeatable = bool(params.get("repeatable", False))
    kind = str(params.get("kind") or ("repeatable" if repeatable else "regular")).lower()

    program = _program()
    address = _address(ea)
    value = text if text else None

    if kind in ("anterior", "pseudo"):
        ctype = CommentType.PRE
    elif kind == "posterior":
        ctype = CommentType.POST
    elif kind == "repeatable":
        ctype = CommentType.REPEATABLE
    else:
        ctype = CommentType.REPEATABLE if repeatable else CommentType.EOL

    with pyghidra.transaction(program, "omp comment"):
        program.getListing().setComment(address, ctype, value)
        f = program.getFunctionManager().getFunctionAt(address)
        if f is not None and ctype in (CommentType.EOL, CommentType.REPEATABLE):
            if ctype == CommentType.REPEATABLE:
                f.setRepeatableComment(value)
            else:
                f.setComment(value)

    _invalidate_caches()
    action = "Cleared comment" if value is None else "Updated comment"
    return _mutation(ea, f"{action} at {_hex(ea)}", ["disasm", "cfg", "pseudo"])


def _rpc_set_type(params):
    res = set_type(params["target"], params["decl"])
    ea = int(res["ea"], 16)
    return _mutation(ea, f"Set type at {_hex(ea)} to {res['type']}", ["disasm", "cfg", "pseudo", "functions", "types"])


def _rpc_upsert_type(params):
    decl = str(params["decl"]).strip()
    if not decl:
        raise ValueError("type declaration must not be empty")
    if not decl.endswith(";"):
        decl += ";"
    if CParser is None:
        raise RuntimeError("Ghidra CParser is not available")
    program = _program()
    dtm = program.getDataTypeManager()
    with pyghidra.transaction(program, "omp upsert_type"):
        parser = CParser(dtm)
        dt = parser.parse(decl)
        if dt is None:
            raise ValueError("CParser produced no data type from declaration")
        added = dtm.addDataType(dt, DataTypeConflictHandler.REPLACE_HANDLER)
        tname = str(added.getName()) if added is not None else str(dt.getName())
    _invalidate_caches()
    return _mutation(None, f"Upserted type {tname}", ["types", "disasm", "pseudo"])


def _rpc_delete_type(params):
    name = str(params["name"]).strip()
    dt, _ = _find_type_by_name(name)
    program = _program()
    dtm = program.getDataTypeManager()
    with pyghidra.transaction(program, f"omp delete_type {name}"):
        if not dtm.remove(dt, MONITOR):
            raise RuntimeError(f"failed to remove type {name}")
    _invalidate_caches()
    return _mutation(None, f"Deleted type {name}", ["types", "disasm", "pseudo"])


def _rpc_make_code(params):
    ea = resolve(params["ea"])
    program = _program()
    address = _address(ea)
    with pyghidra.transaction(program, "omp make_code"):
        listing = program.getListing()
        existing = listing.getDefinedDataContaining(address)
        if existing is not None:
            listing.clearCodeUnits(existing.getMinAddress(), existing.getMaxAddress(), False)
        cmd = DisassembleCommand(address, None, True)
        if not cmd.applyTo(program):
            raise ValueError(str(cmd.getStatusMsg()))
    _invalidate_caches()
    return _mutation(ea, f"Disassembled at {_hex(ea)}", ["disasm", "cfg", "nav_band"])


def _rpc_make_data(params):
    ea = resolve(params["ea"])
    size = int(params.get("size", 1))
    dt_map = {
        1: ByteDataType.dataType,
        2: WordDataType.dataType,
        4: DWordDataType.dataType,
        8: QWordDataType.dataType,
    }
    dt = dt_map.get(size) or Undefined.getUndefinedDataType(max(1, size))
    program = _program()
    address = _address(ea)
    with pyghidra.transaction(program, "omp make_data"):
        DataUtilities.createData(program, address, dt, -1, ClearDataMode.CLEAR_ALL_CONFLICT_DATA)
    _invalidate_caches()
    return _mutation(ea, f"Defined {size}-byte data at {_hex(ea)}", ["disasm", "nav_band"])


def _rpc_make_string(params):
    ea = resolve(params["ea"])
    program = _program()
    address = _address(ea)
    with pyghidra.transaction(program, "omp make_string"):
        DataUtilities.createData(
            program, address, StringDataType.dataType, -1, ClearDataMode.CLEAR_ALL_CONFLICT_DATA
        )
    _invalidate_caches()
    return _mutation(ea, f"Defined string at {_hex(ea)}", ["disasm", "strings", "nav_band"])


def _rpc_make_array(params):
    ea = resolve(params["ea"])
    count = max(1, int(params["count"]))
    program = _program()
    address = _address(ea)
    existing = program.getListing().getDefinedDataAt(address)
    elem_dt = existing.getDataType() if existing is not None else ByteDataType.dataType
    elem_len = max(1, int(elem_dt.getLength()))
    arr_dt = ArrayDataType(elem_dt, count, elem_len)
    with pyghidra.transaction(program, "omp make_array"):
        DataUtilities.createData(program, address, arr_dt, -1, ClearDataMode.CLEAR_ALL_CONFLICT_DATA)
    _invalidate_caches()
    return _mutation(ea, f"Defined array[{count}] at {_hex(ea)}", ["disasm", "nav_band"])


def _rpc_undefine(params):
    ea = resolve(params["ea"])
    program = _program()
    address = _address(ea)
    listing = program.getListing()
    cu = listing.getCodeUnitContaining(address)
    start_a = cu.getMinAddress() if cu is not None else address
    end_a = cu.getMaxAddress() if cu is not None else address
    with pyghidra.transaction(program, "omp undefine"):
        cleared = False
        if ClearCmd is not None and ClearOptions is not None:
            try:
                opts = ClearOptions(False)
                opts.setClearCode(True)
                cmd = ClearCmd(AddressSet(start_a, end_a), opts)
                cleared = bool(cmd.applyTo(program, MONITOR))
            except Exception:
                cleared = False
        if not cleared:
            listing.clearCodeUnits(start_a, end_a, False)
    _invalidate_caches()
    return _mutation(ea, f"Undefined at {_hex(ea)}", ["disasm", "cfg", "functions", "strings", "nav_band"])


def _rpc_make_function(params):
    target = params.get("ea") if params.get("ea") is not None else params.get("target")
    res = make_function(target)
    ea = int(res["ea"], 16)
    return _mutation(ea, f"Created function {res['name']} at {_hex(ea)}", ["disasm", "cfg", "pseudo", "functions", "nav_band"])


def _parse_data_type(decl):
    """Parse a C type expression or alias into a Ghidra DataType."""
    program = _program()
    dtm = program.getDataTypeManager()
    text = str(decl or "").strip().rstrip("; ")
    if not text:
        raise ValueError("type declaration must not be empty")

    # Normalize common Rust/short C integer aliases.
    ptr_size = int(program.getDefaultPointerSize())
    aliases = {
        "u8": "uint8_t",
        "u16": "uint16_t",
        "u32": "uint32_t",
        "u64": "uint64_t",
        "i8": "int8_t",
        "i16": "int16_t",
        "i32": "int32_t",
        "i64": "int64_t",
        "usize": "uint64_t" if ptr_size == 8 else "uint32_t",
        "isize": "int64_t" if ptr_size == 8 else "int32_t",
    }

    candidates = [text]
    m_alias = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)(.*)$", text)
    if m_alias and m_alias.group(1) in aliases:
        candidates.append(aliases[m_alias.group(1)] + m_alias.group(2))

    last_err = None
    for cand in candidates:
        for allowed in (AllowedDataTypes.FIXED_LENGTH, AllowedDataTypes.ALL):
            try:
                dt = DataTypeParser(dtm, dtm, None, allowed).parse(cand)
                if dt is not None:
                    return dt
            except Exception as e:
                last_err = e

    # Fallback: resolve named local type with optional pointer suffixes (`MyStruct *`).
    ptr_depth = 0
    base_name = text
    while base_name.endswith("*"):
        ptr_depth += 1
        base_name = base_name[:-1].strip()
    if base_name.startswith(("struct ", "union ", "enum ")):
        base_name = base_name.split(None, 1)[1].strip()
    try:
        dt, _ = _find_type_by_name(base_name)
        for _ in range(ptr_depth):
            dt = PointerDataType(dt, ptr_size)
        return dt
    except Exception:
        pass

    raise ValueError(f"failed to parse data type '{text}': {last_err}")


def _apply_equate(eq_table, address, op_index, label, sval):
    """Attach an equate named `label` for value `sval` to `(address, op_index)`."""
    jval = jpype.JLong(int(sval))
    eq = eq_table.getEquate(label)
    if eq is not None:
        try:
            if int(eq.getValue()) != int(sval):
                # Equate name already exists with a different value: disambiguate cleanly.
                uval = int(sval) & 0xFFFFFFFFFFFFFFFF
                alt = f"{label}_0x{uval:x}"
                eq = eq_table.getEquate(alt)
                if eq is None:
                    eq = eq_table.createEquate(alt, jval)
        except Exception:
            pass
    else:
        eq = eq_table.createEquate(label, jval)
    eq.addReference(address, op_index)


def _rpc_make_string_ex(params):
    ea = resolve(params["ea"])
    encoding = str(params.get("encoding", "c")).lower()
    length = params.get("length")
    len_arg = int(length) if length is not None and int(length) > 0 else -1

    def _pick(*classes):
        for cls in classes:
            if cls is not None:
                return cls.dataType
        return StringDataType.dataType

    if encoding == "c":
        dt = _pick(TerminatedStringDataType if len_arg < 0 else None, StringDataType)
    elif encoding in ("utf16_le", "utf16_be"):
        dt = _pick(TerminatedUnicodeDataType if len_arg < 0 else None, UnicodeDataType, StringDataType)
    elif encoding in ("utf32_le", "utf32_be"):
        dt = _pick(TerminatedUnicode32DataType if len_arg < 0 else None, Unicode32DataType, UnicodeDataType, StringDataType)
    elif encoding == "pascal1":
        dt = _pick(PascalString255DataType, PascalStringDataType, StringDataType)
    elif encoding in ("pascal2", "pascal4", "delphi"):
        dt = _pick(PascalStringDataType, PascalUnicodeDataType, PascalString255DataType, StringDataType)
    else:
        raise ValueError(f"unsupported string encoding: {encoding}")

    program = _program()
    address = _address(ea)
    with pyghidra.transaction(program, f"omp make_string_ex {encoding}"):
        DataUtilities.createData(program, address, dt, len_arg, ClearDataMode.CLEAR_ALL_CONFLICT_DATA)
    _invalidate_caches()
    return _mutation(ea, f"Defined {encoding} string at {_hex(ea)}", ["disasm", "strings", "nav_band"])


def _rpc_make_data_ex(params):
    ea = resolve(params["ea"])
    kind = str(params.get("kind", "byte")).lower()
    struct_name = params.get("struct_name")
    count = params.get("count")
    count_val = int(count) if count is not None and int(count) > 0 else None

    if kind == "byte":
        dt = ByteDataType.dataType
    elif kind == "word":
        dt = WordDataType.dataType
    elif kind == "dword":
        dt = DWordDataType.dataType
    elif kind == "qword":
        dt = QWordDataType.dataType
    elif kind == "oword":
        if UnsignedInteger16DataType is not None:
            dt = UnsignedInteger16DataType.dataType
        elif Undefined16DataType is not None:
            dt = Undefined16DataType.dataType
        else:
            dt = Undefined.getUndefinedDataType(16)
    elif kind == "float":
        dt = FloatDataType.dataType if FloatDataType is not None else DWordDataType.dataType
    elif kind == "double":
        dt = DoubleDataType.dataType if DoubleDataType is not None else QWordDataType.dataType
    elif kind == "align":
        dt = AlignmentDataType.dataType if AlignmentDataType is not None else ByteDataType.dataType
    elif kind == "struct":
        if not struct_name:
            raise ValueError("make_data_ex with kind='struct' requires 'struct_name'")
        dt = _parse_data_type(struct_name)
    else:
        raise ValueError(f"unsupported data kind: {kind}")

    len_arg = -1
    if kind == "align":
        len_arg = count_val if count_val is not None else -1
    elif count_val is not None and count_val > 1:
        elem_len = max(1, int(dt.getLength()))
        dt = ArrayDataType(dt, count_val, elem_len)

    program = _program()
    address = _address(ea)
    with pyghidra.transaction(program, f"omp make_data_ex {kind}"):
        DataUtilities.createData(program, address, dt, len_arg, ClearDataMode.CLEAR_ALL_CONFLICT_DATA)
    _invalidate_caches()
    label = f"{struct_name}" if kind == "struct" else kind
    suffix = f"[{count_val}]" if (count_val is not None and count_val > 1 and kind != "align") else ""
    return _mutation(ea, f"Defined {label}{suffix} at {_hex(ea)}", ["disasm", "nav_band"])


def _rpc_set_operand_repr(params):
    return _rpc_set_operand_repr_ex(params)


def _rpc_set_operand_repr_ex(params):
    ea = resolve(params["ea"])
    op_index = int(params["op_index"])
    repr_kind = str(params["repr"]).lower()
    target = params.get("target")
    delta = params.get("delta")
    delta_val = int(delta) if delta is not None else 0

    program = _program()
    address = _address(ea)
    ins = program.getListing().getInstructionAt(address)
    if ins is None:
        raise LookupError(f"no instruction at {_hex(ea)}")

    scalar = None
    for obj in ins.getOpObjects(op_index):
        if isinstance(obj, Scalar):
            scalar = obj
            break

    def _require_scalar():
        if scalar is None:
            raise ValueError(f"operand {op_index} at {_hex(ea)} has no scalar immediate")
        u = int(scalar.getUnsignedValue())
        s = int(scalar.getSignedValue())
        bits = max(8, int(scalar.bitLength()))
        m = (1 << bits) - 1
        return u, s, bits, m

    with pyghidra.transaction(program, f"omp set_operand_repr_ex {repr_kind}"):
        eq_table = program.getEquateTable()
        ref_mgr = program.getReferenceManager()

        # Clear existing equates on this operand before applying the new representation.
        for eq in list(eq_table.getEquates(address, op_index)):
            eq.removeReference(address, op_index)

        if repr_kind == "clear":
            for ref in list(ins.getOperandReferences(op_index)):
                if ref.getSource() == SourceType.USER_DEFINED:
                    ref_mgr.delete(ref)
        elif repr_kind == "hex":
            pass
        elif repr_kind == "offset":
            if target:
                base_ea = resolve(str(target).strip())
                target_ea = base_ea + delta_val
            else:
                uval, _, _, _ = _require_scalar()
                target_ea = (uval + delta_val) & 0xFFFFFFFFFFFFFFFF
            ref_mgr.addMemoryReference(
                address, _address(target_ea), RefType.DATA, SourceType.USER_DEFINED, op_index
            )
        elif repr_kind == "decimal":
            _, sval, _, _ = _require_scalar()
            _apply_equate(eq_table, address, op_index, str(sval), sval)
        elif repr_kind == "binary":
            uval, sval, _, _ = _require_scalar()
            _apply_equate(eq_table, address, op_index, bin(uval), sval)
        elif repr_kind == "octal":
            uval, sval, _, _ = _require_scalar()
            _apply_equate(eq_table, address, op_index, oct(uval), sval)
        elif repr_kind == "char":
            uval, sval, _, _ = _require_scalar()
            if uval <= 0xFF:
                ch = chr(uval) if 32 <= uval < 127 else f"\\x{uval:02x}"
                label = f"'{ch}'"
            else:
                chars = []
                tmp = uval
                while tmp > 0:
                    b = tmp & 0xFF
                    chars.append(chr(b) if 32 <= b < 127 else f"\\x{b:02x}")
                    tmp >>= 8
                label = "'" + "".join(reversed(chars)) + "'"
            _apply_equate(eq_table, address, op_index, label, sval)
        elif repr_kind == "float":
            uval, sval, bit_len, _ = _require_scalar()
            if bit_len <= 32:
                fval = struct.unpack("<f", struct.pack("<I", uval & 0xFFFFFFFF))[0]
                label = f"{fval:g}f"
            else:
                fval = struct.unpack("<d", struct.pack("<Q", uval & 0xFFFFFFFFFFFFFFFF))[0]
                label = f"{fval:g}"
            _apply_equate(eq_table, address, op_index, label, sval)
        elif repr_kind == "leading_zeroes":
            uval, sval, bit_len, _ = _require_scalar()
            nibbles = max(2, (bit_len + 3) // 4)
            label = f"0x{uval:0{nibbles}x}"
            _apply_equate(eq_table, address, op_index, label, sval)
        elif repr_kind == "negate":
            _, sval, _, mask = _require_scalar()
            label = f"-0x{(-sval) & mask:x}"
            _apply_equate(eq_table, address, op_index, label, sval)
        elif repr_kind == "invert":
            uval, sval, _, mask = _require_scalar()
            label = f"~0x{(~uval) & mask:x}"
            _apply_equate(eq_table, address, op_index, label, sval)
        elif repr_kind == "stack_var":
            f = program.getFunctionManager().getFunctionContaining(address)
            if f is None:
                raise LookupError(f"no enclosing function at {_hex(ea)}")
            off = None
            if target:
                tname = str(target).strip()
                for sv in f.getStackFrame().getStackVariables():
                    if str(sv.getName()) == tname:
                        off = int(sv.getStackOffset()) + delta_val
                        break
            if off is None:
                _, sval, _, _ = _require_scalar()
                off = sval + delta_val
            ref_mgr.addStackReference(address, op_index, int(off), RefType.DATA, SourceType.USER_DEFINED)
        elif repr_kind == "struct_offset":
            if not target:
                raise ValueError("struct_offset requires 'target' struct name")
            sname = str(target).strip()
            dt, dkind = _find_type_by_name(sname)
            if dkind not in ("struct", "union"):
                raise ValueError(f"type '{sname}' is not a struct or union")
            _, sval, _, _ = _require_scalar()
            off = sval + delta_val
            comp = dt.getComponentAt(int(off)) if off >= 0 else None
            if comp is None and off >= 0:
                comp = dt.getComponentContaining(int(off))
            if comp is not None:
                fname = str(comp.getFieldName() or f"field_0x{int(comp.getOffset()):x}")
                extra = off - int(comp.getOffset())
                label = f"{sname}.{fname}" if extra == 0 else f"{sname}.{fname}+{extra:#x}"
            else:
                label = f"{sname}+{off:#x}"
            _apply_equate(eq_table, address, op_index, label, sval)
        elif repr_kind == "enum":
            if not target:
                raise ValueError("enum repr requires 'target' enum name")
            ename = str(target).strip()
            dt, dkind = _find_type_by_name(ename)
            if dkind != "enum":
                raise ValueError(f"type '{ename}' is not an enum")
            uval, sval, _, _ = _require_scalar()
            member = dt.getName(jpype.JLong(sval))
            if member is None:
                member = dt.getName(jpype.JLong(uval))
            if member is None:
                # Attempt bitflag decomposition for enums with power-of-two flags.
                parts = []
                rem = uval
                for mn in dt.getNames():
                    mv = int(dt.getValue(str(mn))) & 0xFFFFFFFFFFFFFFFF
                    if mv != 0 and (rem & mv) == mv:
                        parts.append(str(mn))
                        rem &= ~mv
                if parts and rem == 0:
                    member = "|".join(parts)
            if member is None:
                raise LookupError(f"no enumerator in '{ename}' matches {sval:#x}")
            _apply_equate(eq_table, address, op_index, str(member), sval)
        elif repr_kind == "manual":
            if not target or not str(target).strip():
                raise ValueError("manual repr requires non-empty 'target' text")
            label = str(target).strip()
            if scalar is not None:
                _, sval, _, _ = _require_scalar()
                _apply_equate(eq_table, address, op_index, label, sval)
            else:
                program.getListing().setComment(address, CommentType.EOL, label)
        else:
            raise ValueError(f"unsupported operand repr: {repr_kind}")

    _invalidate_caches()
    return _mutation(ea, f"Set operand {op_index} to {repr_kind} at {_hex(ea)}", ["disasm", "cfg"])


def _rpc_delete_function(params):
    f = func(params["ea"])
    entry = f.getEntryPoint()
    fea = _addr_ea(entry)
    fname = str(f.getName())
    program = _program()
    with pyghidra.transaction(program, f"omp delete_function {fname}"):
        deleted = False
        if DeleteFunctionCmd is not None:
            try:
                cmd = DeleteFunctionCmd(entry)
                deleted = bool(cmd.applyTo(program))
            except Exception:
                deleted = False
        if not deleted:
            program.getFunctionManager().removeFunction(entry)
    _invalidate_caches()
    return _mutation(fea, f"Deleted function {fname} at {_hex(fea)}", ["disasm", "cfg", "pseudo", "functions", "nav_band"])


def _rpc_edit_function(params):
    f = func(params["ea"])
    program = _program()
    fea = _addr_ea(f.getEntryPoint())
    fname = str(f.getName())

    start_ea = params.get("start_ea")
    end_ea = params.get("end_ea")
    noreturn = params.get("noreturn")
    library = params.get("library")
    thunk = params.get("thunk")
    color = params.get("color")

    with pyghidra.transaction(program, f"omp edit_function {fname}"):
        if noreturn is not None:
            f.setNoReturn(bool(noreturn))
        if library is not None:
            try:
                if bool(library):
                    f.addTag("library")
                else:
                    f.removeTag("library")
            except Exception:
                pass
        if thunk is not None:
            if not bool(thunk) and f.isThunk():
                f.setThunkedFunction(None)
            elif bool(thunk) and not f.isThunk():
                ins = program.getListing().getInstructionAt(f.getEntryPoint())
                if ins is not None:
                    for dst in (ins.getFlows() or []):
                        tf = program.getFunctionManager().getFunctionAt(dst)
                        if tf is not None and tf != f:
                            f.setThunkedFunction(tf)
                            break
        if start_ea is not None or end_ea is not None:
            cur_min = _addr_ea(f.getBody().getMinAddress())
            cur_max_excl = _addr_ea(f.getBody().getMaxAddress()) + 1
            new_start = _parse_ea_loose(start_ea) if start_ea is not None else cur_min
            new_end_excl = _parse_ea_loose(end_ea) if end_ea is not None else cur_max_excl
            if new_end_excl <= new_start:
                raise ValueError("function end_ea must be greater than start_ea")
            new_body = AddressSet(_address(new_start), _address(new_end_excl - 1))
            if start_ea is not None and new_start != fea:
                # Entry point moved: recreate function at new_start with the updated body.
                sig = f.getSignature()
                noret = bool(f.hasNoReturn())
                program.getFunctionManager().removeFunction(f.getEntryPoint())
                nf = program.getFunctionManager().createFunction(
                    fname, _address(new_start), new_body, SourceType.USER_DEFINED
                )
                if nf is not None:
                    nf.setNoReturn(noret)
                    try:
                        ApplyFunctionSignatureCmd(_address(new_start), sig, SourceType.USER_DEFINED).applyTo(program)
                    except Exception:
                        pass
                    f = nf
                    fea = new_start
            else:
                f.setBody(new_body)
        if color is not None:
            rgb = None if int(color) == 0xFFFFFFFF else (int(color) & 0xFFFFFF)
            _set_item_color_in_tx(program, f.getEntryPoint(), rgb)

    _invalidate_caches()
    return _mutation(fea, f"Updated function {f.getName()}", ["disasm", "cfg", "pseudo", "functions", "nav_band"])


def _rpc_set_func_end(params):
    f = func(params["ea"])
    program = _program()
    fea = _addr_ea(f.getEntryPoint())
    end_ea = _parse_ea_loose(params["end_ea"])
    start_ea = _addr_ea(f.getBody().getMinAddress())
    if end_ea <= start_ea:
        raise ValueError(f"end_ea ({_hex(end_ea)}) must be greater than function start ({_hex(start_ea)})")
    with pyghidra.transaction(program, f"omp set_func_end {f.getName()}"):
        f.setBody(AddressSet(_address(start_ea), _address(end_ea - 1)))
    _invalidate_caches()
    return _mutation(fea, f"Set end of {f.getName()} to {_hex(end_ea)}", ["disasm", "cfg", "pseudo", "functions", "nav_band"])


def _rpc_get_stack_frame(params):
    f = func(params["func_ea"])
    program = _program()
    fea = _addr_ea(f.getEntryPoint())
    sf = f.getStackFrame()
    ptr_size = int(program.getDefaultPointerSize())

    frame_size = max(0, int(sf.getFrameSize()))
    lvars_size = max(0, int(sf.getLocalSize()))
    args_size = max(0, int(sf.getParameterSize()))
    ret_off = int(sf.getReturnAddressOffset())
    param_off = int(sf.getParameterOffset())
    saved_regs_size = max(0, frame_size - lvars_size - args_size)

    vars_out = []
    has_ret_slot = False
    for v in sf.getStackVariables():
        off = int(v.getStackOffset())
        sz = max(0, int(v.getLength()))
        vname = str(v.getName())
        dt = v.getDataType()
        vty = str(dt.getDisplayName()) if dt is not None else ""
        try:
            is_arg = bool(v.isParameter())
        except Exception:
            is_arg = (off >= param_off) if sf.growsNegative() else (off <= param_off)
        cmt = str(v.getComment()) if v.getComment() else None
        if off <= ret_off < off + max(sz, 1):
            has_ret_slot = True
        vars_out.append({
            "offset": off,
            "size": sz,
            "name": vname,
            "ty": vty,
            "is_arg": is_arg,
            "is_special": False,
            "comment": cmt,
        })

    if not has_ret_slot:
        vars_out.append({
            "offset": ret_off,
            "size": ptr_size,
            "name": " r",
            "ty": "void *",
            "is_arg": False,
            "is_special": True,
            "comment": "return address",
        })

    vars_out.sort(key=lambda item: item["offset"])
    return {
        "func_ea": fea,
        "func_name": str(f.getName()),
        "frame_size": frame_size,
        "lvars_size": lvars_size,
        "saved_regs_size": saved_regs_size,
        "args_size": args_size,
        "vars": vars_out,
    }


def _rpc_rename_stack_var(params):
    f = func(params["func_ea"])
    fea = _addr_ea(f.getEntryPoint())
    offset = int(params["offset"])
    name = str(params["name"]).strip()
    if not name:
        raise ValueError("stack variable name must not be empty")
    program = _program()
    sf = f.getStackFrame()
    var = sf.getVariableContaining(offset)
    with pyghidra.transaction(program, f"omp rename_stack_var {name}"):
        if var is not None:
            var.setName(name, SourceType.USER_DEFINED)
        else:
            dt = Undefined.getUndefinedDataType(int(program.getDefaultPointerSize()))
            sf.createVariable(name, offset, dt, SourceType.USER_DEFINED)
    _invalidate_caches()
    return _mutation(fea, f"Renamed stack variable at {offset:+#x} to {name}", ["disasm", "cfg", "pseudo"])


def _rpc_set_stack_var_type(params):
    f = func(params["func_ea"])
    fea = _addr_ea(f.getEntryPoint())
    offset = int(params["offset"])
    decl = str(params["decl"]).strip()
    dt = _parse_data_type(decl)
    program = _program()
    sf = f.getStackFrame()
    var = sf.getVariableContaining(offset)
    with pyghidra.transaction(program, f"omp set_stack_var_type {offset:+#x}"):
        if var is not None:
            var.setDataType(dt, SourceType.USER_DEFINED)
        else:
            sf.createVariable(None, offset, dt, SourceType.USER_DEFINED)
    _invalidate_caches()
    return _mutation(fea, f"Set stack variable at {offset:+#x} to {dt.getDisplayName()}", ["disasm", "cfg", "pseudo"])


def _rpc_set_sp_delta(params):
    f = func(params["func_ea"])
    ea = resolve(params["ea"])
    delta = int(params["delta"])
    program = _program()
    addr = _address(ea)
    with pyghidra.transaction(program, f"omp set_sp_delta {_hex(ea)}"):
        applied = False
        if CallDepthChangeInfo is not None and hasattr(CallDepthChangeInfo, "setStackDepthChange"):
            try:
                CallDepthChangeInfo.setStackDepthChange(program, addr, int(delta))
                applied = True
            except Exception:
                applied = False
        if not applied:
            f.setStackPurgeSize(int(delta))
    _invalidate_caches()
    return _mutation(ea, f"Set SP delta at {_hex(ea)} to {delta:+#x}", ["disasm", "cfg", "pseudo"])


def _rpc_rename_register(params):
    f = func(params["func_ea"])
    fea = _addr_ea(f.getEntryPoint())
    reg_name = str(params["reg"]).strip()
    new_name = str(params.get("name", "")).strip()
    cmt = params.get("comment")
    program = _program()
    reg = (
        program.getRegister(reg_name)
        or program.getRegister(reg_name.upper())
        or program.getRegister(reg_name.lower())
    )
    if reg is None:
        raise LookupError(f"unknown register: {reg_name}")

    with pyghidra.transaction(program, f"omp rename_register {reg_name}"):
        existing = None
        for v in f.getAllVariables():
            try:
                if v.isRegisterVariable() and v.getRegister() == reg:
                    existing = v
                    break
            except Exception:
                continue
        if existing is not None:
            if new_name:
                existing.setName(new_name, SourceType.USER_DEFINED)
                if cmt is not None:
                    existing.setComment(str(cmt) if cmt else None)
            else:
                if not existing.isParameter():
                    f.removeVariable(existing)
        elif new_name:
            if LocalVariableImpl is None or VariableStorage is None:
                raise RuntimeError("LocalVariableImpl/VariableStorage unavailable")
            dt = Undefined.getUndefinedDataType(max(1, int(reg.getMinimumByteSize())))
            storage = VariableStorage(program, reg)
            lv = LocalVariableImpl(new_name, 0, dt, storage, program)
            added = f.addLocalVariable(lv, SourceType.USER_DEFINED)
            if cmt is not None and added is not None:
                added.setComment(str(cmt) if cmt else None)
    _invalidate_caches()
    return _mutation(fea, f"Renamed register {reg_name} to {new_name or '(default)'} in {f.getName()}", ["disasm", "cfg", "pseudo"])


def _rpc_set_lvar_type(params):
    f = func(params["func_ea"])
    fea = _addr_ea(f.getEntryPoint())
    vname = str(params["name"]).strip()
    decl = str(params["decl"]).strip()
    if not vname:
        raise ValueError("local variable name must not be empty")
    dt = _parse_data_type(decl)
    program = _program()

    updated = False
    decomp, _ = _ensure_decomp()
    if decomp is not None and HighFunctionDBUtil is not None:
        res = decomp.decompileFunction(f, 60, MONITOR)
        if res.decompileCompleted() and res.getHighFunction() is not None:
            lsm = res.getHighFunction().getLocalSymbolMap()
            for sym in _iter(lsm.getSymbols()):
                if str(sym.getName()) == vname:
                    with pyghidra.transaction(program, f"omp set_lvar_type {vname}"):
                        HighFunctionDBUtil.updateDBVariable(sym, None, dt, SourceType.USER_DEFINED)
                    updated = True
                    break

    if not updated:
        for var in f.getAllVariables():
            if str(var.getName()) == vname:
                with pyghidra.transaction(program, f"omp set_lvar_type {vname}"):
                    var.setDataType(dt, SourceType.USER_DEFINED)
                updated = True
                break

    if not updated:
        raise LookupError(f"local variable '{vname}' not found in {f.getName()}")

    _invalidate_caches()
    return _mutation(fea, f"Set local {vname} type to {dt.getDisplayName()}", ["pseudo", "disasm"])


def _rpc_set_lvar_comment(params):
    f = func(params["func_ea"])
    fea = _addr_ea(f.getEntryPoint())
    vname = str(params["name"]).strip()
    text = str(params.get("text", ""))
    val = text if text else None
    if not vname:
        raise ValueError("local variable name must not be empty")
    program = _program()

    target_var = None
    for var in f.getAllVariables():
        if str(var.getName()) == vname:
            target_var = var
            break

    if target_var is None:
        # Commit decompiler-only local variable to DB first so it can hold a comment.
        decomp, _ = _ensure_decomp()
        if decomp is not None and HighFunctionDBUtil is not None:
            res = decomp.decompileFunction(f, 60, MONITOR)
            if res.decompileCompleted() and res.getHighFunction() is not None:
                lsm = res.getHighFunction().getLocalSymbolMap()
                for sym in _iter(lsm.getSymbols()):
                    if str(sym.getName()) == vname:
                        with pyghidra.transaction(program, f"omp commit_lvar {vname}"):
                            HighFunctionDBUtil.updateDBVariable(sym, vname, None, SourceType.USER_DEFINED)
                        break
        for var in f.getAllVariables():
            if str(var.getName()) == vname:
                target_var = var
                break

    if target_var is None:
        raise LookupError(f"local variable '{vname}' not found in {f.getName()}")

    with pyghidra.transaction(program, f"omp set_lvar_comment {vname}"):
        target_var.setComment(val)

    _invalidate_caches()
    return _mutation(fea, f"Updated comment on local {vname}", ["pseudo", "disasm"])


def _rpc_map_lvar(params):
    raise NotImplementedError("Local variable mapping is not supported by Ghidra's decompiler")


def _rpc_unmap_lvar(params):
    raise NotImplementedError("Local variable unmapping is not supported by Ghidra's decompiler")


def _rpc_force_call_type(params):
    f = func(params["func_ea"])
    call_ea = resolve(params["call_ea"])
    decl = params.get("decl")
    program = _program()
    call_addr = _address(call_ea)
    dtm = program.getDataTypeManager()

    if HighFunctionDBUtil is None:
        raise RuntimeError("Ghidra HighFunctionDBUtil is not available")

    with pyghidra.transaction(program, f"omp force_call_type {_hex(call_ea)}"):
        if decl is None or not str(decl).strip():
            # Remove any existing call signature override symbol at call_addr.
            symtab = program.getSymbolTable()
            for sym in list(symtab.getSymbols(call_addr)):
                if sym.getParentNamespace() == f or "override" in str(sym.getName()).lower():
                    try:
                        sym.delete()
                    except Exception:
                        pass
            msg = f"Cleared call override at {_hex(call_ea)}"
        else:
            cleaned = str(decl).strip().rstrip("; ")
            sig = FunctionSignatureParser(dtm, None).parse(None, cleaned)
            HighFunctionDBUtil.writeOverride(f, call_addr, sig)
            msg = f"Applied call override at {_hex(call_ea)}: {sig}"

    _invalidate_caches()
    return _mutation(call_ea, msg, ["pseudo", "disasm"])


def _rpc_reset_decompiler(params):
    global DECOMP
    fea = _parse_ea_loose(params["func_ea"])
    if DECOMP is not None:
        try:
            if hasattr(DECOMP, "flushCache"):
                DECOMP.flushCache()
            else:
                DECOMP.dispose()
                DECOMP = None
        except Exception:
            try:
                DECOMP.dispose()
            except Exception:
                pass
            DECOMP = None
    _invalidate_caches()
    return _mutation(fea, f"Reset decompiler cache for {_hex(fea)}", ["pseudo"])


def _rpc_copy_pseudo_comments(params):
    f = func(params["func_ea"])
    fea = _addr_ea(f.getEntryPoint())
    program = _program()
    listing = program.getListing()
    copied = 0
    with pyghidra.transaction(program, f"omp copy_pseudo_comments {f.getName()}"):
        for addr in _iter(listing.getCommentAddressIterator(CommentType.PRE, f.getBody(), True)):
            pre = listing.getComment(CommentType.PRE, addr)
            if not pre:
                continue
            eol = listing.getComment(CommentType.EOL, addr)
            if not eol:
                listing.setComment(addr, CommentType.EOL, str(pre))
                copied += 1
    _invalidate_caches()
    return _mutation(fea, f"Copied {copied} pseudocode comment(s) to disassembly", ["disasm", "cfg", "pseudo"])


def _rpc_list_names(params):
    offset = max(0, int(params.get("offset", 0)))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit", 200))))
    rx = _regex(params.get("filter"))
    sort = str(params.get("sort", "address")).lower()

    program = _program()
    symtab = program.getSymbolTable()
    fm = program.getFunctionManager()
    listing = program.getListing()
    entry_eas = {_addr_ea(a) for a in _entries()}

    need_xrefs = sort == "xrefs_desc"
    need_size = sort == "size_desc"

    entries = []
    for sym in _iter(symtab.getAllSymbols(True)):
        addr = sym.getAddress()
        if addr is None or not addr.getAddressSpace().isMemorySpace():
            continue
        name = str(sym.getName())
        demangled = _demangle(name)
        if rx is not None and not (rx.search(name) or (demangled and rx.search(demangled))):
            continue
        ea = _addr_ea(addr)
        is_pub = (ea in entry_eas) or bool(sym.isExternalEntryPoint())
        is_user = sym.getSource() == SourceType.USER_DEFINED

        if _is_import_address(addr):
            kind = "import"
        elif fm.getFunctionAt(addr) is not None:
            kind = "func"
        elif is_pub:
            kind = "export"
        elif listing.getDefinedDataAt(addr) is not None:
            kind = "data"
        else:
            kind = "label"

        sort_aux = 0
        if need_xrefs:
            sort_aux = _xref_count_to(addr)
        elif need_size:
            fn = fm.getFunctionAt(addr)
            if fn is not None:
                sort_aux = int(fn.getBody().getNumAddresses())
            else:
                cu = listing.getCodeUnitAt(addr)
                sort_aux = int(cu.getLength()) if cu is not None else 0

        entries.append((ea, name, demangled, kind, is_user, is_pub, sort_aux))

    if sort == "name":
        entries.sort(key=lambda e: (e[1].lower(), e[0]))
    elif sort in ("size_desc", "xrefs_desc"):
        entries.sort(key=lambda e: (-e[6], e[0]))
    else:
        entries.sort(key=lambda e: e[0])

    total = len(entries)
    page = entries[offset:offset + limit]
    items = [
        {
            "ea": ea,
            "name": name,
            "demangled": demangled,
            "seg": _seg_name(ea),
            "kind": kind,
            "is_user": is_user,
            "is_public": is_pub,
        }
        for ea, name, demangled, kind, is_user, is_pub, _ in page
    ]
    return {"total": total, "offset": offset, "items": items}


def _rpc_list_problems(params):
    offset = max(0, int(params.get("offset", 0)))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit", 200))))
    program = _program()
    bm = program.getBookmarkManager()

    rows = []
    for btype in ("Error", "Warning"):
        for bk in _iter(bm.getBookmarksIterator(btype)):
            addr = bk.getAddress()
            if addr is None or not addr.getAddressSpace().isMemorySpace():
                continue
            ea = _addr_ea(addr)
            cat = str(bk.getCategory() or "").strip()
            kind = f"{btype}:{cat}" if cat else btype
            desc = str(bk.getComment() or cat or btype)
            rows.append({
                "ea": ea,
                "kind": kind,
                "description": desc,
                "seg": _seg_name(ea),
            })

    rows.sort(key=lambda r: (r["ea"], r["kind"]))
    total = len(rows)
    return {"total": total, "offset": offset, "items": rows[offset:offset + limit]}


def _discover_gdt_archives():
    """Find installed Ghidra `.gdt` type archives under GHIDRA_INSTALL_DIR."""
    install_dir = os.environ.get("GHIDRA_INSTALL_DIR")
    if not install_dir or not os.path.isdir(install_dir):
        return {}
    found = {}
    root = Path(install_dir) / "Ghidra" / "Features"
    if not root.is_dir():
        return found
    try:
        for p in root.rglob("*.gdt"):
            if p.is_file():
                found[p.stem] = p
    except Exception:
        pass
    return found


def _rpc_list_type_libs(params):
    program = _program()
    dtm = program.getDataTypeManager()
    out = []
    seen = set()

    # Currently linked source archives in the program's DataTypeManager.
    try:
        for sa in dtm.getSourceArchives():
            name = str(sa.getName())
            if not name or name in seen:
                continue
            seen.add(name)
            try:
                cnt = int(dtm.getDataTypes(sa).size())
            except Exception:
                cnt = 0
            atype = str(sa.getArchiveType()) if hasattr(sa, "getArchiveType") else "archive"
            out.append({
                "name": name,
                "description": f"Loaded archive ({atype})",
                "loaded": True,
                "types_count": cnt,
            })
    except Exception:
        pass

    # Available `.gdt` archives shipped with Ghidra.
    for stem, path in sorted(_discover_gdt_archives().items()):
        if stem in seen:
            continue
        seen.add(stem)
        is_loaded = stem in _LOADED_TYPE_LIBS
        out.append({
            "name": stem,
            "description": str(path.name),
            "loaded": is_loaded,
            "types_count": 0,
        })

    out.sort(key=lambda item: (not item["loaded"], item["name"].lower()))
    return out


def _rpc_load_type_lib(params):
    name = str(params["name"]).strip()
    if not name:
        raise ValueError("type library name must not be empty")
    if FileDataTypeManager is None or JavaFile is None:
        raise RuntimeError("Ghidra FileDataTypeManager is not available")

    gdt_path = None
    if os.path.isfile(name):
        gdt_path = Path(name)
    else:
        archives = _discover_gdt_archives()
        stem = name[:-4] if name.lower().endswith(".gdt") else name
        gdt_path = archives.get(stem)
        if gdt_path is None:
            for k, p in archives.items():
                if k.lower() == stem.lower():
                    gdt_path = p
                    break
    if gdt_path is None or not gdt_path.is_file():
        raise LookupError(f"Ghidra type archive (.gdt) not found: {name}")

    program = _program()
    dtm = program.getDataTypeManager()
    archive = FileDataTypeManager.openFileArchive(JavaFile(str(gdt_path)), False)
    imported = 0
    try:
        with pyghidra.transaction(program, f"omp load_type_lib {gdt_path.stem}"):
            for dt in _iter(archive.getAllDataTypes()):
                if isinstance(dt, (Structure, Union, EnumDataType, TypeDef)):
                    dtm.resolve(dt, DataTypeConflictHandler.KEEP_HANDLER)
                    imported += 1
        _LOADED_TYPE_LIBS.add(gdt_path.stem)
    finally:
        try:
            archive.close()
        except Exception:
            pass

    _invalidate_caches()
    return _mutation(None, f"Loaded type archive {gdt_path.stem} ({imported} types)", ["types", "disasm", "pseudo"])


def _rpc_list_signatures(params):
    # Ghidra does not use IDA FLIRT signatures (`capabilities.signatures = False`).
    return []


def _rpc_apply_signature(params):
    raise NotImplementedError("FLIRT signature application is not supported by Ghidra")


def _rpc_xref_tree(params):
    program = _program()
    root_ea = resolve(params["ea"])
    direction = str(params.get("dir", "to")).lower()
    max_depth = max(1, min(8, int(params.get("depth", 3))))
    want_to = direction in ("to", "callers", "in", "incoming")

    fm = program.getFunctionManager()
    max_nodes = 500
    max_children = 64
    node_count = [0]

    def _display_name(ea):
        f = fm.getFunctionAt(_address(ea))
        if f is not None:
            return str(f.getName())
        return name_of(ea)

    def _neighbors(cur_ea):
        seen = {}
        if want_to:
            for ref in _xrefs_to(cur_ea):
                fa = ref.getFromAddress()
                if fa is None or not fa.getAddressSpace().isMemorySpace():
                    continue
                cf = fm.getFunctionContaining(fa)
                target_ea = _addr_ea(cf.getEntryPoint()) if cf is not None else _addr_ea(fa)
                if target_ea == cur_ea:
                    continue
                if target_ea not in seen:
                    seen[target_ea] = _ref_kind_label(ref)
        else:
            for ref in _xrefs_from(cur_ea):
                ta = ref.getToAddress()
                if ta is None or not ta.getAddressSpace().isMemorySpace():
                    continue
                target_ea = _addr_ea(ta)
                if target_ea == cur_ea:
                    continue
                if target_ea not in seen:
                    seen[target_ea] = _ref_kind_label(ref)
        return list(seen.items())

    def _build(ea, kind, depth, path_seen):
        node_count[0] += 1
        nbrs = _neighbors(ea)
        if not nbrs:
            return {
                "ea": ea,
                "name": _display_name(ea),
                "kind": kind,
                "depth": depth,
                "children": [],
                "truncated": False,
            }
        if depth >= max_depth or node_count[0] >= max_nodes:
            return {
                "ea": ea,
                "name": _display_name(ea),
                "kind": kind,
                "depth": depth,
                "children": [],
                "truncated": True,
            }
        children = []
        truncated = len(nbrs) > max_children
        for child_ea, edge_kind in nbrs[:max_children]:
            if node_count[0] >= max_nodes:
                truncated = True
                break
            if child_ea in path_seen:
                children.append({
                    "ea": child_ea,
                    "name": _display_name(child_ea),
                    "kind": edge_kind,
                    "depth": depth + 1,
                    "children": [],
                    "truncated": True,
                })
                continue
            children.append(_build(child_ea, edge_kind, depth + 1, path_seen | {child_ea}))
        return {
            "ea": ea,
            "name": _display_name(ea),
            "kind": kind,
            "depth": depth,
            "children": children,
            "truncated": truncated,
        }

    return _build(root_ea, "root", 0, {root_ea})


def _rpc_find_next(params):
    program = _program()
    start_ea = _parse_ea_loose(params["ea"])
    kind = str(params.get("kind", "code")).lower()
    backward = bool(params.get("backward", False))
    forward = not backward

    listing = program.getListing()
    fm = program.getFunctionManager()
    start_addr = _address(start_ea)
    cu = listing.getCodeUnitContaining(start_addr)

    if forward:
        step_ea = (_addr_ea(cu.getMaxAddress()) + 1) if cu is not None else (start_ea + 1)
    else:
        base_min = _addr_ea(cu.getMinAddress()) if cu is not None else start_ea
        if base_min == 0:
            return {"ea": None}
        step_ea = base_min - 1
    step_addr = _address(step_ea)

    if kind == "code":
        it = listing.getInstructions(step_addr, forward)
        ins = it.next() if it.hasNext() else None
        return {"ea": _addr_ea(ins.getAddress()) if ins is not None else None}

    if kind == "data":
        it = listing.getDefinedData(step_addr, forward)
        dat = it.next() if it.hasNext() else None
        return {"ea": _addr_ea(dat.getAddress()) if dat is not None else None}

    if kind == "explored":
        ins_it = listing.getInstructions(step_addr, forward)
        dat_it = listing.getDefinedData(step_addr, forward)
        cands = []
        if ins_it.hasNext():
            cands.append(_addr_ea(ins_it.next().getAddress()))
        if dat_it.hasNext():
            cands.append(_addr_ea(dat_it.next().getAddress()))
        if not cands:
            return {"ea": None}
        return {"ea": min(cands) if forward else max(cands)}

    if kind == "unexplored":
        ud = (
            listing.getUndefinedDataAfter(start_addr, MONITOR)
            if forward
            else listing.getUndefinedDataBefore(start_addr, MONITOR)
        )
        if ud is not None and ud.getAddress().getAddressSpace().isMemorySpace():
            return {"ea": _addr_ea(ud.getAddress())}
        return {"ea": None}

    if kind == "not_function":
        for ins in _iter(listing.getInstructions(step_addr, forward)):
            a = ins.getAddress()
            if fm.getFunctionContaining(a) is None:
                return {"ea": _addr_ea(a)}
        return {"ea": None}

    if kind in ("error", "suspicious"):
        bm = program.getBookmarkManager()
        btypes = ("Error",) if kind == "error" else ("Error", "Warning")
        eas = set()
        for bt in btypes:
            for bk in _iter(bm.getBookmarksIterator(bt)):
                a = bk.getAddress()
                if a is not None and a.getAddressSpace().isMemorySpace():
                    eas.add(_addr_ea(a))
        sorted_eas = sorted(eas)
        if not sorted_eas:
            return {"ea": None}
        if forward:
            idx = bisect.bisect_right(sorted_eas, start_ea)
            return {"ea": sorted_eas[idx] if idx < len(sorted_eas) else None}
        idx = bisect.bisect_left(sorted_eas, start_ea) - 1
        return {"ea": sorted_eas[idx] if idx >= 0 else None}

    raise ValueError(f"unsupported find_next kind: {kind}")


def _rpc_find_reg_access(params):
    program = _program()
    start_ea = resolve(params["ea"])
    reg_name = str(params["reg"]).strip()
    find_def = bool(params.get("find_def", False))
    backward = bool(params.get("backward", False))
    forward = not backward

    target_reg = (
        program.getRegister(reg_name)
        or program.getRegister(reg_name.upper())
        or program.getRegister(reg_name.lower())
    )
    if target_reg is None:
        raise LookupError(f"unknown register: {reg_name}")

    base_reg = target_reg.getBaseRegister()
    reg_low = reg_name.lower()

    def _reg_matches(obj):
        if isinstance(obj, Register):
            if obj == target_reg or obj.getBaseRegister() == base_reg:
                return True
            if str(obj.getName()).lower() == reg_low:
                return True
        return False

    def _ins_matches(ins):
        objs = ins.getResultObjects() if find_def else ins.getInputObjects()
        if objs is not None:
            for obj in objs:
                if _reg_matches(obj):
                    return True
        # Fallback to operand inspection when semantic result/input objects are sparse.
        if not find_def:
            for i in range(int(ins.getNumOperands())):
                for obj in ins.getOpObjects(i):
                    if _reg_matches(obj):
                        return True
        return False

    listing = program.getListing()
    start_addr = _address(start_ea)
    f = program.getFunctionManager().getFunctionContaining(start_addr)
    if f is not None:
        it = listing.getInstructions(f.getBody(), forward)
        for ins in _iter(it):
            iea = _addr_ea(ins.getAddress())
            if forward and iea <= start_ea:
                continue
            if backward and iea >= start_ea:
                continue
            if _ins_matches(ins):
                return {"ea": iea}
        return {"ea": None}

    # Outside a function: scan bounded window in the enclosing memory block.
    cu = listing.getCodeUnitContaining(start_addr)
    if forward:
        step_ea = (_addr_ea(cu.getMaxAddress()) + 1) if cu is not None else (start_ea + 1)
    else:
        base_min = _addr_ea(cu.getMinAddress()) if cu is not None else start_ea
        if base_min == 0:
            return {"ea": None}
        step_ea = base_min - 1

    scanned = 0
    for ins in _iter(listing.getInstructions(_address(step_ea), forward)):
        scanned += 1
        if scanned > 10000:
            break
        if _ins_matches(ins):
            return {"ea": _addr_ea(ins.getAddress())}
    return {"ea": None}


def _rpc_eval_expr(params):
    program = _program()
    expr = str(params.get("expr", "")).strip()
    ea_param = params.get("ea")
    here_ea = _parse_ea_loose(ea_param) if ea_param is not None else _addr_ea(program.getImageBase())
    base_ea = _addr_ea(program.getImageBase())

    def _fail(msg):
        return {
            "expr": expr,
            "ok": False,
            "value": None,
            "signed": None,
            "hex": "",
            "dec": "",
            "bin": "",
            "oct": "",
            "ascii": "",
            "symbol": None,
            "error": str(msg),
        }

    if not expr:
        return _fail("expression is empty")

    # Normalize `$` -> `here` and MASM hex suffix `1234h` -> `0x1234`.
    norm = re.sub(r"(?<![A-Za-z0-9_])\$(?![A-Za-z0-9_])", "here", expr)
    norm = re.sub(r"\b([0-9][0-9a-fA-F]*)[hH]\b", r"0x\1", norm)

    symtab = program.getSymbolTable()

    def _read_u(addr_val, width):
        raw = _read_bytes_safe(_address(addr_val), width)
        if len(raw) < width:
            raise ValueError(f"cannot read {width} byte(s) at {_hex(addr_val)}")
        order = "big" if program.getLanguage().isBigEndian() else "little"
        return int.from_bytes(bytes(raw), order, signed=False)

    def _sign_ext(v, bits):
        m = (1 << bits) - 1
        v &= m
        return v - (1 << bits) if v >= (1 << (bits - 1)) else v

    funcs = {
        "abs": abs,
        "min": min,
        "max": max,
        "u8": lambda x: int(x) & 0xFF,
        "u16": lambda x: int(x) & 0xFFFF,
        "u32": lambda x: int(x) & 0xFFFFFFFF,
        "u64": lambda x: int(x) & 0xFFFFFFFFFFFFFFFF,
        "s8": lambda x: _sign_ext(int(x), 8),
        "s16": lambda x: _sign_ext(int(x), 16),
        "s32": lambda x: _sign_ext(int(x), 32),
        "s64": lambda x: _sign_ext(int(x), 64),
        "byte": lambda a: _read_u(int(a), 1),
        "word": lambda a: _read_u(int(a), 2),
        "dword": lambda a: _read_u(int(a), 4),
        "qword": lambda a: _read_u(int(a), 8),
    }

    def _lookup_ident(ident):
        low = ident.lower()
        if low in ("here", "ea"):
            return here_ea
        if low in ("base", "imagebase", "image_base"):
            return base_ea
        for cand in (ident, "_" + ident):
            for sym in symtab.getGlobalSymbols(cand):
                a = sym.getAddress()
                if a is not None and a.getAddressSpace().isMemorySpace():
                    return _addr_ea(a)
        raise LookupError(f"unknown symbol: {ident}")

    def _eval_node(node):
        if isinstance(node, ast.Expression):
            return _eval_node(node.body)
        if isinstance(node, ast.Constant):
            if isinstance(node.value, bool):
                return int(node.value)
            if isinstance(node.value, int):
                return node.value
            if isinstance(node.value, float):
                return int(node.value)
            if isinstance(node.value, str) and node.value:
                return int.from_bytes(node.value.encode("latin1"), "big")
            if isinstance(node.value, bytes) and node.value:
                return int.from_bytes(node.value, "big")
            raise ValueError(f"unsupported literal: {node.value!r}")
        if isinstance(node, ast.Name):
            return _lookup_ident(node.id)
        if isinstance(node, ast.UnaryOp):
            val = _eval_node(node.operand)
            if isinstance(node.op, ast.UAdd):
                return +val
            if isinstance(node.op, ast.USub):
                return -val
            if isinstance(node.op, ast.Invert):
                return ~val
            raise ValueError(f"unsupported unary operator: {type(node.op).__name__}")
        if isinstance(node, ast.BinOp):
            left = _eval_node(node.left)
            right = _eval_node(node.right)
            if isinstance(node.op, ast.Add):
                return left + right
            if isinstance(node.op, ast.Sub):
                return left - right
            if isinstance(node.op, ast.Mult):
                return left * right
            if isinstance(node.op, (ast.Div, ast.FloorDiv)):
                if right == 0:
                    raise ZeroDivisionError("division by zero")
                return left // right
            if isinstance(node.op, ast.Mod):
                if right == 0:
                    raise ZeroDivisionError("modulo by zero")
                return left % right
            if isinstance(node.op, ast.LShift):
                if right < 0 or right > 256:
                    raise ValueError("shift count out of range")
                return left << right
            if isinstance(node.op, ast.RShift):
                if right < 0 or right > 256:
                    raise ValueError("shift count out of range")
                return left >> right
            if isinstance(node.op, ast.BitAnd):
                return left & right
            if isinstance(node.op, ast.BitOr):
                return left | right
            if isinstance(node.op, ast.BitXor):
                return left ^ right
            if isinstance(node.op, ast.Pow):
                if right < 0 or right > 64:
                    raise ValueError("exponent out of range")
                return left ** right
            raise ValueError(f"unsupported binary operator: {type(node.op).__name__}")
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Name):
            fn = funcs.get(node.func.id)
            if fn is None:
                raise ValueError(f"unknown function: {node.func.id}")
            args = [_eval_node(a) for a in node.args]
            return int(fn(*args))
        raise ValueError(f"unsupported expression syntax: {type(node).__name__}")

    try:
        tree = ast.parse(norm, "<expr>", "eval")
        raw_val = int(_eval_node(tree))
    except Exception as e:
        return _fail(e)

    u64 = raw_val & 0xFFFFFFFFFFFFFFFF
    s64 = u64 - (1 << 64) if u64 >= (1 << 63) else u64

    # Format printable ASCII bytes from little-endian representation.
    nbytes = max(1, (u64.bit_length() + 7) // 8)
    raw_b = u64.to_bytes(nbytes, "little")
    ascii_str = "".join(chr(b) if 32 <= b < 127 else "." for b in raw_b)

    sym_str = None
    try:
        cand_addr = _address(u64)
        if program.getMemory().contains(cand_addr):
            sym = symtab.getPrimarySymbol(cand_addr)
            if sym is not None:
                sym_str = str(sym.getName())
            else:
                f = program.getFunctionManager().getFunctionContaining(cand_addr)
                if f is not None:
                    delta = u64 - _addr_ea(f.getEntryPoint())
                    sym_str = f"{f.getName()}+0x{delta:x}" if delta else str(f.getName())
    except Exception:
        pass

    return {
        "expr": expr,
        "ok": True,
        "value": u64,
        "signed": s64,
        "hex": f"0x{u64:x}",
        "dec": str(u64),
        "bin": bin(u64),
        "oct": oct(u64),
        "ascii": ascii_str,
        "symbol": sym_str,
        "error": None,
    }


def _rpc_assemble(params):
    program = _program()
    ea = resolve(params["ea"])
    text = str(params.get("text", "")).strip()
    do_patch = bool(params.get("patch", False))

    if not text:
        return {"ok": False, "ea": ea, "bytes": [], "hex": "", "error": "assembly text must not be empty"}
    if Assemblers is None:
        return {"ok": False, "ea": ea, "bytes": [], "hex": "", "error": "Ghidra Assemblers API is unavailable"}

    addr = _address(ea)
    try:
        asm = Assemblers.getAssembler(program)
        lines = [ln.strip() for ln in re.split(r"[;\n]+", text) if ln.strip()]
        all_bytes = []
        cur_ea = ea
        if do_patch:
            with pyghidra.transaction(program, f"omp assemble {_hex(ea)}"):
                for ln in lines:
                    cur_addr = _address(cur_ea)
                    jbytes = asm.assembleLine(cur_addr, ln)
                    raw = [int(b) & 0xFF for b in jbytes]
                    orig = _read_bytes_safe(cur_addr, len(raw))
                    asm.patchProgram(jbytes, cur_addr)
                    for i, nb in enumerate(raw):
                        byte_ea = cur_ea + i
                        ob = _PATCHED_BYTES[byte_ea][0] if byte_ea in _PATCHED_BYTES else (
                            orig[i] if i < len(orig) else 0
                        )
                        if ob == nb:
                            _PATCHED_BYTES.pop(byte_ea, None)
                        else:
                            _PATCHED_BYTES[byte_ea] = (ob, nb)
                    all_bytes.extend(raw)
                    cur_ea += len(raw)
            _invalidate_caches()
        else:
            for ln in lines:
                jbytes = asm.assembleLine(_address(cur_ea), ln)
                raw = [int(b) & 0xFF for b in jbytes]
                all_bytes.extend(raw)
                cur_ea += len(raw)

        return {
            "ok": True,
            "ea": ea,
            "bytes": all_bytes,
            "hex": " ".join(f"{b:02x}" for b in all_bytes),
            "error": None,
        }
    except Exception as e:
        return {"ok": False, "ea": ea, "bytes": [], "hex": "", "error": str(e)}


def _rpc_revert_patch(params):
    program = _program()
    ea = resolve(params["ea"])
    size = max(1, int(params.get("size", 1)))
    addr = _address(ea)
    mem = program.getMemory()
    listing = program.getListing()

    current = _read_bytes_safe(addr, size)
    if not current:
        raise ValueError(f"cannot read memory at {_hex(ea)}")
    actual_size = len(current)

    orig_bytes = []
    for i in range(actual_size):
        byte_ea = ea + i
        byte_addr = _address(byte_ea)
        orig = None
        try:
            src_info = mem.getAddressSourceInfo(byte_addr)
            if src_info is not None:
                fb = src_info.getFileBytes() if hasattr(src_info, "getFileBytes") else None
                if fb is None:
                    # Locate matching MemoryBlockSourceInfo covering byte_addr.
                    blk = mem.getBlock(byte_addr)
                    if blk is not None:
                        for bsi in blk.getSourceInfos():
                            if bsi.contains(byte_addr) and bsi.getFileBytes() is not None:
                                fb = bsi.getFileBytes()
                                fb_off = int(bsi.getFileBytesOffset(byte_addr))
                                if fb_off >= 0:
                                    orig = int(fb.getOriginalByte(jpype.JLong(fb_off))) & 0xFF
                                break
                else:
                    fb_off = int(src_info.getFileOffset())
                    if fb_off >= 0:
                        orig = int(fb.getOriginalByte(jpype.JLong(fb_off))) & 0xFF
        except Exception:
            pass
        if orig is None and byte_ea in _PATCHED_BYTES:
            orig = _PATCHED_BYTES[byte_ea][0]
        if orig is None:
            orig = current[i]
        orig_bytes.append(orig)

    was_code = listing.getInstructionContaining(addr) is not None
    signed = jpype.JArray(jpype.JByte)([b - 256 if b >= 128 else b for b in orig_bytes])
    with pyghidra.transaction(program, f"omp revert_patch {_hex(ea)}"):
        end_addr = _address(ea + actual_size - 1)
        listing.clearCodeUnits(addr, end_addr, False)
        mem.setBytes(addr, signed)
        if was_code:
            DisassembleCommand(addr, None, True).applyTo(program)

    for i in range(actual_size):
        _PATCHED_BYTES.pop(ea + i, None)

    _invalidate_caches()
    return _mutation(ea, f"Reverted {actual_size} byte(s) at {_hex(ea)}", ["disasm", "cfg", "pseudo", "bytes"])


def _rpc_set_item_color(params):
    program = _program()
    ea = resolve(params["ea"])
    raw_color = params.get("color")
    rgb = None if (raw_color is None or int(raw_color) == 0xFFFFFFFF) else (int(raw_color) & 0xFFFFFF)
    addr = _address(ea)
    with pyghidra.transaction(program, f"omp set_item_color {_hex(ea)}"):
        _set_item_color_in_tx(program, addr, rgb)
    _invalidate_caches()
    msg = f"Cleared item color at {_hex(ea)}" if rgb is None else f"Set item color #{rgb:06x} at {_hex(ea)}"
    return _mutation(ea, msg, ["disasm", "cfg"])


def _rpc_edit_segment(params):
    program = _program()
    ea = _parse_ea_loose(params["ea"])
    addr = _address(ea)
    block = program.getMemory().getBlock(addr)
    if block is None:
        raise LookupError(f"no segment containing {_hex(ea)}")

    new_name = params.get("name")
    new_class = params.get("class")
    new_perms = params.get("perms")

    with pyghidra.transaction(program, f"omp edit_segment {block.getName()}"):
        if new_name is not None and str(new_name).strip():
            block.setName(str(new_name).strip())
        if new_perms is not None:
            p = str(new_perms).lower()
            block.setRead("r" in p)
            block.setWrite("w" in p)
            block.setExecute("x" in p)
        if new_class is not None and str(new_class).strip():
            cls = str(new_class).strip().upper()
            if new_perms is None:
                if cls == "CODE":
                    block.setExecute(True)
                elif cls == "CONST":
                    block.setWrite(False)
                    block.setExecute(False)
                elif cls == "DATA":
                    block.setExecute(False)
            try:
                cur_cmt = str(block.getComment() or "")
                if not cur_cmt:
                    block.setComment(f"class={cls}")
            except Exception:
                pass

    _invalidate_caches()
    return _mutation(ea, f"Updated segment {block.getName()}", ["disasm", "tables", "nav_band"])


def _rpc_rebase_program(params):
    program = _program()
    delta = int(params["delta"])
    cur_base = _addr_ea(program.getImageBase())
    new_base = cur_base + delta
    if new_base < 0:
        raise ValueError(f"rebase delta {delta:+#x} yields negative image base")
    with pyghidra.transaction(program, f"omp rebase_program {_hex(new_base)}"):
        program.setImageBase(_address(new_base), True)

    if delta != 0:
        shifted_patches = {k + delta: v for k, v in _PATCHED_BYTES.items() if k + delta >= 0}
        _PATCHED_BYTES.clear()
        _PATCHED_BYTES.update(shifted_patches)
        shifted_colors = {k + delta: v for k, v in _ITEM_COLORS.items() if k + delta >= 0}
        _ITEM_COLORS.clear()
        _ITEM_COLORS.update(shifted_colors)

    _invalidate_caches()
    return _mutation(new_base, f"Rebased program to {_hex(new_base)} (delta {delta:+#x})", ["all"])


def _rpc_reanalyze(params):
    program = _program()
    start_ea = params.get("start_ea")
    end_ea = params.get("end_ea")
    with pyghidra.transaction(program, "omp reanalyze"):
        mgr = AutoAnalysisManager.getAnalysisManager(program)
        if start_ea is not None and end_ea is not None:
            s = _parse_ea_loose(start_ea)
            e = _parse_ea_loose(end_ea)
            aset = AddressSet(_address(s), _address(max(s, e - 1)))
            mgr.reAnalyzeAll(aset)
            msg = f"Reanalyzed {_hex(s)}..{_hex(e)}"
        else:
            mgr.reAnalyzeAll(None)
            msg = "Reanalyzed entire program"
        mgr.startAnalysis(MONITOR, False)
        _clear_monitor()
    _invalidate_caches()
    return _mutation(_parse_ea_loose(start_ea) if start_ea is not None else None, msg, ["all"])


def _rpc_load_header(params):
    path = str(params["path"]).strip()
    if not path or not os.path.isfile(path):
        raise FileNotFoundError(f"C header file not found: {path}")
    if CParser is None:
        raise RuntimeError("Ghidra CParser is not available")
    with open(path, "r", encoding="utf-8", errors="replace") as f:
        source = f.read()

    program = _program()
    dtm = program.getDataTypeManager()
    added_count = 0
    with pyghidra.transaction(program, f"omp load_header {os.path.basename(path)}"):
        parser = CParser(dtm)
        res_dt = parser.parse(source)
        if res_dt is not None:
            dtm.addDataType(res_dt, DataTypeConflictHandler.REPLACE_HANDLER)
            added_count += 1
        for getter in ("getComposites", "getEnums", "getTypeDefs"):
            if hasattr(parser, getter):
                try:
                    mapping = getattr(parser, getter)()
                    if mapping is not None:
                        for dt in mapping.values():
                            if dt is not None:
                                dtm.addDataType(dt, DataTypeConflictHandler.REPLACE_HANDLER)
                                added_count += 1
                except Exception:
                    pass
    _invalidate_caches()
    return _mutation(None, f"Loaded C header {os.path.basename(path)} ({added_count} type(s))", ["types", "disasm", "pseudo"])


def _rpc_export_file(params):
    program = _program()
    kind = str(params.get("kind", "asm")).lower()
    out_path = os.path.abspath(str(params["path"]))
    func_ea = params.get("func_ea")

    try:
        os.makedirs(os.path.dirname(out_path) or ".", exist_ok=True)
        listing = program.getListing()
        symtab = program.getSymbolTable()

        if kind in ("asm", "lst"):
            is_lst = kind == "lst"
            lines = [f"; Exported by Tern (Ghidra {_GHIDRA_VERSION}) — {program.getName()}", ""]
            if func_ea is not None:
                f = func(func_ea)
                lines.append(f"; {f.getPrototypeString(False, False)}")
                lines.append(f"{f.getName()}:")
                for cu in _iter(listing.getCodeUnits(f.getBody(), True)):
                    a = cu.getAddress()
                    ea = _addr_ea(a)
                    eol = listing.getComment(CommentType.EOL, a)
                    cmt = f"  ; {eol}" if eol else ""
                    if is_lst:
                        bstr = _hex_bytes_str(a, int(cu.getLength()), max_len=8)
                        lines.append(f"{_seg_name(ea)}:0x{ea:016x}  {bstr:<23}  {cu}{cmt}")
                    else:
                        lines.append(f"    {cu}{cmt}")
            else:
                for block in _all_blocks(program):
                    bname = str(block.getName())
                    lines.append(f"; === Segment {bname} 0x{_addr_ea(block.getStart()):x}..0x{_addr_ea(block.getEnd()) + 1:x} ===")
                    aset = AddressSet(block.getStart(), block.getEnd())
                    for cu in _iter(listing.getCodeUnits(aset, True)):
                        if isinstance(cu, Data) and not cu.isDefined():
                            continue
                        a = cu.getAddress()
                        ea = _addr_ea(a)
                        sym = symtab.getPrimarySymbol(a)
                        if sym is not None:
                            lines.append(f"{sym.getName()}:")
                        eol = listing.getComment(CommentType.EOL, a)
                        cmt = f"  ; {eol}" if eol else ""
                        if is_lst:
                            bstr = _hex_bytes_str(a, int(cu.getLength()), max_len=8)
                            lines.append(f"{bname}:0x{ea:016x}  {bstr:<23}  {cu}{cmt}")
                        else:
                            lines.append(f"    {cu}{cmt}")
            with open(out_path, "w", encoding="utf-8") as fh:
                fh.write("\n".join(lines) + "\n")

        elif kind == "c":
            decomp, err = _ensure_decomp()
            if decomp is None:
                raise RuntimeError(f"decompiler unavailable: {err}")
            targets = [func(func_ea)] if func_ea is not None else list(_funcs())
            chunks = [f"/* Decompiled by Tern (Ghidra {_GHIDRA_VERSION}) — {program.getName()} */\n"]
            for fn in targets:
                if fn.isExternal():
                    continue
                res = decomp.decompileFunction(fn, 60, MONITOR)
                if res.decompileCompleted() and res.getDecompiledFunction() is not None:
                    chunks.append(f"// {fn.getName()} @ {_hex(_addr_ea(fn.getEntryPoint()))}\n")
                    chunks.append(str(res.getDecompiledFunction().getC()).rstrip() + "\n\n")
            with open(out_path, "w", encoding="utf-8") as fh:
                fh.write("".join(chunks))

        elif kind == "header":
            seen = _collect_local_types()
            order = {"typedef": 0, "enum": 1, "struct": 2, "union": 3}
            sorted_names = sorted(seen.keys(), key=lambda n: (order.get(seen[n][1], 9), n.lower()))
            chunks = [f"/* C Types exported by Tern (Ghidra {_GHIDRA_VERSION}) — {program.getName()} */\n#pragma once\n\n"]
            for tname in sorted_names:
                detail = _rpc_type_detail({"name": tname})
                if detail.get("c_decl"):
                    chunks.append(detail["c_decl"].rstrip() + "\n\n")
            with open(out_path, "w", encoding="utf-8") as fh:
                fh.write("".join(chunks))

        elif kind == "map":
            lines = [f" {program.getName()}", "", " Start              Length             Name                   Class"]
            for seg in _segments_list():
                length = max(0, seg["end_ea"] - seg["start_ea"])
                lines.append(f" 0x{seg['start_ea']:016x} 0x{length:016x} {seg['name']:<22} {seg['class']}")
            lines.append("")
            lines.append("  Address            Publics by Value")
            lines.append("")
            syms = []
            for sym in _iter(symtab.getAllSymbols(True)):
                a = sym.getAddress()
                if a is not None and a.getAddressSpace().isMemorySpace():
                    syms.append((_addr_ea(a), str(sym.getName())))
            syms.sort(key=lambda s: s[0])
            for sea, sname in syms:
                lines.append(f"  0x{sea:016x} {sname}")
            with open(out_path, "w", encoding="utf-8") as fh:
                fh.write("\n".join(lines) + "\n")

        elif kind == "patched_exe":
            exported = False
            if OriginalFileExporter is not None and JavaFile is not None:
                try:
                    exp = OriginalFileExporter()
                    exported = bool(exp.export(JavaFile(out_path), program, None, MONITOR))
                except Exception:
                    exported = False
            if not exported and BinaryExporter is not None and JavaFile is not None:
                exp = BinaryExporter()
                exported = bool(exp.export(JavaFile(out_path), program, None, MONITOR))
            if not exported:
                # Fallback: dump initialized memory blocks sequentially.
                with open(out_path, "wb") as fh:
                    for block in _all_blocks(program):
                        if block.isInitialized():
                            size = int(block.getSize())
                            fh.write(bytes(_read_bytes_safe(block.getStart(), size)))
        else:
            raise ValueError(f"unsupported export kind: {kind}")

        written = os.path.getsize(out_path) if os.path.exists(out_path) else 0
        return {
            "ok": True,
            "path": out_path,
            "bytes_written": int(written),
            "message": f"Exported {kind} to {out_path}",
        }
    except Exception as e:
        return {
            "ok": False,
            "path": out_path,
            "bytes_written": 0,
            "message": str(e),
        }


def _rpc_run_script_file(params):
    program = _program()
    path = str(params["path"]).strip()
    if not path or not os.path.isfile(path):
        return {
            "output": "",
            "value": None,
            "error": f"script file not found: {path}",
            "invalidated": [],
        }
    abs_path = os.path.abspath(path)
    with open(abs_path, "r", encoding="utf-8", errors="replace") as fh:
        code = fh.read()

    buf = io.StringIO()
    value = None
    error = None
    tid = None
    prev_file = NS.get("__file__")
    try:
        NS["__file__"] = abs_path
        tid = program.startTransaction(f"omp script {os.path.basename(abs_path)}")
        tree = ast.parse(code, abs_path, "exec")
        last = None
        if tree.body and isinstance(tree.body[-1], ast.Expr):
            last = ast.Expression(tree.body.pop().value)
        with redirect_stdout(buf), redirect_stderr(buf):
            if tree.body:
                exec(compile(tree, abs_path, "exec"), NS)
            if last is not None:
                result = eval(compile(last, abs_path, "eval"), NS)
                if result is not None:
                    value = repr(result)
    except KeyboardInterrupt:
        error = "KeyboardInterrupt: interrupted (timeout or cancel)"
    except BaseException:
        error = traceback.format_exc()
    finally:
        if prev_file is None:
            NS.pop("__file__", None)
        else:
            NS["__file__"] = prev_file
        if tid is not None:
            program.endTransaction(tid, error is None)
    if error is None:
        _invalidate_caches()
    return {
        "output": buf.getvalue(),
        "value": value,
        "error": error,
        "invalidated": ["all"] if error is None else [],
    }


def _rpc_patch_bytes(params):
    ea = resolve(params["ea"])
    raw = params.get("bytes")
    if not isinstance(raw, list) or not raw:
        raise ValueError("patch_bytes requires non-empty byte array")
    new_bytes = [int(b) & 0xFF for b in raw]
    program = _program()
    address = _address(ea)
    mem = program.getMemory()
    listing = program.getListing()

    orig_bytes = _read_bytes_safe(address, len(new_bytes))
    was_code = listing.getInstructionContaining(address) is not None
    signed = jpype.JArray(jpype.JByte)([b - 256 if b >= 128 else b for b in new_bytes])

    with pyghidra.transaction(program, "omp patch_bytes"):
        end_addr = _address(ea + len(new_bytes) - 1)
        listing.clearCodeUnits(address, end_addr, False)
        mem.setBytes(address, signed)
        if was_code:
            DisassembleCommand(address, None, True).applyTo(program)

    for i, nb in enumerate(new_bytes):
        byte_ea = ea + i
        orig = _PATCHED_BYTES[byte_ea][0] if byte_ea in _PATCHED_BYTES else (
            orig_bytes[i] if i < len(orig_bytes) else 0
        )
        if orig == nb:
            _PATCHED_BYTES.pop(byte_ea, None)
        else:
            _PATCHED_BYTES[byte_ea] = (orig, nb)

    _invalidate_caches()
    return _mutation(ea, f"Patched {len(new_bytes)} byte(s) at {_hex(ea)}", ["disasm", "cfg", "pseudo", "bytes"])


def _rpc_undo(params):
    program = _program()
    if not program.canUndo():
        raise RuntimeError("nothing to undo")
    name = str(program.getUndoName() or "last change")
    program.undo()
    _invalidate_caches()
    return _mutation(None, f"Undid: {name}", ["all"])


def _rpc_redo(params):
    program = _program()
    if not program.canRedo():
        raise RuntimeError("nothing to redo")
    name = str(program.getRedoName() or "last change")
    program.redo()
    _invalidate_caches()
    return _mutation(None, f"Redid: {name}", ["all"])


def _rpc_view(params):
    _program()
    kind = params.get("kind") or "overview"
    if kind in _PLAIN_VIEWS:
        return {"text": _PLAIN_VIEWS[kind]()}
    if kind in _TARGET_VIEWS:
        target = params.get("target")
        if target is None or (isinstance(target, str) and not target.strip()):
            raise ValueError(f"view {kind} needs a target")
        return {"text": _TARGET_VIEWS[kind](target)}
    raise ValueError(f"unknown view: {kind}")


def _rpc_exec(params):
    program = _program()
    code = params.get("code") or ""
    buf = io.StringIO()
    value = None
    error = None
    tid = None
    try:
        tid = program.startTransaction("omp exec")
        tree = ast.parse(code, _EXEC_FILE, "exec")
        last = None
        if tree.body and isinstance(tree.body[-1], ast.Expr):
            last = ast.Expression(tree.body.pop().value)
        with redirect_stdout(buf), redirect_stderr(buf):
            if tree.body:
                exec(compile(tree, _EXEC_FILE, "exec"), NS)
            if last is not None:
                result = eval(compile(last, _EXEC_FILE, "eval"), NS)
                if result is not None:
                    value = repr(result)
    except KeyboardInterrupt:
        error = "KeyboardInterrupt: interrupted (timeout or cancel)"
    except BaseException:
        error = traceback.format_exc()
    finally:
        if tid is not None:
            program.endTransaction(tid, error is None)
    if error is None:
        _invalidate_caches()
    return {
        "output": buf.getvalue(),
        "value": value,
        "error": error,
        "invalidated": ["all"] if error is None else [],
    }


def _rpc_save(params):
    _program().save("omp", MONITOR)
    return {"path": _DATABASE_PATH or "", "idb": _DATABASE_PATH}


_METHODS = {
    "open": _rpc_open,
    "status": _rpc_status,
    "nav_band": _rpc_nav_band,
    "linear_metrics": _rpc_linear_metrics,
    "linear_slice": _rpc_linear_slice,
    "linear_locate": _rpc_linear_locate,
    "cfg": _rpc_cfg,
    "call_graph": _rpc_call_graph,
    "decompile": _rpc_decompile,
    "decompile_ex": _rpc_decompile_ex,
    "list_functions": _rpc_list_functions,
    "list_strings": _rpc_list_strings,
    "list_imports": _rpc_list_imports,
    "list_exports": _rpc_list_exports,
    "list_segments": _rpc_list_segments,
    "list_types": _rpc_list_types,
    "type_detail": _rpc_type_detail,
    "xrefs": _rpc_xrefs,
    "read_bytes": _rpc_read_bytes,
    "ea_info": _rpc_ea_info,
    "search": _rpc_search,
    "patched_bytes": _rpc_patched_bytes,
    "rename": _rpc_rename,
    "rename_lvar": _rpc_rename_lvar,
    "comment": _rpc_comment,
    "set_type": _rpc_set_type,
    "upsert_type": _rpc_upsert_type,
    "delete_type": _rpc_delete_type,
    "make_code": _rpc_make_code,
    "make_data": _rpc_make_data,
    "make_string": _rpc_make_string,
    "make_array": _rpc_make_array,
    "undefine": _rpc_undefine,
    "make_function": _rpc_make_function,
    "set_operand_repr": _rpc_set_operand_repr,
    "patch_bytes": _rpc_patch_bytes,
    "undo": _rpc_undo,
    "redo": _rpc_redo,
    "view": _rpc_view,
    "exec": _rpc_exec,
    "save": _rpc_save,
    # v2 IDA-parity RPCs
    "make_string_ex": _rpc_make_string_ex,
    "make_data_ex": _rpc_make_data_ex,
    "set_operand_repr_ex": _rpc_set_operand_repr_ex,
    "delete_function": _rpc_delete_function,
    "edit_function": _rpc_edit_function,
    "set_func_end": _rpc_set_func_end,
    "get_stack_frame": _rpc_get_stack_frame,
    "rename_stack_var": _rpc_rename_stack_var,
    "set_stack_var_type": _rpc_set_stack_var_type,
    "set_sp_delta": _rpc_set_sp_delta,
    "rename_register": _rpc_rename_register,
    "set_lvar_type": _rpc_set_lvar_type,
    "set_lvar_comment": _rpc_set_lvar_comment,
    "map_lvar": _rpc_map_lvar,
    "unmap_lvar": _rpc_unmap_lvar,
    "force_call_type": _rpc_force_call_type,
    "reset_decompiler": _rpc_reset_decompiler,
    "copy_pseudo_comments": _rpc_copy_pseudo_comments,
    "list_names": _rpc_list_names,
    "list_problems": _rpc_list_problems,
    "list_type_libs": _rpc_list_type_libs,
    "load_type_lib": _rpc_load_type_lib,
    "list_signatures": _rpc_list_signatures,
    "apply_signature": _rpc_apply_signature,
    "xref_tree": _rpc_xref_tree,
    "find_next": _rpc_find_next,
    "find_reg_access": _rpc_find_reg_access,
    "eval_expr": _rpc_eval_expr,
    "assemble": _rpc_assemble,
    "revert_patch": _rpc_revert_patch,
    "set_item_color": _rpc_set_item_color,
    "edit_segment": _rpc_edit_segment,
    "rebase_program": _rpc_rebase_program,
    "reanalyze": _rpc_reanalyze,
    "load_header": _rpc_load_header,
    "export_file": _rpc_export_file,
    "run_script_file": _rpc_run_script_file,
}


# ---------------------------------------------------------------------------
# Protocol loop
# ---------------------------------------------------------------------------


def _error(e):
    message = "interrupted" if isinstance(e, KeyboardInterrupt) else str(e) or type(e).__name__
    return {"type": type(e).__name__, "message": message}


def _send(frame):
    data = (json.dumps(frame, ensure_ascii=False, default=str) + "\n").encode("utf-8")
    with _conn_lock:
        conn = _conn
        if conn is None:
            # The supervisor is gone; after it reconnects it asks `status` instead.
            return
        if _WINDOWS:
            _sendall(conn, data)
            return
        # Defer SIGINT while writing so a late interrupt cannot truncate a frame.
        signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT})
        try:
            _sendall(conn, data)
        finally:
            signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGINT})


def _sendall(conn, data):
    try:
        conn.sendall(data)
    except OSError:
        traceback.print_exc()


_WINDOWS = sys.platform == "win32"
_INTERRUPT_ABSORB_S = 0.5
# How long the worker keeps its program open with no client connected before it saves and exits.
_ORPHAN_S = 600.0
_requests = queue.Queue()
_running_lock = threading.Lock()
_running_id = None
_interrupt_pending = False
_conn_lock = threading.Lock()
_conn = None
_disconnected_at = time.monotonic()


def _accept_connections():
    """Serve one client connection at a time; a new connection replaces the previous one."""
    while True:
        try:
            conn, _ = _listener.accept()
        except OSError:
            traceback.print_exc()
            return
        threading.Thread(target=_read_requests, args=(conn,), name="omp-ghidra-conn", daemon=True).start()


def _read_requests(conn):
    global _interrupt_pending, _conn, _disconnected_at
    authenticated = False
    try:
        for line in conn.makefile("r", encoding="utf-8", newline="\n"):
            try:
                frame = json.loads(line)
            except ValueError:
                frame = None
            if not authenticated:
                if not isinstance(frame, dict) or frame.get("token") != _TOKEN:
                    break
                authenticated = True
                with _conn_lock:
                    previous, _conn = _conn, conn
                if previous is not None:
                    try:
                        previous.shutdown(socket.SHUT_RDWR)
                    except OSError:
                        pass
                continue
            if isinstance(frame, dict) and "interrupt" in frame:
                with _running_lock:
                    if not _interrupt_pending and _running_id is not None and _running_id == frame["interrupt"]:
                        _interrupt_pending = True
                        try:
                            if MONITOR is not None:
                                MONITOR.cancel()
                        except Exception:
                            traceback.print_exc()
                        finally:
                            _thread.interrupt_main()
                continue
            _requests.put(line)
    except OSError:
        pass
    with _conn_lock:
        if _conn is conn:
            _conn = None
            _disconnected_at = time.monotonic()
    conn.close()


def _run(req_id, handler, params):
    """Run a request and absorb any scheduled interrupt before writing its response."""
    global _running_id, _interrupt_pending
    ok, value, started, finished, delivered = False, None, False, False, False
    while True:
        try:
            if not started:
                started = True
                _clear_monitor()
                with _running_lock:
                    _running_id = req_id
            if not finished:
                finished = True
                try:
                    value, ok = handler(params), True
                except (KeyboardInterrupt, SystemExit):
                    raise
                except Exception as e:
                    value = e
            with _running_lock:
                _running_id = None
                pending = _interrupt_pending and not delivered
                _interrupt_pending = False
            deadline = time.monotonic() + _INTERRUPT_ABSORB_S if pending else 0
            while time.monotonic() < deadline:
                pass
            return ok, value
        except KeyboardInterrupt as e:
            delivered = True
            if not ok:
                value = e


def _close(save):
    global PROJECT, PROGRAM, CONSUMER, FLAT, DECOMP
    try:
        try:
            if PROGRAM is not None and save and PROGRAM.isChanged():
                PROGRAM.save("omp", MONITOR)
        finally:
            try:
                if PROGRAM is not None:
                    PROGRAM.release(CONSUMER)
            finally:
                try:
                    if DECOMP is not None:
                        DECOMP.dispose()
                finally:
                    if PROJECT is not None:
                        PROJECT.close()
    finally:
        PROJECT = PROGRAM = CONSUMER = FLAT = DECOMP = None
        NS.clear()
        _PATCHED_BYTES.clear()
        _ITEM_COLORS.clear()
        _LOADED_TYPE_LIBS.clear()
        _invalidate_caches()


def _close_and_exit(save):
    code = 0
    try:
        _clear_monitor()
        _close(save)
    except Exception:
        traceback.print_exc()
        code = 1
    sys.exit(code)


def _handle(line):
    req_id = None
    try:
        req = json.loads(line)
        if not isinstance(req, dict):
            raise ValueError("request must be a JSON object")
        req_id = req.get("id")
        method = req.get("method")
        params = req.get("params") or {}
        if method == "close":
            save = bool(params.get("save"))
            try:
                _clear_monitor()
                _close(save)
            except Exception as e:
                _send({"id": req_id, "ok": False, "error": _error(e)})
                traceback.print_exc()
                sys.exit(1)
            _send({"id": req_id, "ok": True, "result": {"closed": True, "saved": save}, "dirty": False})
            sys.exit(0)
        handler = _METHODS.get(method)
        if handler is None:
            raise ValueError(f"unknown method: {method}")
    except SystemExit:
        raise
    except BaseException as e:
        _send({"id": req_id, "ok": False, "error": _error(e)})
        return
    ok, result = _run(req_id, handler, params)
    if ok:
        _send({"id": req_id, "ok": True, "result": result,
               "dirty": bool(PROGRAM.isChanged()) if PROGRAM is not None else False})
    else:
        _send({"id": req_id, "ok": False, "error": _error(result)})


def main():
    # Ghidra uses monitor cancellation plus a frame-triggered Python interrupt on
    # every platform: POSIX signals alone cannot cancel JVM analysis/decompilation.
    threading.Thread(target=_accept_connections, name="omp-ghidra-accept", daemon=True).start()
    while not _terminate:
        try:
            try:
                line = _requests.get(timeout=1)
            except queue.Empty:
                with _conn_lock:
                    orphaned = _conn is None and time.monotonic() - _disconnected_at > _ORPHAN_S
                if orphaned:
                    break
                continue
            if line.strip():
                _handle(line)
        except KeyboardInterrupt:
            continue
    _close_and_exit(True)


if __name__ == "__main__":
    main()
