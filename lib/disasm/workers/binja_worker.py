"""Tern Binary Ninja worker: drives one headless BinaryView over NDJSON v2 socket protocol.

Launched as `binja_worker.py --socket PATH` (Unix socket) or `binja_worker.py --port-file PATH`
(loopback TCP; the bound port is written to PATH). The supervisor connects, sends
`{"token": $OMP_DISASM_WORKER_TOKEN}` as its first line, then speaks:

Request:   {"id": int, "method": str, "params": dict}
Response:  {"id", "ok": true, "result", "dirty"} | {"id", "ok": false, "error": {"type", "message"}}
Interrupt: SIGINT, or `{"interrupt": id}` where the supervisor cannot signal one process

A dropped connection does not close the database: the supervisor reconnects after a restart, and a
new authenticated connection replaces the previous one. With no connection for `ORPHAN_S`, or on
SIGTERM, the worker saves, closes and exits at the next request boundary.

The listener is bound and the signal handlers are installed before `binaryninja` is imported, so
the supervisor can connect while the import runs. Requests run one at a time on the main thread.
Native calls cannot be interrupted, so every analysis wait goes through `wait_analysis()` instead
of `update_analysis_and_wait()`, and `abort_analysis()` is never called.
"""

import _thread
import ast
import bisect
import collections
import hashlib
import io
import json
import os
import re
import signal
import socket
import struct
import sys
import threading
import time
import traceback


# ---------------------------------------------------------------------------
# Socket protocol
# ---------------------------------------------------------------------------


def _listen(args):
    """Bind the protocol listener named by the command line."""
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
    raise SystemExit("usage: binja_worker.py --socket PATH | --port-file PATH")


def _error(e):
    message = "interrupted" if isinstance(e, KeyboardInterrupt) else str(e) or type(e).__name__
    return {"type": type(e).__name__, "message": message}


def _encode(frame):
    # A lone surrogate (bytes decoded from a binary) cannot be UTF-8; as `\udcXX` it is still valid JSON.
    return (json.dumps(frame, ensure_ascii=False, default=str) + "\n").encode("utf-8", "backslashreplace")


class _Request:
    """One request frame as the reader thread received it."""

    __slots__ = ("id", "method", "params", "problem")

    def __init__(self, frame):
        self.id = None
        self.method = None
        self.params = {}
        self.problem = None
        if isinstance(frame, dict):
            self.id = frame.get("id")
            self.method = frame.get("method")
            params = frame.get("params")
            if isinstance(params, dict):
                self.params = params
        else:
            self.problem = frame if isinstance(frame, Exception) else ValueError("request must be a JSON object")


_IDLE = "idle"
_STARTING = "starting"
_RUNNING = "running"
_HELD = "held"
_INTERRUPTED = "interrupted"
_FINISHING = "finishing"

_ORPHAN_S = 600.0


class _Transport:
    ORPHAN_S = _ORPHAN_S

    def __init__(self, args):
        self._token = os.environ.pop("OMP_DISASM_WORKER_TOKEN", "")
        self._listener = _listen(args)
        self._terminate = False
        self._requests = collections.deque()
        self._arrived = threading.Event()
        self._stage = _IDLE
        self._early = False
        self._held = False
        self._running_lock = threading.Lock()
        self._running_id = None
        self._interrupt_scheduled = False
        self._cancelled_id = None
        self._conn_lock = threading.Lock()
        self._conn = None
        self._disconnected_at = time.monotonic()
        self._methods = {}
        self._close = None
        self._dirty = None
        signal.signal(signal.SIGINT, self._on_sigint)
        signal.signal(signal.SIGTERM, self._on_sigterm)

    def _on_sigterm(self, signum, frame):
        self._terminate = True

    def _on_sigint(self, signum, frame):
        stage = self._stage
        if stage == _RUNNING:
            self._stage = _INTERRUPTED
            raise KeyboardInterrupt
        if stage == _HELD:
            self._held = True
        elif stage == _STARTING or (stage == _IDLE and self._requests):
            self._early = True

    def hold(self):
        if self._stage == _RUNNING:
            self._held = False
            self._stage = _HELD

    def release(self):
        if self._stage != _HELD:
            return
        self._stage = _RUNNING
        if self._held:
            self._stage = _INTERRUPTED
            raise KeyboardInterrupt

    def finish(self):
        self._stage = _FINISHING

    def serve(self, methods, close, dirty):
        self._methods = methods
        self._close = close
        self._dirty = dirty
        threading.Thread(target=self._accept_connections, name="omp-disasm-accept", daemon=True).start()
        while not self._terminate:
            if self._requests:
                self._answer()
                continue
            self._arrived.clear()
            if self._requests or self._arrived.wait(1.0):
                continue
            with self._conn_lock:
                orphaned = self._conn is None and time.monotonic() - self._disconnected_at > self.ORPHAN_S
            if orphaned:
                break
        ok, _ = self._run_close(True)
        sys.exit(0 if ok else 1)

    def _accept_connections(self):
        while True:
            try:
                conn, _ = self._listener.accept()
            except OSError:
                traceback.print_exc()
                return
            threading.Thread(target=self._read_requests, args=(conn,), name="omp-disasm-conn", daemon=True).start()

    def _read_requests(self, conn):
        authenticated = False
        try:
            for line in conn.makefile("r", encoding="utf-8", newline="\n"):
                try:
                    frame = json.loads(line)
                except ValueError as e:
                    frame = e
                if not authenticated:
                    if not isinstance(frame, dict) or frame.get("token") != self._token:
                        break
                    authenticated = True
                    with self._conn_lock:
                        previous, self._conn = self._conn, conn
                    if previous is not None:
                        try:
                            previous.shutdown(socket.SHUT_RDWR)
                        except OSError:
                            pass
                    continue
                if isinstance(frame, dict) and "interrupt" in frame:
                    self._interrupt(frame["interrupt"])
                    continue
                if line.strip():
                    self._requests.append(_Request(frame))
                    self._arrived.set()
        except (OSError, ValueError):
            pass
        with self._conn_lock:
            if self._conn is conn:
                self._conn = None
                self._disconnected_at = time.monotonic()
        conn.close()

    def _interrupt(self, req_id):
        with self._running_lock:
            if self._running_id is None or self._running_id != req_id:
                self._cancelled_id = req_id
                return
            if self._interrupt_scheduled:
                return
            self._interrupt_scheduled = True
            _thread.interrupt_main()

    def _send(self, frame):
        data = _encode(frame)
        with self._conn_lock:
            conn = self._conn
        if conn is None:
            return
        try:
            conn.sendall(data)
        except OSError:
            traceback.print_exc()

    def _answer(self):
        self._stage = _STARTING
        request = self._requests.popleft()
        with self._running_lock:
            self._running_id = request.id
            self._interrupt_scheduled = False
            if request.id is not None and self._cancelled_id == request.id:
                self._early = True
        closing = request.problem is None and request.method == "close"
        if request.problem is not None:
            ok, value = False, request.problem
        elif closing:
            save = bool(request.params.get("save"))
            ok, value = self._run_close(save)
            if ok:
                value = {"closed": True, "saved": save}
        else:
            ok, value = self._run(request)
        self._stage = _FINISHING
        with self._running_lock:
            self._running_id = None
        if ok:
            frame = {"id": request.id, "ok": True, "result": value}
            try:
                frame["dirty"] = False if closing else bool(self._dirty())
                self._send(frame)
            except Exception as e:
                traceback.print_exc()
                ok, value = False, e
        if not ok:
            self._send({"id": request.id, "ok": False, "error": _error(value)})
        if closing:
            sys.exit(0 if ok else 1)
        self._early = False
        self._stage = _IDLE

    def _run(self, request):
        handler = self._methods.get(request.method)
        if handler is None:
            return False, ValueError(f"unknown method: {request.method}")
        try:
            self._stage = _RUNNING
            if self._early:
                self._stage = _INTERRUPTED
                raise KeyboardInterrupt
            try:
                outcome = True, handler(request.params)
            except Exception as e:
                outcome = False, e
            self._stage = _FINISHING
        except KeyboardInterrupt as e:
            outcome = False, e
        return outcome

    def _run_close(self, save):
        try:
            self._close(save)
        except Exception as e:
            traceback.print_exc()
            return False, e
        return True, None


transport = _Transport(sys.argv[1:])

# The listener is bound; the supervisor can connect while this import runs.
import binaryninja  # noqa: E402
from binaryninja import (  # noqa: E402
    BranchType,
    Endianness,
    IntegerDisplayType,
    SectionSemantics,
    StringType,
    StructureVariant,
    Symbol,
    SymbolBinding,
    SymbolType,
    Type,
    TypeClass,
    VariableSourceType,
)

BV = None
NS = {}

_EXEC_FILE = "<binja-exec>"
_DATABASE_PATH = None
_INPUT_PATH = None
_INPUT_DIGESTS = None
_EXEC_SINCE_SAVE = False
# Original byte values captured before in-session patches (ea -> orig_byte).
_SESSION_PATCHES = {}
# Cached original file contents from database root snapshot (bytes or False when unavailable).
_ROOT_SNAPSHOT_CACHE = None
# Cached head-indexed linear view table; cleared on open and after mutations.
_LINEAR_INDEX = None
# User item colors (ea -> 0xRRGGBB) fallback for non-function items and fast lookup.
_ITEM_COLORS = {}
# Local variable comments ((func_ea, var_name) -> text).
_LVAR_COMMENTS = {}
# Extra anterior/posterior comments ((ea, slot) -> text).
_EXTRA_COMMENTS = {}


def _load_tern_metadata(bv):
    """Restore persisted Tern annotations from Binary Ninja view metadata if present."""
    _ITEM_COLORS.clear()
    _LVAR_COMMENTS.clear()
    _EXTRA_COMMENTS.clear()
    if not hasattr(bv, "query_metadata"):
        return
    try:
        raw_colors = bv.query_metadata("tern.item_colors")
        if isinstance(raw_colors, dict):
            for k, v in raw_colors.items():
                try:
                    _ITEM_COLORS[int(k, 0)] = int(v) & 0xFFFFFF
                except (ValueError, TypeError):
                    pass
    except Exception:
        pass
    try:
        raw_lvars = bv.query_metadata("tern.lvar_comments")
        if isinstance(raw_lvars, dict):
            for k, v in raw_lvars.items():
                if isinstance(k, str) and ":" in k and isinstance(v, str) and v:
                    ea_s, vname = k.split(":", 1)
                    try:
                        _LVAR_COMMENTS[(int(ea_s, 0), vname)] = v
                    except ValueError:
                        pass
    except Exception:
        pass
    try:
        raw_extra = bv.query_metadata("tern.extra_comments")
        if isinstance(raw_extra, dict):
            for k, v in raw_extra.items():
                if isinstance(k, str) and ":" in k and isinstance(v, str) and v:
                    ea_s, slot = k.split(":", 1)
                    try:
                        _EXTRA_COMMENTS[(int(ea_s, 0), slot)] = v
                    except ValueError:
                        pass
    except Exception:
        pass


def _save_tern_metadata(bv, key, mapping):
    if not hasattr(bv, "store_metadata"):
        return
    try:
        bv.store_metadata(key, mapping)
    except Exception:
        pass


def _get_lvar_comment(bv, func_ea, var_name):
    return _LVAR_COMMENTS.get((int(func_ea), str(var_name))) or None


def _set_lvar_comment(bv, func_ea, var_name, text):
    key = (int(func_ea), str(var_name))
    if text:
        _LVAR_COMMENTS[key] = str(text)
    else:
        _LVAR_COMMENTS.pop(key, None)
    _save_tern_metadata(bv, "tern.lvar_comments", {f"0x{fea:x}:{vn}": txt for (fea, vn), txt in _LVAR_COMMENTS.items()})


def _get_extra_comment(bv, ea, slot):
    return _EXTRA_COMMENTS.get((int(ea), slot)) or None


def _set_extra_comment(bv, ea, slot, text):
    key = (int(ea), slot)
    if text:
        _EXTRA_COMMENTS[key] = str(text)
    else:
        _EXTRA_COMMENTS.pop(key, None)
    _save_tern_metadata(bv, "tern.extra_comments", {f"0x{a:x}:{s}": txt for (a, s), txt in _EXTRA_COMMENTS.items()})


_STANDARD_HIGHLIGHT_RGB = {
    "BlueHighlightColor": 0x5090E0,
    "GreenHighlightColor": 0x50B868,
    "CyanHighlightColor": 0x50C0C8,
    "RedHighlightColor": 0xE05858,
    "MagentaHighlightColor": 0xC860C8,
    "YellowHighlightColor": 0xD8C048,
    "OrangeHighlightColor": 0xE09040,
    "WhiteHighlightColor": 0xE8E8E8,
    "BlackHighlightColor": 0x202020,
}


def _bn_highlight_to_rgb(hl):
    if hl is None:
        return None
    style = getattr(hl, "style", None)
    style_name = getattr(style, "name", "")
    if style_name == "CustomHighlightColor":
        r = int(getattr(hl, "red", 0)) & 0xFF
        g = int(getattr(hl, "green", 0)) & 0xFF
        b = int(getattr(hl, "blue", 0)) & 0xFF
        return (r << 16) | (g << 8) | b
    color_obj = getattr(hl, "color", hl)
    cname = getattr(color_obj, "name", "")
    if cname in ("", "NoHighlightColor"):
        return None
    return _STANDARD_HIGHLIGHT_RGB.get(cname)


def _item_color_at(bv, ea, owner=None):
    if owner is None:
        owner = _function_containing(ea)
    if owner is not None and hasattr(owner, "get_instr_highlight"):
        try:
            rgb = _bn_highlight_to_rgb(owner.get_instr_highlight(ea))
            if rgb is not None:
                return rgb
        except Exception:
            pass
    return _ITEM_COLORS.get(int(ea))


def _set_bn_instr_highlight(owner, ea, rgb):
    if owner is None or not hasattr(owner, "set_user_instr_highlight"):
        return
    if rgb is None:
        std_enum = getattr(binaryninja, "HighlightStandardColor", None)
        if std_enum is not None:
            owner.set_user_instr_highlight(ea, std_enum.NoHighlightColor)
        return
    hl_cls = getattr(binaryninja, "HighlightColor", None)
    if hl_cls is not None:
        hl = hl_cls(red=(rgb >> 16) & 0xFF, green=(rgb >> 8) & 0xFF, blue=rgb & 0xFF)
        owner.set_user_instr_highlight(ea, hl)


def _set_func_color(f, rgb):
    """Apply or clear a highlight color across the function's entry/blocks."""
    if f is None:
        return
    _set_bn_instr_highlight(f, f.start, rgb)
    if rgb is None:
        _ITEM_COLORS.pop(int(f.start), None)
    else:
        _ITEM_COLORS[int(f.start)] = int(rgb) & 0xFFFFFF
    _save_tern_metadata(_bv(), "tern.item_colors", {f"0x{a:x}": c for a, c in _ITEM_COLORS.items()})


# ---------------------------------------------------------------------------
# Shared helpers (used by RPC handlers and preloaded into the exec namespace)
# ---------------------------------------------------------------------------


def _bv():
    if BV is None:
        raise RuntimeError("no Binary Ninja database open")
    return BV


def _invalidate_linear():
    global _LINEAR_INDEX
    _LINEAR_INDEX = None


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


def _wait_analysis(bv):
    done = threading.Event()
    binaryninja.AnalysisCompletionEvent(bv, done.set)
    bv.update_analysis()
    while not done.wait(0.05):
        pass


def wait_analysis():
    """Wait until analysis is complete (after bv.reanalyze() or edits); interruptible."""
    _wait_analysis(_bv())


def _symbol_address(bv, name):
    symbols = bv.get_symbols_by_name(name)
    owners = [(symbol, f) for symbol in symbols if (f := bv.get_function_at(symbol.address)) is not None]
    if owners:
        best = [f for symbol, f in owners if symbol.type == owners[0][0].type]
        return next((f for f in best if f.name == name), best[0]).start
    if symbols:
        return symbols[0].address
    for f in bv.get_functions_by_name(name):
        return f.start
    return None


def resolve(t):
    """Resolve a symbol name, '0x' address string or int address to an int address."""
    bv = _bv()
    if isinstance(t, bool):
        raise TypeError(f"invalid target: {t!r}")
    if isinstance(t, int):
        ea = t
    elif isinstance(t, str):
        s = t.strip()
        if s[:2].lower() == "0x":
            try:
                ea = int(s, 16)
            except ValueError:
                raise LookupError(f"unknown symbol or address: {s}") from None
        elif s.isdigit():
            ea = int(s, 10)
        else:
            for name in (s, "_" + s):
                ea = _symbol_address(bv, name)
                if ea is not None:
                    return ea
            raise LookupError(f"unknown symbol or address: {s}")
    else:
        raise TypeError(f"invalid target: {t!r}")
    if not bv.is_valid_offset(ea):
        raise LookupError(f"unknown symbol or address: {_hex(ea)}")
    return ea


def _function_containing(ea):
    bv = _bv()
    f = bv.get_function_at(ea)
    if f is not None:
        return f
    for f in bv.get_functions_containing(ea):
        return f
    return None


def func(t):
    """The binaryninja Function containing the target."""
    ea = resolve(t)
    f = _function_containing(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    return f


def _name_at(ea):
    bv = _bv()
    symbol = bv.get_symbol_at(ea)
    if symbol is not None:
        return symbol.name
    f = bv.get_function_at(ea)
    return f.name if f is not None else None


def _demangled_at(bv, ea, raw_name=None):
    symbol = bv.get_symbol_at(ea)
    if symbol is not None:
        full = getattr(symbol, "full_name", None)
        raw = getattr(symbol, "raw_name", None) or symbol.name
        if full and full != raw:
            return full
    name = raw_name or _name_at(ea)
    if not name or bv.arch is None:
        return None
    try:
        demangle_mod = getattr(binaryninja, "demangle", None)
        if demangle_mod is not None and hasattr(demangle_mod, "demangle_generic"):
            _, demangled = demangle_mod.demangle_generic(bv.arch, name, bv)
            if isinstance(demangled, list):
                text = "::".join(str(part) for part in demangled)
            elif demangled:
                text = str(demangled)
            else:
                text = ""
            if text and text != name:
                return text
    except Exception:
        pass
    return None


def name_of(ea):
    """Name at int address, or its hex address when unnamed."""
    return _name_at(ea) or _hex(ea)


def _func_name(ea):
    f = _function_containing(ea)
    return f.name if f is not None else None


def _func_end(f):
    return max((r.end for r in f.address_ranges), default=f.highest_address + 1)


def _blocks(f):
    return sorted(f.basic_blocks, key=lambda block: block.start)


def _asm_lines(f):
    return [
        f"0x{line.address:x}  {str(line).rstrip()}"
        for block in _blocks(f)
        for line in block.get_disassembly_text()
    ]


def asm(t):
    """Disassembly of the function containing the target."""
    return _text(_asm_lines(func(t)))


def _prototype(f):
    """The function's C prototype with its name, as pseudocode shows it."""
    return f"{f.type.get_string_before_name()} {f.name}{f.type.get_string_after_name()}"


def pseudocode(t):
    """Pseudo C of the function containing the target; falls back to disassembly."""
    f = func(t)
    header = f"// {f.name} @ 0x{f.start:x}-0x{_func_end(f):x}"
    try:
        hlil = f.hlil
        pseudo_c = f.pseudo_c
        if hlil is None or pseudo_c is None:
            why = f": Binary Ninja skipped analysis ({f.analysis_skip_reason.name})" if f.analysis_skipped else ""
            return _text([header, f"// decompilation unavailable{why}; showing disassembly", *_asm_lines(f)])
        prototype = _prototype(f)
        body = [str(line).rstrip() for line in pseudo_c.get_linear_lines(hlil.root)]
    except Exception as e:
        return _text([header, f"// decompilation failed: {e}; showing disassembly", *_asm_lines(f)])
    return _text([header, prototype, *body])


_JUMP_BRANCHES = (
    BranchType.UnconditionalBranch,
    BranchType.UnresolvedBranch,
    BranchType.IndirectBranch,
    BranchType.TrueBranch,
    BranchType.FalseBranch,
)


def _is_call(f, ea, arch=None):
    if f is None or not f.is_call_instruction(ea, arch):
        return False
    arch = arch or f.arch
    if arch is None:
        return True
    info = arch.get_instruction_info(_bv().read(ea, arch.max_instr_length), ea)
    return info is None or all(branch.type not in _JUMP_BRANCHES for branch in info.branches)


_EXPORTED = (SymbolBinding.GlobalBinding, SymbolBinding.WeakBinding)


def _plumbing(bv, f):
    entries, slots, inner = set(), set(), set()
    for own in bv.get_symbols(f.start, 1):
        if own.type == SymbolType.ImportedFunctionSymbol:
            if own.name != f.name:
                continue
            inner.add(f.start)
        elif own.type != SymbolType.FunctionSymbol or own.binding not in _EXPORTED:
            continue
        for other in bv.get_symbols_by_name(own.name, own.namespace):
            if other.type == SymbolType.ImportAddressSymbol:
                slots.add(other.address)
            elif other.type == SymbolType.ImportedFunctionSymbol and other.address != f.start:
                entry = bv.get_function_at(other.address)
                if entry is not None and entry.name == own.name:
                    entries.add(other.address)
    return entries, slots, inner | entries


def _code_refs(bv, ea):
    refs = list(bv.get_code_refs(ea))
    f = bv.get_function_at(ea)
    if f is not None:
        entries, slots, inner = _plumbing(bv, f)
        for entry in entries:
            refs += bv.get_code_refs(entry)
        for slot in slots:
            refs += (ref for ref in bv.get_code_refs(slot) if ref.function is None or ref.function.start not in inner)
    return sorted(refs, key=lambda ref: ref.address)


def _xref_count(bv, ea):
    return len(_code_refs(bv, ea)) + len(list(bv.get_data_refs(ea)))


def xrefs_to(t):
    """Cross-references to the target: [{'from', 'type', 'func'}], type CALL, CODE or DATA."""
    bv = _bv()
    ea = resolve(t)
    out = []
    for ref in _code_refs(bv, ea):
        f = ref.function
        call = f is not None and _is_call(f, ref.address, ref.arch)
        out.append({"from": ref.address, "type": "CALL" if call else "CODE", "func": f.name if f is not None else None})
    for source in bv.get_data_refs(ea):
        out.append({"from": source, "type": "DATA", "func": _func_name(source)})
    return sorted(out, key=lambda ref: ref["from"])


def _instructions(f):
    for block in _blocks(f):
        ea = block.start
        for _, length in block:
            yield ea, block.arch
            ea += length


def xrefs_from(t):
    """Cross-references from the target (whole body for a function start): [{'to', 'type', 'func'}]."""
    bv = _bv()
    ea = resolve(t)
    f = bv.get_function_at(ea)
    if f is not None:
        sources = [(source, f, arch) for source, arch in _instructions(f)]
    else:
        owner = _function_containing(ea)
        blocks = _blocks(owner) if owner is not None else ()
        sources = [(ea, owner, next((block.arch for block in blocks if block.start <= ea < block.end), None))]
    out = []
    for source, owner, arch in sources:
        if owner is not None:
            targets = bv.get_code_refs_from(source, owner, arch)
            kind = "CALL" if targets and _is_call(owner, source, arch) else "CODE"
            for target in targets:
                out.append({"to": target, "type": kind, "func": _func_name(target)})
        for target in bv.get_data_refs_from(source):
            out.append({"to": target, "type": "DATA", "func": _func_name(target)})
    return out


def _unique(names):
    return list(dict.fromkeys(name for name in names if name))


def callers(t):
    """Unique names of functions with code references to the target."""
    return _unique(ref.function.name for ref in _code_refs(_bv(), resolve(t)) if ref.function is not None)


def _callee_address(bv, ea):
    if ea & 1 and bv.get_function_at(ea) is None:
        target = bv.get_function_at(ea - 1)
        if target is not None and target.arch.name.startswith("thumb"):
            return ea - 1
    return ea


def callees(t):
    """Unique names of functions and imports called from the function body."""
    bv = _bv()
    return _unique(
        name_of(_callee_address(bv, ea)) for ea in func(t).callee_addresses if bv.is_valid_offset(ea)
    )


def _funcs():
    return sorted(_bv().functions, key=lambda f: f.start)


def functions(pattern=None):
    """[(ea, name)] of all functions, optionally filtered by case-insensitive regex."""
    rx = _regex(pattern)
    return [(f.start, f.name) for f in _funcs() if rx is None or rx.search(f.name)]


def _strings():
    bv = _bv()
    return [item for item in bv.strings if not bv.get_basic_blocks_at(item.start)]


def strings(pattern=None):
    """[(ea, text)] of all strings outside code, optionally filtered by case-insensitive regex."""
    rx = _regex(pattern)
    out = []
    for item in _strings():
        value = item.value
        if rx is None or rx.search(value):
            out.append((item.start, value))
    return out


_IMPORT_TYPES = (
    SymbolType.ImportAddressSymbol,
    SymbolType.ImportedFunctionSymbol,
    SymbolType.ImportedDataSymbol,
    SymbolType.ExternalSymbol,
)
_BUILTIN_NAMESPACES = ("BNINTERNALNAMESPACE", "BNEXTERNALNAMESPACE")


def imports(pattern=None):
    """[(ea, module, name)] of all imports, regex-filtered on 'module!name'."""
    bv = _bv()
    rx = _regex(pattern)
    versioned = bv.view_type == "ELF"

    def bare(name):
        return name.split("@", 1)[0] if versioned else name

    external = {bare(symbol.name) for symbol in bv.get_symbols_of_type(SymbolType.ExternalSymbol)}
    found = {}
    named = set()
    for kind in _IMPORT_TYPES:
        for symbol in bv.get_symbols_of_type(kind):
            name = bare(symbol.name)
            if name not in external:
                continue
            module = str(symbol.namespace or "")
            if module in _BUILTIN_NAMESPACES:
                module = ""
            if not module and kind == SymbolType.ExternalSymbol and name in named:
                continue
            found.setdefault((module, name), symbol.address)
        named.update(name for _, name in found)
    out = [(ea, module, name) for (module, name), ea in found.items() if rx is None or rx.search(f"{module}!{name}")]
    return sorted(out)


def _exports():
    bv = _bv()
    out = []
    for kind in (SymbolType.FunctionSymbol, SymbolType.DataSymbol):
        for symbol in bv.get_symbols_of_type(kind):
            if symbol.binding in _EXPORTED:
                out.append((symbol.address, symbol.name))
    entry = bv.entry_point
    if bv.get_function_at(entry) is not None and all(ea != entry for ea, _ in out):
        out.append((entry, name_of(entry)))
    return sorted(out)


def read_bytes(t, size):
    """Raw bytes at the target."""
    return _bv().read(resolve(t), int(size))


def hexdump(t, size=64):
    """Classic 16-bytes-per-line hex dump at the target."""
    ea = resolve(t)
    data = read_bytes(ea, size)
    lines = []
    for off in range(0, len(data), 16):
        chunk = data[off : off + 16]
        hexpart = " ".join(f"{b:02x}" for b in chunk)
        ascii_part = "".join(chr(b) if 32 <= b < 127 else "." for b in chunk)
        lines.append(f"0x{ea + off:x}  {hexpart:<47}  |{ascii_part}|")
    return _text(lines)


def rename(t, name):
    """Rename the target; returns {'ea', 'old', 'new'}."""
    bv = _bv()
    ea = resolve(t)
    old = _name_at(ea) or ""
    f = bv.get_function_at(ea)
    if f is not None:
        f.name = name
    elif name:
        bv.define_user_symbol(Symbol(SymbolType.DataSymbol, ea, name))
    else:
        sym = bv.get_symbol_at(ea)
        if sym is not None:
            bv.undefine_user_symbol(sym)
    _invalidate_linear()
    return {"ea": _hex(ea), "old": old, "new": name_of(ea)}


def comment(t, text, repeatable=False):
    """Set a comment at the target."""
    bv = _bv()
    ea = resolve(t)
    owner = _function_containing(ea)
    if owner is not None:
        owner.set_comment_at(ea, text)
        if owner.start == ea:
            owner.comment = text
    else:
        bv.set_comment_at(ea, text)
    return {"ea": _hex(ea)}


def set_type(t, decl):
    """Apply a C function prototype at a function start, or a data type elsewhere."""
    bv = _bv()
    ea = resolve(t)
    try:
        ty, _ = bv.parse_type_string(decl.strip().rstrip(";"))
    except SyntaxError as e:
        raise ValueError(f"cannot parse declaration: {decl}: {e}") from None
    f = bv.get_function_at(ea)
    if f is not None:
        if ty.type_class != TypeClass.FunctionTypeClass:
            raise ValueError(f"0x{ea:x} is a function start: expected a function prototype, got {ty}")
        f.type = ty
        _wait_analysis(bv)
        _invalidate_linear()
        return {"ea": _hex(ea), "type": _prototype(f)}
    if bv.define_user_data_var(ea, ty) is None:
        raise ValueError(f"cannot apply type at 0x{ea:x}")
    _wait_analysis(bv)
    _invalidate_linear()
    return {"ea": _hex(ea), "type": str(ty)}


def make_function(t):
    """Create a function at the target; returns {'ea', 'name'}."""
    bv = _bv()
    ea = resolve(t)
    if bv.create_user_function(ea) is None:
        raise ValueError(f"cannot create function at 0x{ea:x}")
    _wait_analysis(bv)
    _invalidate_linear()
    f = bv.get_function_at(ea)
    if f is None:
        raise ValueError(f"cannot create function at 0x{ea:x}")
    return {"ea": _hex(ea), "name": f.name}


def help_binja():
    """One line per preloaded helper."""
    return "\n".join(
        [
            "bv: binaryninja BinaryView of the open database; binaryninja: the API module",
            "a failing exec undoes its own undo-recorded edits; never call bv.abort_analysis()",
            *(f"{h.__name__}{_signature(h)}: {h.__doc__}" for h in _HELPERS),
        ]
    )


def _signature(fn):
    code = fn.__code__
    names = code.co_varnames[: code.co_argcount]
    defaults = fn.__defaults__ or ()
    first_default = len(names) - len(defaults)
    parts = [n if i < first_default else f"{n}={defaults[i - first_default]!r}" for i, n in enumerate(names)]
    return f"({', '.join(parts)})"


_HELPERS = (
    resolve,
    func,
    pseudocode,
    asm,
    xrefs_to,
    xrefs_from,
    callers,
    callees,
    functions,
    strings,
    imports,
    name_of,
    hexdump,
    read_bytes,
    rename,
    comment,
    set_type,
    make_function,
    wait_analysis,
    help_binja,
)


# ---------------------------------------------------------------------------
# Metadata, segments, digests, and token conversion
# ---------------------------------------------------------------------------


def _module():
    bv = _bv()
    return os.path.basename(bv.file.original_filename or bv.file.filename)


def _arch():
    arch = _bv().arch
    return arch.name if arch is not None else "unknown"


def _normalize_arch(name):
    low = (name or "").lower()
    if low in ("aarch64", "arm64"):
        return "arm64"
    if low == "arm64e":
        return "arm64e"
    if low in ("x86_64", "amd64"):
        return "x86_64"
    if low in ("x86", "i386", "i686"):
        return "x86"
    if low.startswith("armv7") or low.startswith("thumb"):
        return "arm"
    return name or "unknown"


def _digests(data_or_path):
    md5 = hashlib.md5()
    sha256 = hashlib.sha256()
    if isinstance(data_or_path, bytes):
        md5.update(data_or_path)
        sha256.update(data_or_path)
    else:
        with open(data_or_path, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                md5.update(chunk)
                sha256.update(chunk)
    return md5.hexdigest(), sha256.hexdigest()


def _original_contents(bv):
    global _ROOT_SNAPSHOT_CACHE
    if _ROOT_SNAPSHOT_CACHE is not None:
        return None if _ROOT_SNAPSHOT_CACHE is False else _ROOT_SNAPSHOT_CACHE
    database = bv.file.database
    snapshot = database.current_snapshot if database is not None else None
    while snapshot is not None and snapshot.first_parent is not None:
        snapshot = snapshot.first_parent
    if snapshot is None or not snapshot.has_contents:
        _ROOT_SNAPSHOT_CACHE = False
        return None
    data = bytes(snapshot.file_contents)
    _ROOT_SNAPSHOT_CACHE = data
    return data


def _sha256():
    global _INPUT_DIGESTS
    if _INPUT_DIGESTS is None:
        if _INPUT_PATH is not None and os.path.isfile(_INPUT_PATH):
            _INPUT_DIGESTS = _digests(_INPUT_PATH)
        else:
            original = _original_contents(_bv())
            if original is not None:
                _INPUT_DIGESTS = _digests(original)
    if _INPUT_DIGESTS is not None:
        return _INPUT_DIGESTS[1]
    bv = _bv()
    raw = bv.file.raw or bv
    _, sha256 = _digests(raw.read(0, raw.length))
    return sha256


_SECTION_CLASSES = {
    SectionSemantics.ReadOnlyCodeSectionSemantics: "CODE",
    SectionSemantics.ReadOnlyDataSectionSemantics: "CONST",
    SectionSemantics.ReadWriteDataSectionSemantics: "DATA",
    SectionSemantics.ExternalSectionSemantics: "EXTERN",
}


def _perm(segment):
    if segment is None:
        return "---"
    return "".join(
        c if enabled else "-"
        for c, enabled in (("r", segment.readable), ("w", segment.writable), ("x", segment.executable))
    )


def _file_offset_at(bv, ea):
    try:
        off = bv.get_data_offset_for_address(ea)
        if off is not None and off >= 0:
            return int(off)
    except Exception:
        pass
    seg = bv.get_segment_at(ea)
    if seg is not None and seg.data_length > 0:
        rel = ea - seg.start
        if rel < seg.data_length:
            return int(seg.data_offset + rel)
    return None


def _segments_list():
    """List of SegmentInfo dicts sorted by start_ea."""
    bv = _bv()
    bitness = bv.address_size * 8 if bv.address_size else 64
    sections = sorted(bv.sections.values(), key=lambda s: (s.start, s.name))
    out = []
    if sections:
        for s in sections:
            if s.end <= s.start:
                continue
            seg = bv.get_segment_at(s.start)
            sclass = _SECTION_CLASSES.get(s.semantics, "")
            if not sclass and seg is not None:
                if seg.data_length == 0 and seg.length > 0:
                    sclass = "BSS"
                else:
                    sclass = "CODE" if seg.executable else "DATA"
            out.append(
                {
                    "name": s.name,
                    "start_ea": int(s.start),
                    "end_ea": int(s.end),
                    "file_offset": _file_offset_at(bv, s.start),
                    "perm": _perm(seg),
                    "class": sclass,
                    "bitness": bitness,
                }
            )
    if not out:
        for i, s in enumerate(sorted(bv.segments, key=lambda seg: seg.start)):
            if s.end <= s.start:
                continue
            if s.data_length == 0 and s.length > 0:
                sclass = "BSS"
            else:
                sclass = "CODE" if s.executable else "DATA"
            out.append(
                {
                    "name": f"seg{i}",
                    "start_ea": int(s.start),
                    "end_ea": int(s.end),
                    "file_offset": int(s.data_offset) if s.data_length > 0 else None,
                    "perm": _perm(s),
                    "class": sclass,
                    "bitness": bitness,
                }
            )
    return out


def _seg_name_at(bv, ea):
    secs = bv.get_sections_at(ea)
    if secs:
        return secs[0].name
    seg = bv.get_segment_at(ea)
    if seg is not None:
        for i, s in enumerate(sorted(bv.segments, key=lambda item: item.start)):
            if s.start == seg.start and s.end == seg.end:
                return f"seg{i}"
    return ""


def _string_encoding(stype):
    name = getattr(stype, "name", "")
    if stype == StringType.AsciiString or name == "AsciiString":
        return "ascii"
    if stype == StringType.Utf8String or name == "Utf8String":
        return "utf8"
    if stype == StringType.Utf16String or name == "Utf16String":
        return "utf16be" if _bv().endianness == Endianness.BigEndian else "utf16le"
    if name == "Utf32String":
        return "utf32be" if _bv().endianness == Endianness.BigEndian else "utf32le"
    return "ascii"


_BRANCH_MNEMONICS = frozenset(
    {
        "jmp", "je", "jne", "jz", "jnz", "ja", "jae", "jb", "jbe", "jg", "jge", "jl", "jle",
        "jo", "jno", "js", "jns", "jp", "jnp", "jpe", "jpo", "jc", "jnc", "jcxz", "jecxz", "jrcxz",
        "call", "ret", "retn", "retf", "iret", "iretd", "iretq", "syscall", "sysret", "int", "ud2",
        "b", "bl", "blr", "br", "bx", "blx", "cbz", "cbnz", "tbz", "tbnz",
        "b.eq", "b.ne", "b.cs", "b.hs", "b.cc", "b.lo", "b.mi", "b.pl", "b.vs", "b.vc",
        "b.hi", "b.ls", "b.ge", "b.lt", "b.gt", "b.le", "b.al",
        "beq", "bne", "blt", "bge", "bltu", "bgeu", "jal", "jalr", "jr", "j", "ecall", "ebreak",
    }
)


_C_KEYWORDS = frozenset(
    {
        "auto", "break", "case", "const", "continue", "default", "do", "else", "enum", "extern",
        "for", "goto", "if", "inline", "register", "restrict", "return", "sizeof", "static",
        "struct", "switch", "typedef", "union", "volatile", "while", "true", "false", "NULL", "nullptr",
    }
)
_C_TYPE_WORDS = frozenset(
    {
        "void", "bool", "_Bool", "char", "short", "int", "long", "signed", "unsigned", "float", "double",
        "int8_t", "uint8_t", "int16_t", "uint16_t", "int32_t", "uint32_t", "int64_t", "uint64_t",
        "size_t", "ssize_t", "ptrdiff_t", "intptr_t", "uintptr_t", "__int8", "__int16", "__int32", "__int64",
        "BYTE", "WORD", "DWORD", "QWORD", "BOOL", "HANDLE", "PVOID", "LPVOID",
    }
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


def _tokenize_c_text(text, default_ident_kind="plain"):
    """Tokenize a C signature/fragment into semantic tokens."""
    out = []
    after_member = False
    for m in _C_CHUNK_RE.finditer(_strip_ctrl(text)):
        part = m.group(0)
        if not part:
            continue
        if part.isspace():
            out.append({"text": part, "kind": "plain"})
            continue
        if part in (".", "->"):
            out.append({"text": part, "kind": "punctuation"})
            after_member = True
            continue
        if part[0] in ('"', "'"):
            out.append({"text": part, "kind": "string_lit"})
            after_member = False
            continue
        if part[0].isdigit():
            out.append({"text": part, "kind": "immediate"})
            after_member = False
            continue
        if part[0].isalpha() or part[0] == "_":
            if after_member:
                out.append({"text": part, "kind": "field", "ident": f"field:{part}"})
            elif part in _C_KEYWORDS:
                out.append({"text": part, "kind": "keyword"})
            elif part in _C_TYPE_WORDS:
                out.append({"text": part, "kind": "type_name"})
            elif default_ident_kind == "variable":
                out.append({"text": part, "kind": "variable", "ident": f"lvar:{part}"})
            else:
                out.append({"text": part, "kind": default_ident_kind})
            after_member = False
            continue
        out.append({"text": part, "kind": "punctuation"})
        after_member = False
    return out


def _convert_bn_token(bv, tok, is_branch_instr=False):
    """Map one Binary Ninja InstructionTextToken to our Token dict."""
    text = _strip_ctrl(tok.text)
    tname = getattr(tok.type, "name", "")
    val = getattr(tok, "value", None)
    kind = "plain"
    target = None
    ident = None

    if tname in ("InstructionToken", "OpcodeToken"):
        low = text.strip().lower()
        if is_branch_instr or low in _BRANCH_MNEMONICS or low.startswith("b."):
            kind = "branch_mnemonic"
        else:
            kind = "mnemonic"
    elif tname in ("RegisterToken", "FlagToken", "FlagConditionToken", "FlagGroupToken"):
        kind = "register"
        reg = text.strip().lower()
        if reg:
            ident = f"reg:{reg}"
    elif tname in ("IntegerToken", "FloatingPointToken", "EnumerationMemberToken"):
        kind = "immediate"
    elif tname == "GotoLabelToken":
        kind = "label"
        if isinstance(val, int) and val >= 0 and bv.is_valid_offset(val):
            target = int(val)
        lbl = text.strip()
        if lbl:
            ident = f"sym:{lbl}"
    elif tname in ("PossibleAddressToken", "CodeRelativeAddressToken", "AddressDisplayToken"):
        kind = "address"
        if isinstance(val, int) and val >= 0 and bv.is_valid_offset(val):
            target = int(val)
    elif tname in ("ImportToken", "ExternalSymbolToken", "IndirectImportToken"):
        kind = "import"
        if isinstance(val, int) and val >= 0 and bv.is_valid_offset(val):
            target = int(val)
        sym = text.strip()
        if sym:
            ident = f"sym:{sym}"
    elif tname in ("CodeSymbolToken", "DataSymbolToken", "IndirectCallToken"):
        kind = "symbol"
        if isinstance(val, int) and val >= 0 and bv.is_valid_offset(val):
            target = int(val)
            sym_obj = bv.get_symbol_at(val)
            if sym_obj is not None and sym_obj.type in _IMPORT_TYPES:
                kind = "import"
        sym = text.strip()
        if sym:
            ident = f"sym:{sym}"
    elif tname in ("StringToken", "CharacterConstantToken", "StringReferenceToken"):
        kind = "string_lit"
    elif tname in ("CommentToken", "AnnotationToken"):
        kind = "comment"
    elif tname in ("LocalVariableToken", "ArgumentNameToken", "StackVariableToken"):
        kind = "variable"
        vname = text.strip()
        if vname:
            ident = f"lvar:{vname}"
    elif tname in ("FieldNameToken", "StructOffsetToken"):
        kind = "field"
        fname = text.strip()
        if fname:
            ident = f"field:{fname}"
    elif tname == "KeywordToken":
        kind = "keyword"
    elif tname in ("TypeNameToken", "NameSpaceToken"):
        kind = "type_name"
    elif tname == "DirectiveToken":
        kind = "directive"
    elif tname in (
        "OperationToken",
        "BeginMemoryOperandToken",
        "EndMemoryOperandToken",
        "OperandSeparatorToken",
        "BraceToken",
        "AddressSeparatorToken",
        "NameSpaceSeparatorToken",
    ):
        kind = "punctuation"
    else:
        stripped = text.strip()
        if not stripped:
            kind = "plain"
        elif stripped in _C_KEYWORDS:
            kind = "keyword"
        elif stripped in _C_TYPE_WORDS:
            kind = "type_name"
        elif all(ch in "[](){};,+-*/%&|^!~=<>?:." for ch in stripped):
            kind = "punctuation"
        else:
            kind = "plain"

    out = {"text": text, "kind": kind}
    if target is not None:
        out["target"] = target
    if ident is not None:
        out["ident"] = ident
    if kind == "variable":
        vname = text.strip()
        if vname:
            out["lvar_name"] = vname
    return out


def _convert_tokens(bv, bn_tokens, is_branch_instr=False, track_operands=False):
    if not track_operands:
        return [_convert_bn_token(bv, tok, is_branch_instr=is_branch_instr) for tok in bn_tokens]

    out = []
    seen_mnemonic = False
    cur_op = 0
    bracket_depth = 0
    for tok in bn_tokens:
        tname = getattr(tok.type, "name", "")
        text = _strip_ctrl(tok.text)
        converted = _convert_bn_token(bv, tok, is_branch_instr=is_branch_instr)

        if tname in ("InstructionToken", "OpcodeToken"):
            seen_mnemonic = True
            cur_op = 0
            out.append(converted)
            continue

        if not seen_mnemonic:
            out.append(converted)
            continue

        if tname in ("CommentToken", "AnnotationToken"):
            out.append(converted)
            continue

        stripped = text.strip()
        if tname == "OperandSeparatorToken" or (
            bracket_depth == 0 and stripped == "," and tname in ("TextToken", "OperationToken")
        ):
            if bracket_depth == 0:
                cur_op += 1
            out.append(converted)
            continue

        if tname == "BeginMemoryOperandToken":
            bracket_depth += 1
        elif tname == "EndMemoryOperandToken":
            bracket_depth = max(0, bracket_depth - 1)
        else:
            for ch in text:
                if ch in "[({":
                    bracket_depth += 1
                elif ch in "])}":
                    bracket_depth = max(0, bracket_depth - 1)

        if stripped:
            converted["op_index"] = min(255, cur_op)
        out.append(converted)
    return out


def _tokenize_prototype(f):
    """Build semantic tokens for a function prototype header."""
    before = f.type.get_string_before_name()
    after = f.type.get_string_after_name()
    tokens = []
    if before:
        tokens.extend(_tokenize_c_text(before + " ", default_ident_kind="type_name"))
    tokens.append({"text": f.name, "kind": "symbol", "target": int(f.start), "ident": f"sym:{f.name}"})
    if after:
        # Parameters in `after` alternate type names and parameter names; classify trailing idents before `,` or `)` as variables.
        raw_toks = _tokenize_c_text(after, default_ident_kind="type_name")
        for i, tok in enumerate(raw_toks):
            if tok["kind"] == "type_name" and tok["text"] not in _C_TYPE_WORDS:
                # Look ahead to next non-space token: if `,` or `)` or `[`, this ident is a parameter name.
                nxt = None
                for j in range(i + 1, len(raw_toks)):
                    if raw_toks[j]["kind"] != "plain" or not raw_toks[j]["text"].isspace():
                        nxt = raw_toks[j]["text"]
                        break
                if nxt in (",", ")", "["):
                    tok["kind"] = "variable"
                    tok["ident"] = f"lvar:{tok['text']}"
                    tok["lvar_name"] = tok["text"]
        tokens.extend(raw_toks)
    return tokens


def _patched_ea_set(bv):
    """Set of virtual addresses whose current byte differs from the original binary."""
    patched = set(_SESSION_PATCHES.keys())
    orig = _original_contents(bv)
    raw = bv.file.raw
    if orig is not None and raw is not None:
        cur = raw.read(0, raw.length)
        n = min(len(orig), len(cur))
        if cur[:n] != orig[:n]:
            for seg in bv.segments:
                if seg.data_length <= 0:
                    continue
                fo = seg.data_offset
                fl = min(seg.data_length, max(0, n - fo))
                if fl <= 0:
                    continue
                if cur[fo : fo + fl] != orig[fo : fo + fl]:
                    for i in range(fl):
                        if cur[fo + i] != orig[fo + i]:
                            patched.add(seg.start + i)
    return patched


def _instr_flow_info(bv, f, arch, ea, raw_bytes):
    """Return (branch_to, is_cond, is_call) for an instruction."""
    is_call = _is_call(f, ea, arch)
    branch_to = None
    is_cond = False
    if arch is not None and raw_bytes:
        info = arch.get_instruction_info(raw_bytes, ea)
        if info is not None:
            for br in info.branches:
                if br.type == BranchType.TrueBranch:
                    if isinstance(br.target, int) and bv.is_valid_offset(br.target):
                        branch_to = int(br.target)
                        is_cond = True
                    break
                if br.type == BranchType.UnconditionalBranch:
                    if isinstance(br.target, int) and bv.is_valid_offset(br.target):
                        branch_to = int(br.target)
                        is_cond = False
                    break
    return branch_to, is_cond, is_call


def _block_disasm_lines(bv, f, block, seg_name, base_row=0, patched_set=None):
    """Build DisasmLine dicts for every instruction in a BasicBlock."""
    arch = block.arch or f.arch or bv.arch
    text_by_ea = {}
    try:
        for dline in block.get_disassembly_text():
            addr = dline.address
            # Prefer the first instruction line at this address (skip pure label/comment-only lines).
            if addr not in text_by_ea:
                text_by_ea[addr] = dline
            else:
                prev_has_instr = any(getattr(t.type, "name", "") == "InstructionToken" for t in text_by_ea[addr].tokens)
                cur_has_instr = any(getattr(t.type, "name", "") == "InstructionToken" for t in dline.tokens)
                if cur_has_instr and not prev_has_instr:
                    text_by_ea[addr] = dline
    except Exception:
        pass

    lines = []
    ea = block.start
    row_idx = base_row
    for raw_tokens, length in block:
        raw_bytes = bv.read(ea, length) if length > 0 else b""
        branch_to, is_cond, is_call = _instr_flow_info(bv, f, arch, ea, raw_bytes)
        is_branch = is_call or branch_to is not None
        dline = text_by_ea.get(ea)
        bn_tokens = dline.tokens if dline is not None else raw_tokens
        tokens = _convert_tokens(bv, bn_tokens, is_branch_instr=is_branch, track_operands=True)

        cmt = f.get_comment_at(ea) or bv.get_comment_at(ea) or None
        lbl = None
        if ea == block.start:
            sym = bv.get_symbol_at(ea)
            if sym is not None:
                lbl = sym.name

        is_patched = False
        if patched_set:
            for off in range(length):
                if (ea + off) in patched_set:
                    is_patched = True
                    break

        line_color = _item_color_at(bv, ea, owner=f)

        line_obj = {
            "row_idx": int(row_idx),
            "ea": int(ea),
            "seg": seg_name,
            "kind": "instruction",
            "bytes": " ".join(f"{b:02x}" for b in raw_bytes),
            "size": int(length),
            "tokens": tokens,
            "xref_count": _xref_count(bv, ea),
            "is_cond": is_cond,
            "is_call": is_call,
            "patched": is_patched,
        }
        if lbl:
            line_obj["label"] = lbl
        if cmt:
            line_obj["comment"] = cmt
        if branch_to is not None:
            line_obj["branch_to"] = branch_to
        if line_color is not None:
            line_obj["color"] = int(line_color)
        lines.append(line_obj)
        ea += length
        row_idx += 1
    return lines


def _single_ea_preview(bv, ea):
    """One-line disassembly or symbol/string preview at ea for xrefs and search."""
    owner = _function_containing(ea)
    if owner is not None:
        arch = owner.arch or bv.arch
        if arch is not None:
            raw = bv.read(ea, arch.max_instr_length)
            if raw:
                res = arch.get_instruction_text(raw, ea)
                if res is not None and res[0]:
                    return "".join(str(t.text) for t in res[0]).strip()
    s = bv.get_string_at(ea)
    if s is not None:
        return json.dumps(s.value[:80], ensure_ascii=False)
    sym = bv.get_symbol_at(ea)
    if sym is not None:
        return sym.name
    raw = bv.read(ea, 8)
    if raw:
        return " ".join(f"{b:02x}" for b in raw)
    return _hex(ea)


# ---------------------------------------------------------------------------
# Cached head-indexed linear virtual row model
# ---------------------------------------------------------------------------


class _LinearIndex:
    """Lazy head-indexed virtual row layout over segments, functions, data, and folded runs."""

    def __init__(self, bv):
        self.bv = bv
        self.entries = []
        self.row_starts = []
        self.ea_starts = []
        self.segments = []
        self.total_rows = 0
        self._build(bv)

    def _add(self, kind, start_ea, end_ea, row_count, seg_name, payload=None):
        start_row = self.total_rows
        self.entries.append((start_row, row_count, kind, start_ea, end_ea, seg_name, payload))
        self.row_starts.append(start_row)
        self.ea_starts.append(start_ea)
        self.total_rows += row_count

    def _build(self, bv):
        raw_segs = _segments_list()
        # Normalize non-overlapping address regions in ascending order.
        regions = []
        cursor_hi = 0
        for seg in raw_segs:
            s = max(seg["start_ea"], cursor_hi)
            e = seg["end_ea"]
            if e <= s:
                continue
            regions.append((seg["name"], s, e, seg))
            cursor_hi = e

        # Collect all basic blocks across functions (deduplicated by block.start).
        block_by_start = {}
        func_starts = set()
        for f in _funcs():
            func_starts.add(f.start)
            for block in _blocks(f):
                if block.end <= block.start:
                    continue
                if block.start not in block_by_start:
                    icount = getattr(block, "instruction_count", None)
                    if icount is None or icount <= 0:
                        icount = sum(1 for _ in block)
                    block_by_start[block.start] = (block.start, block.end, f.start, block, max(1, int(icount)))

        sorted_blocks = sorted(block_by_start.values(), key=lambda x: x[0])
        block_starts = [b[0] for b in sorted_blocks]

        # Collect strings outside code.
        string_by_start = {}
        for s in _strings():
            if s.length > 0 and s.start not in block_by_start:
                string_by_start[s.start] = (s.start, s.start + s.length, s)

        # Collect data variables not shadowed by code/strings.
        data_by_start = {}
        for ea, dv in bv.data_vars.items():
            if ea in block_by_start or ea in string_by_start:
                continue
            width = int(dv.type.width) if dv.type is not None and dv.type.width > 0 else 1
            data_by_start[ea] = (ea, ea + width, dv)

        # Merge non-code defined items sorted by address.
        items = []
        for s_ea, e_ea, s_obj in string_by_start.values():
            items.append((s_ea, e_ea, "string", s_obj))
        for s_ea, e_ea, dv in data_by_start.values():
            items.append((s_ea, e_ea, "data", dv))
        items.sort(key=lambda x: x[0])
        item_starts = [x[0] for x in items]

        for seg_name, seg_start, seg_end, seg_info in regions:
            seg_start_row = self.total_rows
            self._add("segment_header", seg_start, seg_start, 1, seg_name, seg_info)

            bi = bisect.bisect_left(block_starts, seg_start)
            ii = bisect.bisect_left(item_starts, seg_start)
            ea = seg_start
            seen_func_hdr = set()

            while ea < seg_end:
                while bi < len(sorted_blocks) and sorted_blocks[bi][1] <= ea:
                    bi += 1
                while ii < len(items) and items[ii][1] <= ea:
                    ii += 1

                next_b_ea = sorted_blocks[bi][0] if bi < len(sorted_blocks) and sorted_blocks[bi][0] < seg_end else seg_end
                next_i_ea = items[ii][0] if ii < len(items) and items[ii][0] < seg_end else seg_end
                next_ea = min(next_b_ea, next_i_ea)

                if next_ea > ea:
                    # Emit folded unexplored run(s), splitting very large gaps into 4KB chunks for smooth scrolling.
                    gap_ea = ea
                    while gap_ea < next_ea:
                        chunk_end = min(next_ea, gap_ea + 4096)
                        self._add("folded", gap_ea, chunk_end, 1, seg_name, None)
                        gap_ea = chunk_end
                    ea = next_ea
                    continue

                if next_b_ea <= next_i_ea and bi < len(sorted_blocks) and sorted_blocks[bi][0] < seg_end:
                    b_start, b_end, f_start, block, icount = sorted_blocks[bi]
                    if b_start < ea:
                        bi += 1
                        continue
                    if f_start == b_start and f_start not in seen_func_hdr:
                        seen_func_hdr.add(f_start)
                        self._add("function_header", f_start, f_start, 1, seg_name, f_start)
                    elif b_start != f_start and (bv.get_symbol_at(b_start) is not None or len(block.incoming_edges) > 1):
                        self._add("label", b_start, b_start, 1, seg_name, b_start)
                    self._add("block", b_start, min(b_end, seg_end), icount, seg_name, (f_start, block))
                    ea = min(b_end, seg_end)
                    bi += 1
                elif ii < len(items) and items[ii][0] < seg_end:
                    i_start, i_end, i_kind, i_obj = items[ii]
                    if i_start < ea:
                        ii += 1
                        continue
                    clamped_end = min(i_end, seg_end)
                    self._add(i_kind, i_start, clamped_end, 1, seg_name, i_obj)
                    ea = clamped_end
                    ii += 1
                else:
                    break

            self.segments.append(
                {
                    "name": seg_name,
                    "start_ea": int(seg_start),
                    "end_ea": int(seg_end),
                    "start_row": int(seg_start_row),
                    "row_count": int(self.total_rows - seg_start_row),
                }
            )

    def metrics(self):
        return {
            "total_rows": int(self.total_rows),
            "segments": self.segments,
        }

    def locate(self, ea):
        if not self.entries:
            return None
        idx = bisect.bisect_right(self.ea_starts, ea) - 1
        if idx < 0:
            return 0
        # Walk backwards across zero-width headers at the exact same EA to land on the first real item/block,
        # or prefer the block/item containing ea.
        best_row = None
        for probe in range(max(0, idx - 3), min(len(self.entries), idx + 2)):
            start_row, row_count, kind, s_ea, e_ea, _, payload = self.entries[probe]
            if kind == "block" and s_ea <= ea < e_ea:
                _, block = payload
                cur = block.start
                offset = 0
                for _, length in block:
                    if cur <= ea < cur + length:
                        return int(start_row + offset)
                    cur += length
                    offset += 1
                return int(start_row)
            if s_ea <= ea < e_ea:
                best_row = start_row
            elif s_ea == ea and best_row is None:
                best_row = start_row
        if best_row is not None:
            return int(best_row)
        start_row, _, _, s_ea, e_ea, _, _ = self.entries[idx]
        if ea >= e_ea and idx + 1 < len(self.entries):
            return int(self.entries[idx + 1][0])
        return int(start_row)

    def slice(self, start_row, count):
        if self.total_rows == 0 or count <= 0 or start_row >= self.total_rows:
            return {
                "start_row": int(start_row),
                "total_rows": int(self.total_rows),
                "rows": [],
            }
        bv = self.bv
        end_row = min(self.total_rows, start_row + count)
        idx = bisect.bisect_right(self.row_starts, start_row) - 1
        if idx < 0:
            idx = 0
        patched_set = _patched_ea_set(bv)
        rows = []

        while idx < len(self.entries) and len(rows) < (end_row - start_row):
            e_row, e_count, kind, s_ea, e_ea, seg_name, payload = self.entries[idx]
            if e_row >= end_row:
                break
            if e_row + e_count <= start_row:
                idx += 1
                continue

            if kind == "segment_header":
                seg = payload
                header_text = (
                    f"; ── {seg['name']}  0x{seg['start_ea']:x}..0x{seg['end_ea']:x}"
                    f"  {seg['perm']}  {seg['class']} ──"
                )
                rows.append(
                    {
                        "row_idx": int(e_row),
                        "ea": int(s_ea),
                        "seg": seg_name,
                        "kind": "segment_header",
                        "bytes": "",
                        "size": 0,
                        "tokens": [{"text": header_text, "kind": "directive"}],
                        "xref_count": 0,
                        "is_cond": False,
                        "is_call": False,
                        "patched": False,
                    }
                )
            elif kind == "function_header":
                f = bv.get_function_at(payload)
                if f is not None:
                    tokens = _tokenize_prototype(f)
                    cmt = f.comment or None
                    row = {
                        "row_idx": int(e_row),
                        "ea": int(s_ea),
                        "seg": seg_name,
                        "kind": "function_header",
                        "bytes": "",
                        "size": 0,
                        "label": f.name,
                        "tokens": tokens,
                        "xref_count": _xref_count(bv, f.start),
                        "is_cond": False,
                        "is_call": False,
                        "patched": False,
                    }
                    if cmt:
                        row["comment"] = cmt
                    rows.append(row)
                else:
                    rows.append(
                        {
                            "row_idx": int(e_row),
                            "ea": int(s_ea),
                            "seg": seg_name,
                            "kind": "function_header",
                            "bytes": "",
                            "size": 0,
                            "tokens": [{"text": name_of(s_ea), "kind": "symbol", "target": int(s_ea)}],
                            "xref_count": 0,
                            "is_cond": False,
                            "is_call": False,
                            "patched": False,
                        }
                    )
            elif kind == "label":
                lbl = _name_at(s_ea) or f"loc_{s_ea:x}"
                rows.append(
                    {
                        "row_idx": int(e_row),
                        "ea": int(s_ea),
                        "seg": seg_name,
                        "kind": "label",
                        "bytes": "",
                        "size": 0,
                        "label": lbl,
                        "tokens": [
                            {"text": lbl, "kind": "label", "target": int(s_ea), "ident": f"sym:{lbl}"},
                            {"text": ":", "kind": "punctuation"},
                        ],
                        "xref_count": _xref_count(bv, s_ea),
                        "is_cond": False,
                        "is_call": False,
                        "patched": False,
                    }
                )
            elif kind == "block":
                f_start, block = payload
                f = bv.get_function_at(f_start)
                if f is not None:
                    blines = _block_disasm_lines(bv, f, block, seg_name, base_row=e_row, patched_set=patched_set)
                    sub_start = max(0, start_row - e_row)
                    sub_end = min(len(blines), end_row - e_row)
                    rows.extend(blines[sub_start:sub_end])
            elif kind == "string":
                s_obj = payload
                size = max(1, int(e_ea - s_ea))
                raw = bv.read(s_ea, min(size, 16))
                lbl = _name_at(s_ea)
                lit = json.dumps(s_obj.value, ensure_ascii=False)
                tokens = [
                    {"text": "db ", "kind": "directive"},
                    {"text": lit, "kind": "string_lit"},
                ]
                row = {
                    "row_idx": int(e_row),
                    "ea": int(s_ea),
                    "seg": seg_name,
                    "kind": "data",
                    "bytes": " ".join(f"{b:02x}" for b in raw),
                    "size": size,
                    "tokens": tokens,
                    "xref_count": _xref_count(bv, s_ea),
                    "is_cond": False,
                    "is_call": False,
                    "patched": any((s_ea + off) in patched_set for off in range(min(size, 16))),
                }
                if lbl:
                    row["label"] = lbl
                cmt = bv.get_comment_at(s_ea)
                if cmt:
                    row["comment"] = cmt
                scol = _ITEM_COLORS.get(int(s_ea))
                if scol is not None:
                    row["color"] = int(scol)
                rows.append(row)
            elif kind == "data":
                dv = payload
                size = max(1, int(e_ea - s_ea))
                raw = bv.read(s_ea, min(size, 16))
                lbl = _name_at(s_ea)
                directive = {1: "db", 2: "dw", 4: "dd", 8: "dq"}.get(size, "data")
                tokens = [{"text": f"{directive} ", "kind": "directive"}]
                if size in (1, 2, 4, 8) and len(raw) == size:
                    endian_fmt = ">" if bv.endianness == Endianness.BigEndian else "<"
                    fmt_ch = {1: "B", 2: "H", 4: "I", 8: "Q"}[size]
                    val = struct.unpack(endian_fmt + fmt_ch, raw)[0]
                    if size in (4, 8) and bv.is_valid_offset(val):
                        target_name = _name_at(val)
                        if target_name:
                            tokens.append(
                                {"text": target_name, "kind": "symbol", "target": int(val), "ident": f"sym:{target_name}"}
                            )
                        else:
                            tokens.append({"text": f"0x{val:x}", "kind": "address", "target": int(val)})
                    else:
                        tokens.append({"text": f"0x{val:x}", "kind": "immediate"})
                else:
                    ty_str = str(dv.type) if dv is not None and dv.type is not None else f"uint8_t[{size}]"
                    tokens.append({"text": ty_str, "kind": "type_name"})
                row = {
                    "row_idx": int(e_row),
                    "ea": int(s_ea),
                    "seg": seg_name,
                    "kind": "data",
                    "bytes": " ".join(f"{b:02x}" for b in raw),
                    "size": size,
                    "tokens": tokens,
                    "xref_count": _xref_count(bv, s_ea),
                    "is_cond": False,
                    "is_call": False,
                    "patched": any((s_ea + off) in patched_set for off in range(min(size, 16))),
                }
                if lbl:
                    row["label"] = lbl
                cmt = bv.get_comment_at(s_ea)
                if cmt:
                    row["comment"] = cmt
                dcol = _ITEM_COLORS.get(int(s_ea))
                if dcol is not None:
                    row["color"] = int(dcol)
                rows.append(row)
            elif kind == "folded":
                size = max(1, int(e_ea - s_ea))
                sample = bv.read(s_ea, min(size, 8))
                all_zero = bool(sample) and all(b == 0 for b in sample)
                folded_tokens = [
                    {"text": "db", "kind": "directive"},
                    {"text": " ", "kind": "plain"},
                    {"text": f"0x{size:x}", "kind": "immediate"},
                    {"text": " ", "kind": "plain"},
                    {"text": "dup", "kind": "directive"},
                    {"text": "(0)" if all_zero else "(?)", "kind": "punctuation"},
                ]
                if not all_zero:
                    folded_tokens.append({"text": "  ; unexplored", "kind": "comment"})
                rows.append(
                    {
                        "row_idx": int(e_row),
                        "ea": int(s_ea),
                        "seg": seg_name,
                        "kind": "folded",
                        "bytes": " ".join(f"{b:02x}" for b in sample),
                        "size": size,
                        "tokens": folded_tokens,
                        "xref_count": 0,
                        "is_cond": False,
                        "is_call": False,
                        "patched": False,
                    }
                )
            idx += 1

        return {
            "start_row": int(start_row),
            "total_rows": int(self.total_rows),
            "rows": rows,
        }


def _linear_index():
    global _LINEAR_INDEX
    bv = _bv()
    if _LINEAR_INDEX is None:
        _LINEAR_INDEX = _LinearIndex(bv)
    return _LINEAR_INDEX


# ---------------------------------------------------------------------------
# Navigation band
# ---------------------------------------------------------------------------


def _intervals_overlap(starts, ends, lo, hi):
    """True if any sorted non-empty interval [starts[i], ends[i]) overlaps [lo, hi)."""
    if not starts:
        return False
    i = bisect.bisect_left(ends, lo + 1)
    return i < len(starts) and starts[i] < hi


def _build_intervals(pairs):
    """Merge overlapping [start, end) intervals and return (starts, ends)."""
    if not pairs:
        return [], []
    pairs.sort()
    merged = [list(pairs[0])]
    for s, e in pairs[1:]:
        if e <= s:
            continue
        if s <= merged[-1][1]:
            if e > merged[-1][1]:
                merged[-1][1] = e
        else:
            merged.append([s, e])
    return [m[0] for m in merged], [m[1] for m in merged]


def _rpc_nav_band(params):
    wait_analysis()
    bv = _bv()
    n_buckets = max(1, min(4096, int(params.get("buckets") or 512)))
    segments = _segments_list()
    min_ea = int(bv.start)
    max_ea = int(bv.end)
    if max_ea <= min_ea or not segments:
        return {"min_ea": min_ea, "max_ea": max_ea, "buckets": [], "segments": segments}

    mapped_s, mapped_e = _build_intervals([(s["start_ea"], s["end_ea"]) for s in segments])
    ext_s, ext_e = _build_intervals([(s["start_ea"], s["end_ea"]) for s in segments if s["class"] == "EXTERN"])

    reg_pairs = []
    lib_pairs = []
    for f in bv.functions:
        sym = bv.get_symbol_at(f.start)
        is_lib = sym is not None and sym.type in (SymbolType.LibraryFunctionSymbol, SymbolType.ImportedFunctionSymbol)
        target = lib_pairs if is_lib else reg_pairs
        for r in f.address_ranges:
            if r.end > r.start:
                target.append((r.start, r.end))
    reg_s, reg_e = _build_intervals(reg_pairs)
    lib_s, lib_e = _build_intervals(lib_pairs)

    str_s, str_e = _build_intervals([(s.start, s.start + max(1, s.length)) for s in _strings()])
    data_pairs = []
    for ea, dv in bv.data_vars.items():
        w = int(dv.type.width) if dv.type is not None and dv.type.width > 0 else 1
        data_pairs.append((ea, ea + w))
    data_s, data_e = _build_intervals(data_pairs)

    span = max_ea - min_ea
    buckets = []
    for i in range(n_buckets):
        b_start = min_ea + (span * i) // n_buckets
        b_end = min_ea + (span * (i + 1)) // n_buckets
        if b_end <= b_start:
            b_end = b_start + 1

        if not _intervals_overlap(mapped_s, mapped_e, b_start, b_end):
            kind = "hole"
        elif _intervals_overlap(ext_s, ext_e, b_start, b_end):
            kind = "external"
        elif _intervals_overlap(reg_s, reg_e, b_start, b_end):
            kind = "regular_func"
        elif _intervals_overlap(lib_s, lib_e, b_start, b_end):
            kind = "library_func"
        elif _intervals_overlap(str_s, str_e, b_start, b_end):
            kind = "string"
        elif _intervals_overlap(data_s, data_e, b_start, b_end):
            kind = "data"
        else:
            kind = "unexplored"

        buckets.append({"kind": kind, "start_ea": int(b_start), "end_ea": int(b_end)})

    return {
        "min_ea": min_ea,
        "max_ea": max_ea,
        "buckets": buckets,
        "segments": segments,
    }


# ---------------------------------------------------------------------------
# Linear disassembly RPCs
# ---------------------------------------------------------------------------


def _rpc_linear_metrics(params):
    wait_analysis()
    return _linear_index().metrics()


def _rpc_linear_slice(params):
    wait_analysis()
    start_row = max(0, int(params.get("start_row") or 0))
    count = max(0, min(2000, int(params.get("count") or 100)))
    return _linear_index().slice(start_row, count)


def _rpc_linear_locate(params):
    wait_analysis()
    ea = resolve(params["ea"]) if isinstance(params.get("ea"), str) else int(params["ea"])
    return _linear_index().locate(ea)


# ---------------------------------------------------------------------------
# CFG & Call Graph RPCs
# ---------------------------------------------------------------------------


def _edge_kind(branch_type):
    if branch_type == BranchType.TrueBranch:
        return "true"
    if branch_type == BranchType.FalseBranch:
        return "false"
    if branch_type == BranchType.UnconditionalBranch:
        return "unconditional"
    if branch_type in (
        BranchType.IndirectBranch,
        BranchType.UnresolvedBranch,
        BranchType.CallDestination,
        BranchType.FunctionReturn,
        BranchType.ExceptionBranch,
    ):
        return "indirect"
    return "unconditional"


def _rpc_cfg(params):
    wait_analysis()
    bv = _bv()
    f = func(params["func_ea"])
    blocks = _blocks(f)
    seg_name = _seg_name_at(bv, f.start)
    patched_set = _patched_ea_set(bv)

    id_by_start = {block.start: i for i, block in enumerate(blocks)}
    entry_id = id_by_start.get(f.start, 0)

    out_blocks = []
    out_edges = []
    for i, block in enumerate(blocks):
        lbl = None
        if block.start == f.start:
            lbl = f.name
        else:
            sym = bv.get_symbol_at(block.start)
            if sym is not None:
                lbl = sym.name
            elif block.incoming_edges:
                lbl = f"loc_{block.start:x}"
        lines = _block_disasm_lines(bv, f, block, seg_name, base_row=0, patched_set=patched_set)
        blk_obj = {
            "id": i,
            "start_ea": int(block.start),
            "end_ea": int(block.end),
            "lines": lines,
        }
        if lbl:
            blk_obj["label"] = lbl
        out_blocks.append(blk_obj)

        for edge in block.outgoing_edges:
            if edge.target is None:
                continue
            dst_id = id_by_start.get(edge.target.start)
            if dst_id is not None:
                out_edges.append(
                    {
                        "from": i,
                        "to": dst_id,
                        "kind": _edge_kind(edge.type),
                    }
                )

    return {
        "func_ea": int(f.start),
        "func_name": f.name,
        "entry_id": int(entry_id),
        "blocks": out_blocks,
        "edges": out_edges,
    }


def _classify_node_kind(bv, ea):
    sym = bv.get_symbol_at(ea)
    if sym is not None and sym.type in _IMPORT_TYPES:
        return "import"
    if bv.get_function_at(ea) is not None:
        return "func"
    if bv.get_string_at(ea) is not None:
        return "string"
    return "data"


def _rpc_call_graph(params):
    wait_analysis()
    bv = _bv()
    raw_ea = resolve(params["ea"])
    depth = max(1, min(3, int(params.get("depth") or 2)))
    direction = (params.get("dir") or "both").lower()

    center_func = _function_containing(raw_ea)
    center_ea = center_func.start if center_func is not None else raw_ea

    max_nodes = 200
    nodes_by_ea = {}
    nodes = []
    edges_set = set()
    edges = []

    def ensure_node(ea):
        if ea in nodes_by_ea:
            return nodes_by_ea[ea]
        if len(nodes) >= max_nodes:
            return None
        nid = len(nodes)
        nodes_by_ea[ea] = nid
        nodes.append(
            {
                "id": nid,
                "ea": int(ea),
                "name": name_of(ea),
                "kind": _classify_node_kind(bv, ea),
                "is_center": ea == center_ea,
            }
        )
        return nid

    def add_edge(src_ea, dst_ea):
        src_id = ensure_node(src_ea)
        dst_id = ensure_node(dst_ea)
        if src_id is None or dst_id is None or src_id == dst_id:
            return
        key = (src_id, dst_id)
        if key not in edges_set:
            edges_set.add(key)
            edges.append({"from": src_id, "to": dst_id, "kind": "indirect"})

    ensure_node(center_ea)

    if direction in ("both", "callers"):
        queue = collections.deque([(center_ea, 0)])
        visited = {center_ea}
        while queue and len(nodes) < max_nodes:
            cur_ea, d = queue.popleft()
            if d >= depth:
                continue
            caller_eas = set()
            f = bv.get_function_at(cur_ea)
            if f is not None:
                for cf in f.callers:
                    caller_eas.add(cf.start)
            for ref in _code_refs(bv, cur_ea):
                if ref.function is not None:
                    caller_eas.add(ref.function.start)
            for cea in sorted(caller_eas):
                add_edge(cea, cur_ea)
                if cea not in visited and cea in nodes_by_ea:
                    visited.add(cea)
                    queue.append((cea, d + 1))

    if direction in ("both", "callees"):
        queue = collections.deque([(center_ea, 0)])
        visited = {center_ea}
        while queue and len(nodes) < max_nodes:
            cur_ea, d = queue.popleft()
            if d >= depth:
                continue
            f = bv.get_function_at(cur_ea)
            if f is None:
                continue
            callee_eas = set()
            for cf in f.callees:
                callee_eas.add(cf.start)
            for target_ea in f.callee_addresses:
                if bv.is_valid_offset(target_ea):
                    callee_eas.add(_callee_address(bv, target_ea))
            for cea in sorted(callee_eas):
                add_edge(cur_ea, cea)
                if cea not in visited and cea in nodes_by_ea:
                    visited.add(cea)
                    queue.append((cea, d + 1))

    return {
        "center_ea": int(center_ea),
        "nodes": nodes,
        "edges": edges,
    }


# ---------------------------------------------------------------------------
# Decompiler / IL RPC
# ---------------------------------------------------------------------------


def _collect_lvars(f):
    """Extract parameters and local variables for DecompiledFunc.lvars."""
    bv = _bv()
    param_list = list(f.parameter_vars)
    param_keys = {(v.source_type, v.storage, v.index) for v in param_list}
    user_var_keys = set()
    try:
        for uv in getattr(f, "user_vars", None) or ():
            user_var_keys.add((uv.source_type, uv.storage, uv.index))
    except Exception:
        pass
    seen = set()
    ordered = []

    for v in param_list:
        key = (v.source_type, v.storage, v.index)
        if key not in seen:
            seen.add(key)
            ordered.append((v, True))

    for v in getattr(f, "vars", ()):
        key = (v.source_type, v.storage, v.index)
        if key not in seen:
            seen.add(key)
            ordered.append((v, key in param_keys))

    for sv in getattr(f, "stack_layout", ()):
        key = (sv.source_type, sv.storage, sv.index)
        if key not in seen:
            seen.add(key)
            ordered.append((sv, key in param_keys))

    arch = f.arch
    lvars = []
    for v, is_arg in ordered:
        key = (v.source_type, v.storage, v.index)
        ty_str = str(v.type) if v.type is not None else ""
        stack_off = None
        if v.source_type == VariableSourceType.StackVariableSourceType:
            stack_off = int(v.storage)
            sign = "+" if stack_off >= 0 else "-"
            location = f"stack{sign}0x{abs(stack_off):x}"
        elif v.source_type == VariableSourceType.RegisterVariableSourceType:
            try:
                location = arch.get_reg_name(v.storage) if arch is not None else f"reg{v.storage}"
            except Exception:
                location = f"reg{v.storage}"
        elif v.source_type == VariableSourceType.FlagVariableSourceType:
            try:
                location = arch.get_flag_name(v.storage) if arch is not None else f"flag{v.storage}"
            except Exception:
                location = f"flag{v.storage}"
        else:
            location = ""

        is_user = key in user_var_keys
        cmt = _get_lvar_comment(bv, f.start, v.name)
        entry = {
            "name": v.name,
            "ty": ty_str,
            "location": location,
            "is_arg": is_arg,
            "is_user_name": is_user,
            "is_user_type": is_user,
        }
        if stack_off is not None:
            entry["stack_off"] = stack_off
        if cmt:
            entry["comment"] = cmt
        lvars.append(entry)
    return lvars


def _append_pseudo_line(bv, lines, ea_map, bn_tokens, line_ea=None):
    """Append one tokenized PseudoLine and record EA spans."""
    line_idx = len(lines)
    tokens = _convert_tokens(bv, bn_tokens)
    primary_ea = int(line_ea) if isinstance(line_ea, int) and line_ea > 0 and bv.is_valid_offset(line_ea) else None

    # Track per-token instruction address spans when available.
    col = 0
    span_start = None
    span_end = None
    span_ea = None
    added_any_span = False

    def flush_span():
        nonlocal added_any_span
        if span_ea is not None and span_start is not None and span_end is not None and span_end > span_start:
            ea_map.append(
                {
                    "ea": int(span_ea),
                    "line": line_idx,
                    "col_start": int(span_start),
                    "col_end": int(span_end),
                }
            )
            added_any_span = True

    for tok in bn_tokens:
        tlen = len(str(tok.text))
        taddr = getattr(tok, "address", 0)
        valid_ea = int(taddr) if isinstance(taddr, int) and taddr > 0 and bv.is_valid_offset(taddr) else None
        if valid_ea is not None and primary_ea is None:
            primary_ea = valid_ea
        if valid_ea is not None and str(tok.text).strip():
            if span_ea == valid_ea:
                span_end = col + tlen
            else:
                flush_span()
                span_ea = valid_ea
                span_start = col
                span_end = col + tlen
        col += tlen
    flush_span()

    if not added_any_span and primary_ea is not None:
        full_text = "".join(t["text"] for t in tokens)
        stripped = full_text.lstrip()
        lead = len(full_text) - len(stripped)
        end_col = lead + len(stripped.rstrip())
        if end_col > lead:
            ea_map.append(
                {
                    "ea": primary_ea,
                    "line": line_idx,
                    "col_start": lead,
                    "col_end": end_col,
                }
            )

    pline = {"line": line_idx, "tokens": tokens}
    if primary_ea is not None:
        pline["ea"] = primary_ea
    lines.append(pline)


_CAST_TYPE_QUALIFIERS = frozenset(
    {"const", "volatile", "signed", "unsigned", "struct", "union", "enum", "long", "short", "restrict"}
)
_DECL_STMT_STOP_KEYWORDS = frozenset(
    {"return", "goto", "break", "continue", "if", "else", "for", "while", "do", "switch", "case", "default"}
)


def _strip_casts_from_tokens(tokens):
    """Remove C-style `(type *)` cast sequences from one PseudoLine's token list."""
    n = len(tokens)
    out = []
    i = 0

    def prev_non_space():
        for k in range(len(out) - 1, -1, -1):
            if out[k]["text"].strip():
                return out[k]
        return None

    while i < n:
        tok = tokens[i]
        if tok["text"].strip() == "(":
            prev = prev_non_space()
            # Never strip parameter lists after a function/keyword/variable name.
            if prev is None or (
                prev["kind"] not in ("symbol", "import", "variable", "field")
                and prev["text"].strip() not in ("if", "while", "for", "switch", "sizeof", "alignof", "typeof")
            ):
                j = i + 1
                has_type = False
                valid_cast = True
                while j < n:
                    t = tokens[j]
                    ts = t["text"].strip()
                    if not ts:
                        j += 1
                        continue
                    if ts == ")":
                        break
                    if t["kind"] == "type_name":
                        has_type = True
                    elif t["kind"] == "keyword" and ts in _CAST_TYPE_QUALIFIERS:
                        has_type = True
                    elif ts in ("*", "&", "::", "const", "volatile"):
                        pass
                    else:
                        valid_cast = False
                        break
                    j += 1

                if valid_cast and has_type and j < n and tokens[j]["text"].strip() == ")":
                    # Verify the next non-space token starts an expression (not `;`, `,`, `)`, `{`).
                    k = j + 1
                    while k < n and not tokens[k]["text"].strip():
                        k += 1
                    if k < n:
                        nxt = tokens[k]
                        ns = nxt["text"].strip()
                        if (
                            nxt["kind"]
                            in ("variable", "symbol", "import", "immediate", "address", "string_lit", "register", "field")
                            or ns in ("(", "&", "*", "-", "~", "!", "+", "sizeof", "NULL", "nullptr", "true", "false")
                        ):
                            i = j + 1
                            # Collapse redundant single space immediately after removed cast if preceded by space or open paren.
                            if i < n and tokens[i]["text"] == " " and (
                                not out or out[-1]["text"].endswith((" ", "(", "=", "[", ","))
                            ):
                                i += 1
                            continue
        out.append(tok)
        i += 1
    return out


def _apply_hide_casts(lines, ea_map):
    """Strip C type casts from body lines (skipping line 0 prototype) and adjust ea_map."""
    modified_lines = set()
    for pline in lines:
        if pline["line"] == 0:
            continue
        orig_toks = pline["tokens"]
        new_toks = _strip_casts_from_tokens(orig_toks)
        if len(new_toks) != len(orig_toks):
            pline["tokens"] = new_toks
            modified_lines.add(pline["line"])

    if not modified_lines:
        return lines, ea_map

    line_by_idx = {pl["line"]: pl for pl in lines}
    new_ea_map = []
    seen_mod = set()
    for span in ea_map:
        lno = span["line"]
        if lno not in modified_lines:
            new_ea_map.append(span)
            continue
        if lno in seen_mod:
            continue
        seen_mod.add(lno)
        pl = line_by_idx.get(lno)
        ea = pl.get("ea") if pl is not None else span["ea"]
        if pl is not None and ea is not None:
            full_text = "".join(t["text"] for t in pl["tokens"])
            stripped = full_text.lstrip()
            lead = len(full_text) - len(stripped)
            end_col = lead + len(stripped.rstrip())
            if end_col > lead:
                new_ea_map.append({"ea": int(ea), "line": lno, "col_start": lead, "col_end": end_col})
    return lines, new_ea_map


def _is_local_decl_line(pline):
    """Heuristic for an uninitialized local variable declaration line at the top of a function body."""
    toks = pline.get("tokens") or []
    non_space = [t for t in toks if t["text"].strip()]
    if not non_space:
        return False
    first = non_space[0]
    last = non_space[-1]
    if last["text"].strip() != ";":
        return False
    if first["kind"] not in ("type_name", "keyword"):
        return False
    if first["text"].strip() in _DECL_STMT_STOP_KEYWORDS:
        return False
    # Do not collapse lines that perform assignments or function calls.
    for t in non_space:
        ts = t["text"].strip()
        if ts in ("=", "(", "{", "}"):
            return False
    return True


def _apply_collapse_decls(lines, ea_map):
    """Collapse leading local variable declaration lines into a single summary comment line."""
    if len(lines) < 3:
        return lines, ea_map

    # Find body opening `{` (usually line 1) or start right after prototype (line 1).
    scan_start = 1
    if len(lines) > 1:
        line1_txt = "".join(t["text"] for t in lines[1].get("tokens") or []).strip()
        if line1_txt == "{":
            scan_start = 2

    decl_start = None
    decl_end = None
    for idx in range(scan_start, len(lines)):
        txt = "".join(t["text"] for t in lines[idx].get("tokens") or []).strip()
        if not txt:
            if decl_start is not None:
                break
            continue
        if _is_local_decl_line(lines[idx]):
            if decl_start is None:
                decl_start = idx
            decl_end = idx + 1
        else:
            break

    if decl_start is None or decl_end is None or (decl_end - decl_start) < 1:
        return lines, ea_map

    count = decl_end - decl_start
    placeholder = {
        "line": decl_start,
        "tokens": [{"text": f"    // [{count} local variable declaration(s) collapsed]", "kind": "comment"}],
    }

    old_to_new = {}
    new_lines = []
    for idx, pl in enumerate(lines):
        if decl_start <= idx < decl_end:
            if idx == decl_start:
                new_lines.append(placeholder)
            continue
        new_idx = len(new_lines)
        old_to_new[pl["line"]] = new_idx
        updated = dict(pl)
        updated["line"] = new_idx
        new_lines.append(updated)

    new_ea_map = []
    for span in ea_map:
        mapped = old_to_new.get(span["line"])
        if mapped is not None:
            new_span = dict(span)
            new_span["line"] = mapped
            new_ea_map.append(new_span)

    return new_lines, new_ea_map


def _decompile_impl(func_ea, il_level=None, options=None):
    wait_analysis()
    bv = _bv()
    f = func(func_ea)
    opts = options if isinstance(options, dict) else {}
    if opts.get("no_cache"):
        f.reanalyze()
        _wait_analysis(bv)
        f = func(f.start)

    requested = (il_level or "pseudocode").lower()
    if requested not in ("pseudocode", "hlil", "mlil", "llil"):
        requested = "pseudocode"

    sig = _prototype(f)
    lvars = _collect_lvars(f)
    lines = []
    ea_map = []
    notice = None
    active_level = requested

    # Prepend prototype signature as line 0.
    proto_tokens = _tokenize_prototype(f)
    lines.append({"line": 0, "ea": int(f.start), "tokens": proto_tokens})
    ea_map.append(
        {
            "ea": int(f.start),
            "line": 0,
            "col_start": 0,
            "col_end": sum(len(t["text"]) for t in proto_tokens),
        }
    )

    try:
        il_lines = None
        if requested == "pseudocode":
            hlil = f.hlil
            pseudo_c = getattr(f, "pseudo_c", None)
            if hlil is not None and pseudo_c is not None:
                il_lines = list(pseudo_c.get_linear_lines(hlil.root))
                active_level = "pseudocode"
            elif hlil is not None:
                # Fallback to HLIL if Pseudo-C language representation is unavailable.
                root_lines = getattr(hlil.root, "lines", None)
                if root_lines is not None:
                    il_lines = list(root_lines)
                else:
                    il_lines = [
                        dline
                        for blk in sorted(hlil.basic_blocks, key=lambda b: b.start)
                        for dline in blk.get_disassembly_text()
                    ]
                active_level = "hlil"
        elif requested == "hlil":
            hlil = f.hlil
            if hlil is not None:
                root_lines = getattr(hlil.root, "lines", None)
                if root_lines is not None:
                    il_lines = list(root_lines)
                else:
                    il_lines = [
                        dline
                        for blk in sorted(hlil.basic_blocks, key=lambda b: b.start)
                        for dline in blk.get_disassembly_text()
                    ]
        elif requested == "mlil":
            mlil = f.mlil
            if mlil is not None:
                il_lines = [
                    dline
                    for blk in sorted(mlil.basic_blocks, key=lambda b: b.start)
                    for dline in blk.get_disassembly_text()
                ]
        elif requested == "llil":
            llil = f.llil
            if llil is not None:
                il_lines = [
                    dline
                    for blk in sorted(llil.basic_blocks, key=lambda b: b.start)
                    for dline in blk.get_disassembly_text()
                ]

        if il_lines is not None:
            for dline in il_lines:
                _append_pseudo_line(bv, lines, ea_map, dline.tokens, getattr(dline, "address", None))
        else:
            why = f"Binary Ninja skipped analysis ({f.analysis_skip_reason.name})" if f.analysis_skipped else "IL unavailable"
            notice = f"Decompilation unavailable ({why}); showing disassembly"
            for block in _blocks(f):
                for dline in block.get_disassembly_text():
                    _append_pseudo_line(bv, lines, ea_map, dline.tokens, getattr(dline, "address", None))
    except Exception as e:
        notice = f"Decompilation failed ({e}); showing disassembly"
        for block in _blocks(f):
            for dline in block.get_disassembly_text():
                _append_pseudo_line(bv, lines, ea_map, dline.tokens, getattr(dline, "address", None))

    if opts.get("hide_casts") and active_level in ("pseudocode", "hlil"):
        lines, ea_map = _apply_hide_casts(lines, ea_map)
    if opts.get("collapse_decls") and active_level in ("pseudocode", "hlil"):
        lines, ea_map = _apply_collapse_decls(lines, ea_map)

    out = {
        "func_ea": int(f.start),
        "func_name": f.name,
        "il_level": active_level,
        "signature": sig,
        "lines": lines,
        "ea_map": ea_map,
        "lvars": lvars,
    }
    if notice:
        out["notice"] = notice
    return out


def _rpc_decompile(params):
    return _decompile_impl(params["func_ea"], il_level=params.get("il_level"), options=None)


def _rpc_decompile_ex(params):
    return _decompile_impl(params["func_ea"], il_level=params.get("il_level"), options=params.get("options"))


# ---------------------------------------------------------------------------
# Paginated Navigator List RPCs
# ---------------------------------------------------------------------------


# Largest page a list RPC returns.
_MAX_PAGE = 20000


def _func_flags(bv, f):
    flags = []
    sym = bv.get_symbol_at(f.start)
    if sym is not None:
        if sym.type in (SymbolType.LibraryFunctionSymbol, SymbolType.ImportedFunctionSymbol):
            flags.append("lib")
        if sym.type == SymbolType.ImportedFunctionSymbol:
            flags.append("thunk")
    if getattr(f, "can_return", None) is not None and not f.can_return.value:
        flags.append("noreturn")
    if not getattr(f, "auto", True):
        flags.append("user")
    return flags


def _rpc_list_functions(params):
    wait_analysis()
    bv = _bv()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    rx = _regex(params.get("filter"))
    sort_key = (params.get("sort") or "address").lower()

    matched = [f for f in bv.functions if rx is None or rx.search(f.name)]
    if params.get("named_only"):
        matched = [f for f in matched if f.name != f"sub_{f.start:x}"]
    total = len(matched)

    if sort_key == "name":
        matched.sort(key=lambda f: (f.name.lower(), f.start))
    elif sort_key == "size_desc":
        matched.sort(key=lambda f: (-f.total_bytes, f.start))
    elif sort_key == "xrefs_desc":
        scored = [(_xref_count(bv, f.start), f) for f in matched]
        scored.sort(key=lambda pair: (-pair[0], pair[1].start))
        page = scored[offset : offset + limit]
        items = []
        for xrefs, f in page:
            item = {
                "ea": int(f.start),
                "end_ea": int(_func_end(f)),
                "name": f.name,
                "size": int(f.total_bytes),
                "seg": _seg_name_at(bv, f.start),
                "flags": _func_flags(bv, f),
                "xrefs": int(xrefs),
            }
            dem = _demangled_at(bv, f.start, f.name)
            if dem:
                item["demangled"] = dem
            items.append(item)
        return {"total": total, "offset": offset, "items": items}
    else:
        matched.sort(key=lambda f: f.start)

    items = []
    for f in matched[offset : offset + limit]:
        item = {
            "ea": int(f.start),
            "end_ea": int(_func_end(f)),
            "name": f.name,
            "size": int(f.total_bytes),
            "seg": _seg_name_at(bv, f.start),
            "flags": _func_flags(bv, f),
            "xrefs": int(_xref_count(bv, f.start)),
        }
        dem = _demangled_at(bv, f.start, f.name)
        if dem:
            item["demangled"] = dem
        items.append(item)
    return {"total": total, "offset": offset, "items": items}


def _rpc_list_strings(params):
    wait_analysis()
    bv = _bv()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    rx = _regex(params.get("filter"))
    sort_key = (params.get("sort") or "address").lower()

    matched = []
    for s in _strings():
        val = s.value
        if rx is None or rx.search(val):
            matched.append((s, val))
    total = len(matched)

    if sort_key == "name":
        matched.sort(key=lambda p: (p[1].lower(), p[0].start))
    elif sort_key == "size_desc":
        matched.sort(key=lambda p: (-p[0].length, p[0].start))
    elif sort_key == "xrefs_desc":
        scored = [(_xref_count(bv, s.start), s, val) for s, val in matched]
        scored.sort(key=lambda t: (-t[0], t[1].start))
        items = [
            {
                "ea": int(s.start),
                "text": val,
                "len": int(s.length),
                "encoding": _string_encoding(s.type),
                "seg": _seg_name_at(bv, s.start),
                "xrefs": int(xrefs),
            }
            for xrefs, s, val in scored[offset : offset + limit]
        ]
        return {"total": total, "offset": offset, "items": items}
    else:
        matched.sort(key=lambda p: p[0].start)

    items = [
        {
            "ea": int(s.start),
            "text": val,
            "len": int(s.length),
            "encoding": _string_encoding(s.type),
            "seg": _seg_name_at(bv, s.start),
            "xrefs": int(_xref_count(bv, s.start)),
        }
        for s, val in matched[offset : offset + limit]
    ]
    return {"total": total, "offset": offset, "items": items}


def _rpc_list_imports(params):
    wait_analysis()
    bv = _bv()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    all_imports = imports(params.get("filter"))
    total = len(all_imports)
    items = []
    for ea, module, name in all_imports[offset : offset + limit]:
        sym = bv.get_symbol_at(ea)
        ordinal = getattr(sym, "ordinal", None) if sym is not None else None
        entry = {
            "ea": int(ea),
            "module": module,
            "name": name,
            "xrefs": int(_xref_count(bv, ea)),
        }
        if isinstance(ordinal, int) and ordinal > 0:
            entry["ordinal"] = ordinal
        items.append(entry)
    return {"total": total, "offset": offset, "items": items}


def _rpc_list_exports(params):
    wait_analysis()
    bv = _bv()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    rx = _regex(params.get("filter"))
    all_exports = [(ea, name) for ea, name in _exports() if rx is None or rx.search(name)]
    total = len(all_exports)
    items = []
    for ea, name in all_exports[offset : offset + limit]:
        sym = bv.get_symbol_at(ea)
        ordinal = getattr(sym, "ordinal", None) if sym is not None else None
        entry = {"ea": int(ea), "name": name}
        if isinstance(ordinal, int) and ordinal > 0:
            entry["ordinal"] = ordinal
        items.append(entry)
    return {"total": total, "offset": offset, "items": items}


def _rpc_list_segments(params):
    wait_analysis()
    return _segments_list()


def _type_kind(ty):
    if ty.type_class == TypeClass.StructureTypeClass:
        if getattr(ty, "type", None) == StructureVariant.UnionStructureType:
            return "union"
        return "struct"
    if ty.type_class == TypeClass.EnumerationTypeClass:
        return "enum"
    return "typedef"


def _type_member_count(ty):
    if ty.type_class in (TypeClass.StructureTypeClass, TypeClass.EnumerationTypeClass):
        return len(getattr(ty, "members", ()))
    return 0


def _rpc_list_types(params):
    wait_analysis()
    bv = _bv()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    rx = _regex(params.get("filter"))

    entries = []
    for qname, ty in bv.types.items():
        name = str(qname)
        if rx is None or rx.search(name):
            entries.append((name, ty))
    entries.sort(key=lambda pair: pair[0].lower())
    total = len(entries)

    items = [
        {
            "name": name,
            "kind": _type_kind(ty),
            "size": int(getattr(ty, "width", 0) or 0),
            "align": int(getattr(ty, "alignment", 0) or 0),
            "member_count": int(_type_member_count(ty)),
        }
        for name, ty in entries[offset : offset + limit]
    ]
    return {"total": total, "offset": offset, "items": items}


def _format_type_c_decl(bv, name, ty):
    """Render a readable C declaration for a Binary Ninja Type."""
    try:
        if hasattr(ty, "get_lines"):
            lines = ty.get_lines(bv, name)
            if lines:
                return "\n".join(str(line) for line in lines)
    except Exception:
        pass
    kind = _type_kind(ty)
    if kind in ("struct", "union"):
        body = []
        for m in getattr(ty, "members", ()):
            m_name = m.name or f"field_{m.offset:x}"
            body.append(f"    {m.type} {m_name}; // +0x{m.offset:x}")
        return f"{kind} {name} {{\n" + "\n".join(body) + "\n};"
    if kind == "enum":
        body = [f"    {m.name} = 0x{m.value:x}," for m in getattr(ty, "members", ())]
        return f"enum {name} {{\n" + "\n".join(body) + "\n};"
    return f"typedef {ty} {name};"


def _rpc_type_detail(params):
    wait_analysis()
    bv = _bv()
    name = params["name"]
    ty = bv.get_type_by_name(name)
    if ty is None:
        ty = bv.types.get(name)
    if ty is None:
        raise LookupError(f"unknown type: {name}")

    # Resolve NamedTypeReference to inspect underlying members when possible.
    resolved = ty
    if ty.type_class == TypeClass.NamedTypeReferenceClass:
        target = None
        if getattr(ty, "type_id", None):
            target = bv.get_type_by_id(ty.type_id)
        if target is None and getattr(ty, "name", None):
            target = bv.get_type_by_name(str(ty.name))
        if target is not None:
            resolved = target

    kind = _type_kind(ty)
    members = []
    if resolved.type_class == TypeClass.StructureTypeClass:
        for m in getattr(resolved, "members", ()):
            m_ty = m.type
            members.append(
                {
                    "offset": int(m.offset),
                    "name": m.name or f"field_{m.offset:x}",
                    "ty": str(m_ty) if m_ty is not None else "",
                    "size": int(getattr(m_ty, "width", 0) or 0),
                }
            )
    elif resolved.type_class == TypeClass.EnumerationTypeClass:
        width = int(getattr(resolved, "width", 0) or 0)
        for m in getattr(resolved, "members", ()):
            members.append(
                {
                    "offset": int(m.value),
                    "name": m.name,
                    "ty": "",
                    "size": width,
                }
            )

    return {
        "name": str(name),
        "kind": kind,
        "size": int(getattr(resolved, "width", 0) or 0),
        "align": int(getattr(resolved, "alignment", 0) or 0),
        "c_decl": _format_type_c_decl(bv, str(name), ty),
        "members": members,
    }


# ---------------------------------------------------------------------------
# Xrefs, ReadBytes, EaInfo, Search, PatchedBytes RPCs
# ---------------------------------------------------------------------------


def _rpc_xrefs(params):
    wait_analysis()
    bv = _bv()
    ea = resolve(params["ea"])

    to_entries = []
    seen_to = set()
    for ref in _code_refs(bv, ea):
        f = ref.function
        kind = "call" if (f is not None and _is_call(f, ref.address, ref.arch)) else "jump"
        key = (ref.address, kind)
        if key in seen_to:
            continue
        seen_to.add(key)
        entry = {
            "ea": int(ref.address),
            "kind": kind,
            "preview": _single_ea_preview(bv, ref.address),
        }
        if f is not None:
            entry["func"] = f.name
        to_entries.append(entry)

    for source in bv.get_data_refs(ea):
        key = (source, "data")
        if key in seen_to:
            continue
        seen_to.add(key)
        entry = {
            "ea": int(source),
            "kind": "data",
            "preview": _single_ea_preview(bv, source),
        }
        fname = _func_name(source)
        if fname:
            entry["func"] = fname
        to_entries.append(entry)
    to_entries.sort(key=lambda e: e["ea"])

    from_entries = []
    seen_from = set()
    f = bv.get_function_at(ea)
    if f is not None:
        sources = [(source, f, arch) for source, arch in _instructions(f)]
    else:
        owner = _function_containing(ea)
        blocks = _blocks(owner) if owner is not None else ()
        sources = [(ea, owner, next((blk.arch for blk in blocks if blk.start <= ea < blk.end), None))]

    for source, owner, arch in sources:
        if owner is not None:
            targets = bv.get_code_refs_from(source, owner, arch)
            kind = "call" if (targets and _is_call(owner, source, arch)) else "jump"
            for target in targets:
                key = (target, kind)
                if key in seen_from:
                    continue
                seen_from.add(key)
                entry = {
                    "ea": int(target),
                    "kind": kind,
                    "preview": _single_ea_preview(bv, target),
                }
                fname = _func_name(target)
                if fname:
                    entry["func"] = fname
                from_entries.append(entry)
        for target in bv.get_data_refs_from(source):
            key = (target, "data")
            if key in seen_from:
                continue
            seen_from.add(key)
            entry = {
                "ea": int(target),
                "kind": "data",
                "preview": _single_ea_preview(bv, target),
            }
            fname = _func_name(target)
            if fname:
                entry["func"] = fname
            from_entries.append(entry)

    return {
        "ea": int(ea),
        "name": name_of(ea),
        "to": to_entries,
        "from": from_entries,
    }


def _rpc_read_bytes(params):
    bv = _bv()
    ea = resolve(params["ea"]) if isinstance(params.get("ea"), str) else int(params["ea"])
    size = max(0, min(1_048_576, int(params.get("size") or 0)))
    data = bv.read(ea, size) if size > 0 else b""
    out = {
        "ea": int(ea),
        "bytes": list(data),
    }
    fo = _file_offset_at(bv, ea)
    if fo is not None:
        out["file_offset"] = fo
    return out


def _rpc_ea_info(params):
    wait_analysis()
    bv = _bv()
    ea = resolve(params["ea"]) if isinstance(params.get("ea"), str) else int(params["ea"])
    owner = _function_containing(ea)
    name = _name_at(ea)
    dem = _demangled_at(bv, ea, name)

    ty_str = None
    if owner is not None and owner.start == ea:
        ty_str = _prototype(owner)
    else:
        dv = bv.get_data_var_at(ea)
        if dv is not None and dv.type is not None:
            ty_str = str(dv.type)

    cmt = None
    if owner is not None:
        cmt = owner.get_comment_at(ea) or (owner.comment if owner.start == ea else None) or None
    if not cmt:
        cmt = bv.get_comment_at(ea) or None

    out = {
        "ea": int(ea),
        "seg": _seg_name_at(bv, ea),
        "raw_bytes": list(bv.read(ea, 16)),
    }
    fo = _file_offset_at(bv, ea)
    if fo is not None:
        out["file_offset"] = fo
    if name:
        out["name"] = name
    if dem:
        out["demangled"] = dem
    if owner is not None:
        out["func_name"] = owner.name
        out["func_ea"] = int(owner.start)
        fflags = _func_flags(bv, owner)
        bits = 0
        if "noreturn" in fflags:
            bits |= 0x01
        if "lib" in fflags:
            bits |= 0x02
        if "thunk" in fflags:
            bits |= 0x04
        if "user" in fflags:
            bits |= 0x08
        out["func_flags"] = bits
    if ty_str:
        out["ty"] = ty_str
    if cmt:
        out["comment"] = cmt
    ant = _get_extra_comment(bv, ea, "anterior")
    if ant:
        out["anterior"] = ant
    post = _get_extra_comment(bv, ea, "posterior")
    if post:
        out["posterior"] = post
    col = _item_color_at(bv, ea, owner=owner)
    if col is not None:
        out["item_color"] = int(col)
    return out


def _compile_byte_pattern(query):
    parts = query.strip().split()
    if not parts:
        raise ValueError("empty byte search pattern")
    rx_parts = []
    for part in parts:
        if part in ("?", "??"):
            rx_parts.append(b".")
        elif len(part) == 2:
            val = int(part, 16)
            rx_parts.append(re.escape(bytes([val])))
        else:
            # Allow contiguous hex string without spaces (e.g. "4889e5").
            cleaned = part.lower().removeprefix("0x")
            if len(cleaned) % 2 != 0:
                raise ValueError(f"invalid hex byte token: {part}")
            for i in range(0, len(cleaned), 2):
                pair = cleaned[i : i + 2]
                if pair == "??":
                    rx_parts.append(b".")
                else:
                    rx_parts.append(re.escape(bytes([int(pair, 16)])))
    return re.compile(b"".join(rx_parts), re.DOTALL)


def _rpc_search(params):
    wait_analysis()
    bv = _bv()
    kind = (params.get("kind") or "text").lower()
    query = (params.get("query") or "").strip()
    limit = max(1, min(2000, int(params.get("limit") or 200)))
    if not query:
        return []

    hits = []
    seen = set()

    def add_hit(ea, context, preview):
        if ea in seen:
            return
        seen.add(ea)
        hits.append({"ea": int(ea), "context": context, "preview": preview})

    if kind == "bytes":
        pat = _compile_byte_pattern(query)
        for seg in sorted(bv.segments, key=lambda s: s.start):
            if seg.end <= seg.start:
                continue
            data = bv.read(seg.start, seg.end - seg.start)
            for m in pat.finditer(data):
                ea = seg.start + m.start()
                ctx = _func_name(ea) or _seg_name_at(bv, ea)
                snippet = " ".join(f"{b:02x}" for b in data[m.start() : m.start() + 16])
                add_hit(ea, ctx, snippet)
                if len(hits) >= limit:
                    return hits
        return hits

    if kind == "immediate":
        try:
            target_val = int(query, 0)
        except ValueError:
            raise ValueError(f"invalid immediate value: {query}") from None
        mask64 = target_val & 0xFFFFFFFFFFFFFFFF
        for f in _funcs():
            for block in _blocks(f):
                ea = block.start
                for tokens, length in block:
                    for tok in tokens:
                        tname = getattr(tok.type, "name", "")
                        if tname in ("IntegerToken", "PossibleAddressToken", "CodeRelativeAddressToken"):
                            v = getattr(tok, "value", None)
                            if isinstance(v, int) and (v == target_val or (v & 0xFFFFFFFFFFFFFFFF) == mask64):
                                text = "".join(str(t.text) for t in tokens).strip()
                                add_hit(ea, f.name, text)
                                if len(hits) >= limit:
                                    return hits
                                break
                    ea += length
        return hits

    # Default: text/regex search across symbols, strings, comments, and disassembly.
    rx = _regex(query)
    for sym in bv.get_symbols():
        if rx.search(sym.name):
            add_hit(sym.address, _func_name(sym.address) or _seg_name_at(bv, sym.address), sym.name)
            if len(hits) >= limit:
                return hits

    for s in _strings():
        val = s.value
        if rx.search(val):
            add_hit(s.start, _seg_name_at(bv, s.start), json.dumps(val[:120], ensure_ascii=False))
            if len(hits) >= limit:
                return hits

    for ea, cmt in getattr(bv, "address_comments", {}).items():
        if cmt and rx.search(cmt):
            add_hit(ea, _func_name(ea) or _seg_name_at(bv, ea), f"; {cmt}")
            if len(hits) >= limit:
                return hits

    for f in _funcs():
        if rx.search(f.name):
            add_hit(f.start, f.name, _prototype(f))
            if len(hits) >= limit:
                return hits
        for ea, cmt in f.comments.items():
            if cmt and rx.search(cmt):
                add_hit(ea, f.name, f"; {cmt}")
                if len(hits) >= limit:
                    return hits
        for block in _blocks(f):
            ea = block.start
            for tokens, length in block:
                text = "".join(str(t.text) for t in tokens).strip()
                if rx.search(text):
                    add_hit(ea, f.name, text)
                    if len(hits) >= limit:
                        return hits
                ea += length

    return hits


def _rpc_patched_bytes(params):
    bv = _bv()
    out = {}

    orig = _original_contents(bv)
    raw = bv.file.raw
    if orig is not None and raw is not None:
        cur = raw.read(0, raw.length)
        n = min(len(orig), len(cur))
        if cur[:n] != orig[:n]:
            for seg in sorted(bv.segments, key=lambda s: s.start):
                if seg.data_length <= 0:
                    continue
                fo = seg.data_offset
                fl = min(seg.data_length, max(0, n - fo))
                if fl <= 0:
                    continue
                if cur[fo : fo + fl] != orig[fo : fo + fl]:
                    for i in range(fl):
                        if cur[fo + i] != orig[fo + i]:
                            ea = seg.start + i
                            out[ea] = (orig[fo + i], cur[fo + i])

    for ea, orig_b in _SESSION_PATCHES.items():
        cur_bytes = bv.read(ea, 1)
        if cur_bytes and cur_bytes[0] != orig_b:
            out.setdefault(ea, (orig_b, cur_bytes[0]))

    return [
        {"ea": int(ea), "original": int(o), "patched": int(p)}
        for ea, (o, p) in sorted(out.items())
    ]


# ---------------------------------------------------------------------------
# Names, Problems, Type Libraries, Signatures, Stack Frame, Xref Tree,
# Navigation Search, Expression Evaluator, Assembler, Export RPCs
# ---------------------------------------------------------------------------


def _classify_symbol_kind(bv, sym):
    if sym.type in _IMPORT_TYPES:
        return "import"
    if sym.type in (SymbolType.FunctionSymbol, SymbolType.LibraryFunctionSymbol):
        return "func"
    if sym.type == SymbolType.DataSymbol:
        return "export" if sym.binding in _EXPORTED else "data"
    local_lbl = getattr(SymbolType, "LocalLabelSymbol", None)
    if local_lbl is not None and sym.type == local_lbl:
        return "label"
    if bv.get_function_at(sym.address) is not None:
        return "func"
    return "data"


def _collect_names(bv):
    seen = set()
    entries = []
    for sym in bv.get_symbols():
        ea = int(sym.address)
        name = sym.name or ""
        if not name:
            continue
        key = (ea, name)
        if key in seen:
            continue
        seen.add(key)
        kind = _classify_symbol_kind(bv, sym)
        is_public = sym.binding in _EXPORTED
        is_user = not bool(getattr(sym, "auto", True))
        entries.append((ea, name, kind, is_user, is_public))

    # Ensure functions without explicit symbols are still listed.
    sym_eas = {ea for ea, _, _, _, _ in entries}
    for f in bv.functions:
        ea = int(f.start)
        if ea not in sym_eas:
            entries.append((ea, f.name, "func", not bool(getattr(f, "auto", True)), False))
    return entries


def _rpc_list_names(params):
    wait_analysis()
    bv = _bv()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    rx = _regex(params.get("filter"))
    sort_key = (params.get("sort") or "address").lower()

    matched = []
    for ea, name, kind, is_user, is_public in _collect_names(bv):
        if rx is not None:
            if not rx.search(name):
                dem = _demangled_at(bv, ea, name)
                if not (dem and rx.search(dem)):
                    continue
        matched.append((ea, name, kind, is_user, is_public))
    total = len(matched)

    if sort_key == "name":
        matched.sort(key=lambda t: (t[1].lower(), t[0]))
    elif sort_key == "xrefs_desc":
        matched.sort(key=lambda t: (-_xref_count(bv, t[0]), t[0]))
    elif sort_key == "size_desc":
        def _item_size(ea):
            f = bv.get_function_at(ea)
            if f is not None:
                return int(f.total_bytes)
            dv = bv.get_data_var_at(ea)
            if dv is not None and dv.type is not None:
                return int(dv.type.width or 0)
            return 0
        matched.sort(key=lambda t: (-_item_size(t[0]), t[0]))
    else:
        matched.sort(key=lambda t: (t[0], t[1].lower()))

    items = []
    for ea, name, kind, is_user, is_public in matched[offset : offset + limit]:
        entry = {
            "ea": ea,
            "name": name,
            "seg": _seg_name_at(bv, ea),
            "kind": kind,
            "is_user": is_user,
            "is_public": is_public,
        }
        dem = _demangled_at(bv, ea, name)
        if dem:
            entry["demangled"] = dem
        items.append(entry)
    return {"total": total, "offset": offset, "items": items}


def _collect_problems(bv):
    problems = []
    seen = set()

    def add(ea, kind, desc):
        key = (int(ea), kind)
        if key in seen:
            return
        seen.add(key)
        problems.append(
            {
                "ea": int(ea),
                "kind": kind,
                "description": desc,
                "seg": _seg_name_at(bv, ea),
            }
        )

    for f in bv.functions:
        if getattr(f, "analysis_skipped", False):
            reason = getattr(getattr(f, "analysis_skip_reason", None), "name", "AnalysisSkipped")
            add(f.start, "SKIPPED", f"Analysis skipped for {f.name}: {reason}")
        if getattr(f, "too_large", False):
            add(f.start, "TOO_LARGE", f"Function {f.name} exceeds analysis size threshold")
        for br_ea in getattr(f, "unresolved_indirect_branches", None) or ():
            if isinstance(br_ea, tuple):  # Binary Ninja 5.1+ yields (arch, addr)
                br_ea = br_ea[-1]
            add(int(br_ea), "JUMP", f"Unresolved indirect branch in {f.name}")
        if getattr(f, "has_undetermined_outgoing_edges", False):
            add(f.start, "FLOW", f"Undetermined outgoing control flow in {f.name}")

    problems.sort(key=lambda p: (p["ea"], p["kind"]))
    return problems


def _rpc_list_problems(params):
    wait_analysis()
    bv = _bv()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    all_probs = _collect_problems(bv)
    return {
        "total": len(all_probs),
        "offset": offset,
        "items": all_probs[offset : offset + limit],
    }


def _type_lib_count(tl):
    try:
        nt = len(getattr(tl, "named_types", {}) or {})
        no = len(getattr(tl, "named_objects", {}) or {})
        return int(nt + no)
    except Exception:
        return 0


def _rpc_list_type_libs(params):
    wait_analysis()
    bv = _bv()
    by_name = {}
    loaded_names = set()

    for tl in getattr(bv, "type_libraries", None) or ():
        name = str(getattr(tl, "name", "") or "")
        if not name:
            continue
        loaded_names.add(name)
        alt = getattr(tl, "alternate_names", None) or ()
        desc = ", ".join(str(a) for a in alt) if alt else (str(getattr(tl, "guid", "") or ""))
        by_name[name] = {
            "name": name,
            "description": desc,
            "loaded": True,
            "types_count": _type_lib_count(tl),
        }

    plat = getattr(bv, "platform", None)
    if plat is not None:
        for tl in getattr(plat, "type_libraries", None) or ():
            name = str(getattr(tl, "name", "") or "")
            if not name or name in by_name:
                continue
            alt = getattr(tl, "alternate_names", None) or ()
            desc = ", ".join(str(a) for a in alt) if alt else (str(getattr(tl, "guid", "") or ""))
            by_name[name] = {
                "name": name,
                "description": desc,
                "loaded": name in loaded_names,
                "types_count": _type_lib_count(tl),
            }

    return [by_name[k] for k in sorted(by_name.keys(), key=str.lower)]


def _rpc_list_signatures(params):
    wait_analysis()
    _bv()
    return []


def _rpc_get_stack_frame(params):
    wait_analysis()
    bv = _bv()
    f = func(params["func_ea"])
    param_keys = {(v.source_type, v.storage, v.index) for v in f.parameter_vars}
    addr_size = int(bv.address_size or 8)

    layout = sorted(getattr(f, "stack_layout", None) or (), key=lambda sv: int(sv.storage))
    vars_out = []
    for sv in layout:
        off = int(sv.storage)
        ty = sv.type
        size = int(getattr(ty, "width", 0) or 0) or addr_size
        key = (sv.source_type, sv.storage, sv.index)
        vname = sv.name or f"var_{abs(off):x}"
        is_special = vname.startswith("__saved") or vname.startswith("__return") or (off == 0 and key not in param_keys)
        is_arg = (key in param_keys or off > 0) and not is_special
        item = {
            "offset": off,
            "size": size,
            "name": vname,
            "ty": str(ty) if ty is not None else "",
            "is_arg": is_arg,
            "is_special": is_special,
        }
        cmt = _get_lvar_comment(bv, f.start, vname)
        if cmt:
            item["comment"] = cmt
        vars_out.append(item)

    neg_offsets = [v["offset"] for v in vars_out if v["offset"] < 0]
    lvars_size = abs(min(neg_offsets)) if neg_offsets else 0
    saved_regs_size = sum(v["size"] for v in vars_out if v["is_special"])
    arg_ends = [v["offset"] + v["size"] for v in vars_out if v["offset"] >= 0 and v["is_arg"]]
    args_size = max(arg_ends) if arg_ends else 0
    frame_size = lvars_size + saved_regs_size + args_size

    return {
        "func_ea": int(f.start),
        "func_name": f.name,
        "frame_size": int(frame_size),
        "lvars_size": int(lvars_size),
        "saved_regs_size": int(saved_regs_size),
        "args_size": int(args_size),
        "vars": vars_out,
    }


def _rpc_xref_tree(params):
    wait_analysis()
    bv = _bv()
    root_ea = resolve(params["ea"])
    direction = (params.get("dir") or "to").lower()
    max_depth = max(1, min(6, int(params.get("depth") or 2)))
    max_nodes = 500
    max_children = 64
    node_count = 0

    def neighbors(ea):
        out = []
        seen = set()
        if direction in ("to", "both"):
            for ref in _code_refs(bv, ea):
                f = ref.function
                kind = "call" if (f is not None and _is_call(f, ref.address, ref.arch)) else "jump"
                target = int(f.start) if f is not None else int(ref.address)
                key = (target, kind)
                if key not in seen:
                    seen.add(key)
                    out.append(key)
            for source in bv.get_data_refs(ea):
                owner = _function_containing(source)
                target = int(owner.start) if owner is not None else int(source)
                key = (target, "data")
                if key not in seen:
                    seen.add(key)
                    out.append(key)
        if direction in ("from", "both"):
            f = bv.get_function_at(ea)
            if f is not None:
                for target_ea in f.callee_addresses:
                    if bv.is_valid_offset(target_ea):
                        t = int(_callee_address(bv, target_ea))
                        key = (t, "call")
                        if key not in seen:
                            seen.add(key)
                            out.append(key)
                for src, owner, arch in ((s, f, a) for s, a in _instructions(f)):
                    for target in bv.get_data_refs_from(src):
                        key = (int(target), "data")
                        if key not in seen:
                            seen.add(key)
                            out.append(key)
            else:
                owner = _function_containing(ea)
                arch = owner.arch if owner is not None else bv.arch
                if owner is not None:
                    targets = bv.get_code_refs_from(ea, owner, arch)
                    ckind = "call" if (targets and _is_call(owner, ea, arch)) else "jump"
                    for target in targets:
                        key = (int(target), ckind)
                        if key not in seen:
                            seen.add(key)
                            out.append(key)
                for target in bv.get_data_refs_from(ea):
                    key = (int(target), "data")
                    if key not in seen:
                        seen.add(key)
                        out.append(key)
        return out

    def build(ea, kind, depth, ancestors):
        nonlocal node_count
        node_count += 1
        nbrs = neighbors(ea)
        if depth >= max_depth:
            return {
                "ea": int(ea),
                "name": name_of(ea),
                "kind": kind,
                "depth": int(depth),
                "children": [],
                "truncated": bool(nbrs),
            }
        children = []
        truncated = False
        for target_ea, edge_kind in nbrs:
            if len(children) >= max_children or node_count >= max_nodes:
                truncated = True
                break
            if target_ea in ancestors:
                children.append(
                    {
                        "ea": int(target_ea),
                        "name": name_of(target_ea),
                        "kind": edge_kind,
                        "depth": int(depth + 1),
                        "children": [],
                        "truncated": True,
                    }
                )
                continue
            children.append(build(target_ea, edge_kind, depth + 1, ancestors | {target_ea}))
        return {
            "ea": int(ea),
            "name": name_of(ea),
            "kind": kind,
            "depth": int(depth),
            "children": children,
            "truncated": truncated,
        }

    return build(int(root_ea), "root", 0, {int(root_ea)})


def _pick_adjacent(sorted_eas, cur_ea, backward):
    if not sorted_eas:
        return None
    if backward:
        idx = bisect.bisect_left(sorted_eas, cur_ea) - 1
        return int(sorted_eas[idx]) if idx >= 0 else None
    idx = bisect.bisect_right(sorted_eas, cur_ea)
    return int(sorted_eas[idx]) if idx < len(sorted_eas) else None


def _rpc_find_next(params):
    wait_analysis()
    bv = _bv()
    cur_ea = resolve(params["ea"]) if isinstance(params.get("ea"), str) else int(params["ea"])
    kind = (params.get("kind") or "code").lower()
    backward = bool(params.get("backward"))

    lin = _linear_index()

    if kind == "code":
        # Check instructions in the current block first for tight stepping, then jump to adjacent block.
        block_entries = [e for e in lin.entries if e[2] == "block"]
        starts = [e[3] for e in block_entries]
        pos = bisect.bisect_right(starts, cur_ea) - 1
        if 0 <= pos < len(block_entries):
            _, _, _, s_ea, e_ea, _, payload = block_entries[pos]
            if s_ea <= cur_ea < e_ea:
                _, blk = payload
                inst_eas = []
                iea = blk.start
                for _, ilen in blk:
                    inst_eas.append(int(iea))
                    iea += ilen
                hit = _pick_adjacent(inst_eas, cur_ea, backward)
                if hit is not None:
                    return hit
        if backward:
            idx = bisect.bisect_left(starts, cur_ea) - 1
            if 0 <= idx < len(block_entries):
                _, blk = block_entries[idx][6]
                last_ea = blk.start
                iea = blk.start
                for _, ilen in blk:
                    last_ea = iea
                    iea += ilen
                return int(last_ea)
            return None
        return _pick_adjacent(starts, cur_ea, False)

    if kind == "data":
        cands = sorted({int(ea) for ea in bv.data_vars.keys()} | {int(s.start) for s in _strings()})
        return _pick_adjacent(cands, cur_ea, backward)

    if kind == "explored":
        cands = sorted(
            {int(e[3]) for e in lin.entries if e[2] in ("block", "data", "string")}
            | {int(ea) for ea in bv.data_vars.keys()}
        )
        return _pick_adjacent(cands, cur_ea, backward)

    if kind == "unexplored":
        cands = sorted(int(e[3]) for e in lin.entries if e[2] == "folded")
        return _pick_adjacent(cands, cur_ea, backward)

    if kind == "not_function":
        # Executable unexplored runs or code outside functions.
        cands = []
        for e in lin.entries:
            if e[2] == "folded":
                seg = bv.get_segment_at(e[3])
                if seg is not None and seg.executable:
                    cands.append(int(e[3]))
        return _pick_adjacent(sorted(set(cands)), cur_ea, backward)

    if kind == "error":
        cands = sorted({int(p["ea"]) for p in _collect_problems(bv)})
        return _pick_adjacent(cands, cur_ea, backward)

    if kind == "suspicious":
        cands = {int(p["ea"]) for p in _collect_problems(bv)}
        cands.update(int(ea) for ea in _patched_ea_set(bv))
        return _pick_adjacent(sorted(cands), cur_ea, backward)

    return None


def _reg_family(arch, reg_name):
    """Return lowercase set of register aliases (self + full-width parent + sub-registers)."""
    low = reg_name.strip().lower()
    fam = {low}
    if arch is None or not hasattr(arch, "regs"):
        return fam
    canon = None
    for rname in arch.regs:
        if rname.lower() == low:
            canon = rname
            break
    if canon is None:
        return fam
    info = arch.regs.get(canon)
    full = getattr(info, "full_width_reg", None) or canon
    fam.add(full.lower())
    for rname, rinfo in arch.regs.items():
        if getattr(rinfo, "full_width_reg", None) == full:
            fam.add(rname.lower())
    return fam


def _il_collect_reg_names(expr, out):
    if expr is None:
        return
    reg_cls = getattr(binaryninja, "ILRegister", None)
    if reg_cls is not None and isinstance(expr, reg_cls):
        out.add(str(expr.name).lower())
        return
    if hasattr(expr, "name") and type(expr).__name__.endswith("Register"):
        out.add(str(expr.name).lower())
        return
    ops = getattr(expr, "operands", None)
    if ops:
        for op in ops:
            if isinstance(op, (list, tuple)):
                for item in op:
                    _il_collect_reg_names(item, out)
            else:
                _il_collect_reg_names(op, out)


def _rpc_find_reg_access(params):
    wait_analysis()
    bv = _bv()
    cur_ea = resolve(params["ea"]) if isinstance(params.get("ea"), str) else int(params["ea"])
    reg = (params.get("reg") or "").strip().lower()
    if not reg:
        return None
    find_def = bool(params.get("find_def"))
    backward = bool(params.get("backward"))

    f = _function_containing(cur_ea)
    if f is None:
        return None
    arch = f.arch or bv.arch
    family = _reg_family(arch, reg)

    matches = set()
    try:
        llil = f.llil
        if llil is not None:
            for blk in llil:
                for il in blk:
                    iea = int(il.address)
                    opname = getattr(getattr(il, "operation", None), "name", "")
                    if find_def:
                        if opname in ("LLIL_SET_REG", "LLIL_SET_REG_SPLIT", "LLIL_SET_REG_STACK_REL"):
                            dest_regs = set()
                            _il_collect_reg_names(getattr(il, "dest", None), dest_regs)
                            if getattr(il, "hi", None) is not None:
                                _il_collect_reg_names(il.hi, dest_regs)
                            if getattr(il, "lo", None) is not None:
                                _il_collect_reg_names(il.lo, dest_regs)
                            if dest_regs & family:
                                matches.add(iea)
                    else:
                        if opname in ("LLIL_SET_REG", "LLIL_SET_REG_SPLIT"):
                            src_regs = set()
                            _il_collect_reg_names(getattr(il, "src", None), src_regs)
                            if src_regs & family:
                                matches.add(iea)
                        else:
                            used_regs = set()
                            _il_collect_reg_names(il, used_regs)
                            if used_regs & family:
                                matches.add(iea)
    except Exception:
        pass

    if not matches:
        # Fallback: scan disassembly tokens by operand position (op 0 = def, op >= 1 = use).
        for blk in _blocks(f):
            iea = blk.start
            for raw_tokens, ilen in blk:
                toks = _convert_tokens(bv, raw_tokens, track_operands=True)
                for tok in toks:
                    if tok["kind"] == "register" and tok["text"].strip().lower() in family:
                        opi = tok.get("op_index", 0)
                        if (find_def and opi == 0) or (not find_def and opi >= 1):
                            matches.add(int(iea))
                            break
                iea += ilen

    return _pick_adjacent(sorted(matches), cur_ea, backward)


def _format_symbol_offset(bv, uval):
    if not bv.is_valid_offset(uval):
        return None
    exact = _name_at(uval)
    if exact:
        return exact
    f = _function_containing(uval)
    if f is not None:
        if f.start == uval:
            return f.name
        return f"{f.name}+0x{uval - f.start:x}"
    return None


def _rpc_eval_expr(params):
    bv = _bv()
    raw_expr = (params.get("expr") or "").strip()
    cur_ea = params.get("ea")
    if isinstance(cur_ea, str):
        try:
            cur_ea = resolve(cur_ea)
        except Exception:
            cur_ea = int(bv.entry_point or bv.start)
    elif cur_ea is None:
        cur_ea = int(bv.entry_point or bv.start)
    else:
        cur_ea = int(cur_ea)

    if not raw_expr:
        return {
            "expr": raw_expr,
            "ok": False,
            "hex": "",
            "dec": "",
            "bin": "",
            "oct": "",
            "ascii": "",
            "error": "empty expression",
        }

    # Replace IDA's `$` current-EA token outside quotes with `here`.
    normalized = re.sub(r"(?<![A-Za-z0-9_])\$(?![A-Za-z0-9_])", "here", raw_expr)
    endian_fmt = ">" if bv.endianness == Endianness.BigEndian else "<"

    def _read_u(addr, sz, fmt_ch):
        data = bv.read(int(addr), sz)
        if len(data) < sz:
            raise ValueError(f"cannot read {sz} byte(s) at 0x{int(addr):x}")
        return struct.unpack(endian_fmt + fmt_ch, data)[0]

    def _to_signed(v, bits):
        mask = (1 << bits) - 1
        v &= mask
        return v - (1 << bits) if v >= (1 << (bits - 1)) else v

    safe_funcs = {
        "abs": abs,
        "min": min,
        "max": max,
        "u8": lambda v: int(v) & 0xFF,
        "u16": lambda v: int(v) & 0xFFFF,
        "u32": lambda v: int(v) & 0xFFFFFFFF,
        "u64": lambda v: int(v) & 0xFFFFFFFFFFFFFFFF,
        "s8": lambda v: _to_signed(int(v), 8),
        "s16": lambda v: _to_signed(int(v), 16),
        "s32": lambda v: _to_signed(int(v), 32),
        "s64": lambda v: _to_signed(int(v), 64),
        "bswap16": lambda v: int.from_bytes((int(v) & 0xFFFF).to_bytes(2, "little"), "big"),
        "bswap32": lambda v: int.from_bytes((int(v) & 0xFFFFFFFF).to_bytes(4, "little"), "big"),
        "bswap64": lambda v: int.from_bytes((int(v) & 0xFFFFFFFFFFFFFFFF).to_bytes(8, "little"), "big"),
        "byte": lambda a: _read_u(a, 1, "B"),
        "word": lambda a: _read_u(a, 2, "H"),
        "dword": lambda a: _read_u(a, 4, "I"),
        "qword": lambda a: _read_u(a, 8, "Q"),
        "read8": lambda a: _read_u(a, 1, "B"),
        "read16": lambda a: _read_u(a, 2, "H"),
        "read32": lambda a: _read_u(a, 4, "I"),
        "read64": lambda a: _read_u(a, 8, "Q"),
    }

    def eval_node(node):
        if isinstance(node, ast.Expression):
            return eval_node(node.body)
        if isinstance(node, ast.Constant):
            if isinstance(node.value, bool):
                return int(node.value)
            if isinstance(node.value, (int, float)):
                return int(node.value)
            if isinstance(node.value, str):
                raw = node.value.encode("latin1", errors="replace")
                return int.from_bytes(raw[:8], "little") if raw else 0
            raise ValueError(f"unsupported constant: {node.value!r}")
        if isinstance(node, ast.Name):
            low = node.id.lower()
            if low in ("here", "ea", "pc"):
                return int(cur_ea)
            if low in ("base", "imagebase"):
                return int(bv.start)
            for candidate in (node.id, "_" + node.id):
                addr = _symbol_address(bv, candidate)
                if addr is not None:
                    return int(addr)
            raise LookupError(f"unknown symbol: {node.id}")
        if isinstance(node, ast.UnaryOp):
            operand = eval_node(node.operand)
            if isinstance(node.op, ast.UAdd):
                return +operand
            if isinstance(node.op, ast.USub):
                return -operand
            if isinstance(node.op, ast.Invert):
                return ~operand
            raise ValueError(f"unsupported unary operator: {type(node.op).__name__}")
        if isinstance(node, ast.BinOp):
            left = eval_node(node.left)
            right = eval_node(node.right)
            op = node.op
            if isinstance(op, ast.Add):
                return left + right
            if isinstance(op, ast.Sub):
                return left - right
            if isinstance(op, ast.Mult):
                return left * right
            if isinstance(op, (ast.Div, ast.FloorDiv)):
                if right == 0:
                    raise ZeroDivisionError("division by zero")
                return left // right
            if isinstance(op, ast.Mod):
                if right == 0:
                    raise ZeroDivisionError("modulo by zero")
                return left % right
            if isinstance(op, ast.LShift):
                if right < 0 or right > 128:
                    raise ValueError("shift count out of range")
                return left << right
            if isinstance(op, ast.RShift):
                if right < 0 or right > 128:
                    raise ValueError("shift count out of range")
                return left >> right
            if isinstance(op, ast.BitAnd):
                return left & right
            if isinstance(op, ast.BitOr):
                return left | right
            if isinstance(op, ast.BitXor):
                return left ^ right
            if isinstance(op, ast.Pow):
                if right < 0 or right > 64:
                    raise ValueError("exponent out of range")
                return int(left**right)
            raise ValueError(f"unsupported operator: {type(op).__name__}")
        if isinstance(node, ast.Call):
            if not isinstance(node.func, ast.Name) or node.keywords:
                raise ValueError("only simple built-in helper calls are allowed")
            fn = safe_funcs.get(node.func.id.lower())
            if fn is None:
                raise ValueError(f"unknown function: {node.func.id}")
            args = [eval_node(a) for a in node.args]
            return int(fn(*args))
        raise ValueError(f"unsupported expression syntax: {type(node).__name__}")

    try:
        tree = ast.parse(normalized, mode="eval")
        val = int(eval_node(tree))
    except Exception as e:
        return {
            "expr": raw_expr,
            "ok": False,
            "hex": "",
            "dec": "",
            "bin": "",
            "oct": "",
            "ascii": "",
            "error": str(e),
        }

    uval = val & 0xFFFFFFFFFFFFFFFF
    sval = uval - (1 << 64) if uval >= (1 << 63) else uval
    nbytes = max(1, (uval.bit_length() + 7) // 8)
    raw_bytes = uval.to_bytes(nbytes, "little")
    ascii_str = "".join(chr(b) if 0x20 <= b < 0x7F else "." for b in raw_bytes)
    sym = _format_symbol_offset(bv, uval)

    out = {
        "expr": raw_expr,
        "ok": True,
        "value": uval,
        "signed": sval,
        "hex": f"0x{uval:x}",
        "dec": str(uval),
        "bin": f"0b{uval:b}",
        "oct": f"0o{uval:o}",
        "ascii": ascii_str,
    }
    if sym:
        out["symbol"] = sym
    return out


def _rpc_assemble(params):
    bv = _bv()
    ea = resolve(params["ea"]) if isinstance(params.get("ea"), str) else int(params["ea"])
    text = (params.get("text") or "").strip()
    do_patch = bool(params.get("patch"))

    if not text:
        return {"ok": False, "ea": int(ea), "bytes": [], "hex": "", "error": "empty assembly text"}

    owner = _function_containing(ea)
    arch = (owner.arch if owner is not None else None) or bv.arch
    if arch is None:
        return {"ok": False, "ea": int(ea), "bytes": [], "hex": "", "error": "no architecture available for assembly"}

    try:
        encoded = arch.assemble(text, ea)
    except Exception as e:
        return {"ok": False, "ea": int(ea), "bytes": [], "hex": "", "error": str(e)}

    if not encoded:
        return {"ok": False, "ea": int(ea), "bytes": [], "hex": "", "error": f"assembly produced no bytes for {text!r}"}

    raw = bytes(encoded)
    if do_patch:
        def apply_patch():
            before = bv.read(ea, len(raw))
            if len(before) < len(raw):
                raise ValueError(f"cannot read {len(raw)} byte(s) at {_hex(ea)}")
            for i, orig_b in enumerate(before):
                _SESSION_PATCHES.setdefault(ea + i, orig_b)
            written = bv.write(ea, raw)
            if written != len(raw):
                raise ValueError(f"only patched {written}/{len(raw)} byte(s) at {_hex(ea)}")
            _wait_analysis(bv)
            _invalidate_linear()

        try:
            wait_analysis()
            _in_undo_span(apply_patch)
        except Exception as e:
            return {
                "ok": False,
                "ea": int(ea),
                "bytes": list(raw),
                "hex": " ".join(f"{b:02x}" for b in raw),
                "error": f"assembled but patch failed: {e}",
            }

    return {
        "ok": True,
        "ea": int(ea),
        "bytes": list(raw),
        "hex": " ".join(f"{b:02x}" for b in raw),
    }


def _rpc_export_file(params):
    wait_analysis()
    bv = _bv()
    kind = (params.get("kind") or "asm").lower()
    path = (params.get("path") or "").strip()
    func_ea = params.get("func_ea")

    if not path:
        return {"ok": False, "path": "", "bytes_written": 0, "message": "empty destination path"}

    try:
        parent = os.path.dirname(os.path.abspath(path))
        if parent:
            os.makedirs(parent, exist_ok=True)

        if kind == "patched_exe":
            raw = bv.file.raw
            if raw is not None:
                data = raw.read(0, raw.length)
                with open(path, "wb") as fp:
                    fp.write(data)
                written = len(data)
            elif bv.save(path):
                written = os.path.getsize(path)
            else:
                return {"ok": False, "path": path, "bytes_written": 0, "message": "failed to write patched binary"}
            return {
                "ok": True,
                "path": path,
                "bytes_written": int(written),
                "message": f"Exported patched binary ({written} bytes)",
            }

        target_funcs = [func(func_ea)] if func_ea is not None else _funcs()

        if kind in ("asm", "lst"):
            out_lines = [f"; Generated by Tern (Binary Ninja) for {_module()}"]
            for f in target_funcs:
                out_lines.append("")
                out_lines.append(f"; === {f.name} @ 0x{f.start:x}..0x{_func_end(f):x} ===")
                out_lines.append(f"{f.name}:")
                for blk in _blocks(f):
                    if blk.start != f.start:
                        lbl = _name_at(blk.start) or f"loc_{blk.start:x}"
                        out_lines.append(f"{lbl}:")
                    if kind == "lst":
                        ea = blk.start
                        for tokens, ilen in blk:
                            raw_b = bv.read(ea, ilen)
                            hex_b = " ".join(f"{b:02x}" for b in raw_b)
                            text = "".join(str(t.text) for t in tokens).rstrip()
                            cmt = f.get_comment_at(ea) or bv.get_comment_at(ea) or ""
                            suffix = f"  ; {cmt}" if cmt else ""
                            out_lines.append(f"0x{ea:016x}  {hex_b:<24}  {text}{suffix}")
                            ea += ilen
                    else:
                        for dline in blk.get_disassembly_text():
                            cmt = f.get_comment_at(dline.address) or ""
                            text = str(dline).rstrip()
                            suffix = f"  ; {cmt}" if cmt and cmt not in text else ""
                            out_lines.append(f"    {text}{suffix}")
            content = "\n".join(out_lines) + "\n"
            encoded = content.encode("utf-8")
            with open(path, "wb") as fp:
                fp.write(encoded)
            return {
                "ok": True,
                "path": path,
                "bytes_written": len(encoded),
                "message": f"Exported {len(target_funcs)} function(s) as {kind.upper()}",
            }

        if kind == "c":
            chunks = [f"// Generated by Tern (Binary Ninja) for {_module()}"]
            for f in target_funcs:
                chunks.append(pseudocode(f.start))
            content = "\n\n".join(chunks) + "\n"
            encoded = content.encode("utf-8")
            with open(path, "wb") as fp:
                fp.write(encoded)
            return {
                "ok": True,
                "path": path,
                "bytes_written": len(encoded),
                "message": f"Exported {len(target_funcs)} decompiled function(s)",
            }

        if kind == "header":
            guard = re.sub(r"[^A-Za-z0-9_]", "_", os.path.basename(path)).upper() or "TERN_TYPES_H"
            out_lines = [
                f"// Generated by Tern (Binary Ninja) for {_module()}",
                f"#ifndef {guard}",
                f"#define {guard}",
                "",
                "#include <stdint.h>",
                "#include <stdbool.h>",
                "",
            ]
            for qname, ty in sorted(bv.types.items(), key=lambda pair: str(pair[0]).lower()):
                out_lines.append(_format_type_c_decl(bv, str(qname), ty))
                out_lines.append("")
            out_lines.append("// Function prototypes")
            for f in target_funcs:
                out_lines.append(f"{_prototype(f)};")
            out_lines.extend(["", f"#endif // {guard}", ""])
            content = "\n".join(out_lines)
            encoded = content.encode("utf-8")
            with open(path, "wb") as fp:
                fp.write(encoded)
            return {
                "ok": True,
                "path": path,
                "bytes_written": len(encoded),
                "message": f"Exported {len(bv.types)} type(s) and {len(target_funcs)} prototype(s)",
            }

        if kind == "map":
            out_lines = [f"# Symbol Map for {_module()}", "", "# Segments"]
            for seg in _segments_list():
                out_lines.append(
                    f"0x{seg['start_ea']:016x}..0x{seg['end_ea']:016x}  {seg['perm']}  {seg['class']:<6}  {seg['name']}"
                )
            out_lines.extend(["", "# Symbols"])
            for ea, name, skind, _, _ in sorted(_collect_names(bv), key=lambda t: (t[0], t[1].lower())):
                out_lines.append(f"0x{ea:016x}  {skind:<6}  {_seg_name_at(bv, ea):<12}  {name}")
            content = "\n".join(out_lines) + "\n"
            encoded = content.encode("utf-8")
            with open(path, "wb") as fp:
                fp.write(encoded)
            return {
                "ok": True,
                "path": path,
                "bytes_written": len(encoded),
                "message": f"Exported symbol map to {os.path.basename(path)}",
            }

        return {"ok": False, "path": path, "bytes_written": 0, "message": f"unsupported export kind: {kind}"}
    except Exception as e:
        return {"ok": False, "path": path, "bytes_written": 0, "message": str(e)}


# ---------------------------------------------------------------------------
# Undo-wrapped Mutation RPCs (returning MutationResult)
# ---------------------------------------------------------------------------


def _in_undo_span(body):
    bv = _bv()
    span = None
    try:
        transport.hold()
        span = bv.begin_undo_actions()
        transport.release()
        result = body()
        transport.finish()
        bv.commit_undo_actions(span)
        return result
    except BaseException:
        try:
            transport.finish()
        except KeyboardInterrupt:
            pass
        if span is not None:
            bv.revert_undo_actions(span)
        raise


def _mutation(apply):
    def handler(params):
        wait_analysis()
        return _in_undo_span(lambda: apply(params))

    return handler


def _mut_rename(params):
    ea = resolve(params["target"])
    new_name = params["name"]
    res = rename(ea, new_name)
    return {
        "ea": int(ea),
        "summary": f"Renamed {res['old'] or _hex(ea)} to {res['new']}",
        "invalidated": ["disasm", "cfg", "pseudo", "functions", "tables"],
    }


def _mut_rename_lvar(params):
    bv = _bv()
    f = func(params["func_ea"])
    old_name = params["old_name"]
    new_name = params["new_name"]
    target_var = None
    for v in list(f.parameter_vars) + list(getattr(f, "vars", ())):
        if v.name == old_name:
            target_var = v
            break
    if target_var is None:
        raise LookupError(f"local variable {old_name!r} not found in {f.name}")
    f.create_user_var(target_var, target_var.type, new_name)
    _wait_analysis(bv)
    return {
        "ea": int(f.start),
        "summary": f"Renamed variable {old_name} to {new_name} in {f.name}",
        "invalidated": ["pseudo", "disasm"],
    }


def _mut_comment(params):
    ea = resolve(params["ea"]) if isinstance(params.get("ea"), str) else int(params["ea"])
    text = params.get("text") or ""
    kind = (params.get("kind") or "").lower()
    if kind in ("anterior", "posterior"):
        _set_extra_comment(_bv(), ea, kind, text)
        action = "Set" if text else "Cleared"
        return {
            "ea": int(ea),
            "summary": f"{action} {kind} comment at {_hex(ea)}",
            "invalidated": ["disasm", "cfg", "pseudo"],
        }
    comment(ea, text, repeatable=bool(params.get("repeatable")))
    action = "Set" if text else "Cleared"
    return {
        "ea": int(ea),
        "summary": f"{action} comment at {_hex(ea)}",
        "invalidated": ["disasm", "cfg", "pseudo"],
    }


def _mut_set_type(params):
    ea = resolve(params["target"])
    res = set_type(ea, params["decl"])
    return {
        "ea": int(ea),
        "summary": f"Applied type {res['type']} at {_hex(ea)}",
        "invalidated": ["disasm", "cfg", "pseudo", "functions", "types"],
    }


def _mut_upsert_type(params):
    bv = _bv()
    decl = (params.get("decl") or "").strip()
    if not decl:
        raise ValueError("empty type declaration")
    defined = []
    parsed = bv.parse_types_from_string(decl)
    for tname, ty in parsed.types.items():
        bv.define_user_type(tname, ty)
        defined.append(str(tname))
    if not defined:
        ty, tname = bv.parse_type_string(decl.rstrip(";"))
        if not tname:
            raise ValueError("type declaration must include a type name")
        bv.define_user_type(tname, ty)
        defined.append(str(tname))
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": None,
        "summary": f"Defined type(s): {', '.join(defined)}",
        "invalidated": ["types", "disasm", "pseudo"],
    }


def _mut_delete_type(params):
    bv = _bv()
    name = params["name"]
    if bv.get_type_by_name(name) is None and name not in bv.types:
        raise LookupError(f"unknown type: {name}")
    bv.undefine_user_type(name)
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": None,
        "summary": f"Deleted type {name}",
        "invalidated": ["types", "disasm", "pseudo"],
    }


def _mut_make_code(params):
    bv = _bv()
    ea = resolve(params["ea"])
    if bv.get_data_var_at(ea) is not None:
        bv.undefine_user_data_var(ea)
    if _function_containing(ea) is None:
        bv.create_user_function(ea)
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": int(ea),
        "summary": f"Defined code at {_hex(ea)}",
        "invalidated": ["disasm", "cfg", "functions", "nav_band"],
    }


def _mut_make_data(params):
    bv = _bv()
    ea = resolve(params["ea"])
    size = int(params.get("size") or 1)
    if size in (1, 2, 4, 8):
        ty = Type.int(size, False)
    else:
        ty = Type.array(Type.int(1, False), max(1, size))
    if bv.define_user_data_var(ea, ty) is None:
        raise ValueError(f"cannot define {size}-byte data at {_hex(ea)}")
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": int(ea),
        "summary": f"Defined {size}-byte data at {_hex(ea)}",
        "invalidated": ["disasm", "nav_band"],
    }


def _mut_make_string(params):
    bv = _bv()
    ea = resolve(params["ea"])
    buf = bv.read(ea, 4096)
    if not buf:
        raise ValueError(f"cannot read bytes at {_hex(ea)}")
    nul = buf.find(0)
    length = (nul + 1) if nul >= 0 else min(len(buf), 64)
    ty = Type.array(Type.char(), max(1, length))
    if bv.define_user_data_var(ea, ty) is None:
        raise ValueError(f"cannot define string at {_hex(ea)}")
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": int(ea),
        "summary": f"Defined {length}-byte string at {_hex(ea)}",
        "invalidated": ["disasm", "strings", "nav_band"],
    }


def _mut_make_array(params):
    bv = _bv()
    ea = resolve(params["ea"])
    count = max(1, int(params.get("count") or 1))
    dv = bv.get_data_var_at(ea)
    if dv is not None and dv.type is not None:
        if dv.type.type_class == TypeClass.ArrayTypeClass and dv.type.element_type is not None:
            elem_ty = dv.type.element_type
        else:
            elem_ty = dv.type
    else:
        elem_ty = Type.int(1, False)
    if bv.define_user_data_var(ea, Type.array(elem_ty, count)) is None:
        raise ValueError(f"cannot define array at {_hex(ea)}")
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": int(ea),
        "summary": f"Defined {elem_ty}[{count}] at {_hex(ea)}",
        "invalidated": ["disasm", "nav_band"],
    }


def _mut_undefine(params):
    bv = _bv()
    ea = resolve(params["ea"])
    f = bv.get_function_at(ea)
    if f is not None:
        bv.remove_user_function(f)
        if bv.get_function_at(ea) is not None:
            bv.remove_function(f)
    if bv.get_data_var_at(ea) is not None:
        bv.undefine_user_data_var(ea)
        if bv.get_data_var_at(ea) is not None:
            bv.undefine_data_var(ea)
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": int(ea),
        "summary": f"Undefined item at {_hex(ea)}",
        "invalidated": ["disasm", "cfg", "functions", "strings", "nav_band"],
    }


def _mut_make_function(params):
    target = params["ea"] if "ea" in params else params["target"]
    ea = resolve(target)
    res = make_function(ea)
    return {
        "ea": int(ea),
        "summary": f"Created function {res['name']} at {_hex(ea)}",
        "invalidated": ["disasm", "cfg", "functions", "nav_band"],
    }


_OPERAND_REPR_MAP = {
    "hex": IntegerDisplayType.UnsignedHexadecimalDisplayType,
    "decimal": IntegerDisplayType.SignedDecimalDisplayType,
    "char": IntegerDisplayType.CharacterConstantDisplayType,
    "binary": IntegerDisplayType.BinaryDisplayType,
    "offset": IntegerDisplayType.PointerDisplayType,
    "negate": IntegerDisplayType.SignedHexadecimalDisplayType,
    "invert": IntegerDisplayType.UnsignedHexadecimalDisplayType,
    "octal": getattr(IntegerDisplayType, "UnsignedOctalDisplayType", IntegerDisplayType.UnsignedHexadecimalDisplayType),
    "float": getattr(IntegerDisplayType, "FloatDisplayType", IntegerDisplayType.DefaultIntegerDisplayType),
    "leading_zeroes": IntegerDisplayType.UnsignedHexadecimalDisplayType,
    "clear": IntegerDisplayType.DefaultIntegerDisplayType,
}


def _find_operand_int(bv, owner, ea, op_index):
    """Locate the integer immediate value for operand `op_index` at `ea`."""
    arch = (owner.arch if owner is not None else None) or bv.arch
    if arch is None:
        return None
    raw = bv.read(ea, arch.max_instr_length)
    res = arch.get_instruction_text(raw, ea) if raw else None
    if res is None or not res[0]:
        return None
    bn_tokens = res[0]
    converted = _convert_tokens(bv, bn_tokens, track_operands=True)
    int_types = ("IntegerToken", "PossibleAddressToken", "CodeRelativeAddressToken")
    by_op = []
    all_ints = []
    for raw_tok, conv_tok in zip(bn_tokens, converted):
        if getattr(raw_tok.type, "name", "") in int_types:
            val = getattr(raw_tok, "value", None)
            if isinstance(val, int):
                all_ints.append(val)
                if conv_tok.get("op_index") == op_index:
                    by_op.append(val)
    if by_op:
        return by_op[0]
    if 0 <= op_index < len(all_ints):
        return all_ints[op_index]
    if all_ints:
        return all_ints[0]
    return None


def _mut_set_operand_repr(params):
    return _mut_set_operand_repr_ex(params)


def _mut_set_operand_repr_ex(params):
    bv = _bv()
    ea = resolve(params["ea"])
    op_index = int(params.get("op_index") or 0)
    repr_name = (params.get("repr") or "hex").lower()
    target = (params.get("target") or "").strip() if params.get("target") is not None else ""
    delta = params.get("delta")

    owner = _function_containing(ea)
    if owner is None:
        raise LookupError(f"no function containing {_hex(ea)}")

    val = _find_operand_int(bv, owner, ea, op_index)

    if repr_name in _OPERAND_REPR_MAP:
        if val is None:
            raise ValueError(f"no integer operand found at {_hex(ea)} (operand {op_index})")
        owner.set_int_display_type(ea, val, op_index, _OPERAND_REPR_MAP[repr_name])
        _wait_analysis(bv)
        return {
            "ea": int(ea),
            "summary": f"Set operand {op_index} representation to {repr_name} at {_hex(ea)}",
            "invalidated": ["disasm", "cfg", "pseudo"],
        }

    if repr_name == "enum":
        if val is None:
            raise ValueError(f"no integer operand found at {_hex(ea)} (operand {op_index})")
        enum_disp = getattr(IntegerDisplayType, "EnumerationDisplayType", IntegerDisplayType.DefaultIntegerDisplayType)
        enum_id = None
        if target:
            if bv.get_type_by_name(target) is None and target not in bv.types:
                raise LookupError(f"unknown enum type: {target}")
            if hasattr(bv, "get_type_id"):
                enum_id = bv.get_type_id(target)
        try:
            if enum_id:
                owner.set_int_display_type(ea, val, op_index, enum_disp, enum_type_id=enum_id)
            else:
                owner.set_int_display_type(ea, val, op_index, enum_disp)
        except TypeError:
            owner.set_int_display_type(ea, val, op_index, enum_disp)
        _wait_analysis(bv)
        return {
            "ea": int(ea),
            "summary": f"Applied enum {target or '(auto)'} to operand {op_index} at {_hex(ea)}",
            "invalidated": ["disasm", "cfg", "pseudo"],
        }

    if repr_name == "struct_offset":
        if not target:
            raise ValueError("struct_offset requires a target structure name")
        ty = bv.get_type_by_name(target) or bv.types.get(target)
        if ty is None:
            raise LookupError(f"unknown struct type: {target}")
        off = (int(val) if val is not None else 0) + (int(delta) if delta is not None else 0)
        resolved = ty
        if ty.type_class == TypeClass.NamedTypeReferenceClass and getattr(ty, "name", None):
            resolved = bv.get_type_by_name(str(ty.name)) or ty
        member_name = None
        if resolved.type_class == TypeClass.StructureTypeClass:
            for m in getattr(resolved, "members", ()):
                if int(m.offset) == off:
                    member_name = m.name or f"field_{off:x}"
                    break
        if hasattr(owner, "add_user_type_field_reference"):
            try:
                owner.add_user_type_field_reference(ea, off, ty)
            except Exception:
                pass
        if val is not None:
            owner.set_int_display_type(ea, val, op_index, IntegerDisplayType.UnsignedHexadecimalDisplayType)
        label = f"{target}.{member_name}" if member_name else f"{target}+0x{off:x}"
        existing_cmt = owner.get_comment_at(ea) or ""
        if label not in existing_cmt:
            owner.set_comment_at(ea, f"{existing_cmt}; {label}".lstrip("; ") if existing_cmt else label)
        _wait_analysis(bv)
        return {
            "ea": int(ea),
            "summary": f"Applied struct offset {label} to operand {op_index} at {_hex(ea)}",
            "invalidated": ["disasm", "cfg", "pseudo"],
        }

    if repr_name == "stack_var":
        off = int(delta) if delta is not None else val
        if off is None:
            raise ValueError(f"no stack offset found at {_hex(ea)} (operand {op_index})")
        existing = next((sv for sv in getattr(owner, "stack_layout", ()) if int(sv.storage) == off), None)
        if existing is None:
            vname = target or f"var_{abs(off):x}"
            owner.create_user_stack_var(off, Type.int(int(bv.address_size or 8), False), vname)
        if val is not None:
            owner.set_int_display_type(ea, val, op_index, IntegerDisplayType.DefaultIntegerDisplayType)
        _wait_analysis(bv)
        return {
            "ea": int(ea),
            "summary": f"Applied stack variable at offset {off:+#x} on operand {op_index} at {_hex(ea)}",
            "invalidated": ["disasm", "cfg", "pseudo"],
        }

    if repr_name == "manual":
        if target:
            owner.set_comment_at(ea, target)
            return {
                "ea": int(ea),
                "summary": f"Recorded manual operand note {target!r} as comment at {_hex(ea)} (Binary Ninja has no manual operand text override)",
                "invalidated": ["disasm", "cfg", "pseudo"],
            }
        return {
            "ea": int(ea),
            "summary": "Binary Ninja does not support raw manual operand text overrides",
            "invalidated": [],
        }

    raise ValueError(f"unsupported operand representation: {repr_name}")


def _mut_make_string_ex(params):
    bv = _bv()
    ea = resolve(params["ea"])
    enc = (params.get("encoding") or "c").lower()
    explicit_len = params.get("length")
    buf = bv.read(ea, 4096)
    if not buf:
        raise ValueError(f"cannot read bytes at {_hex(ea)}")

    if enc == "c":
        if explicit_len is not None and int(explicit_len) > 0:
            byte_len = int(explicit_len)
        else:
            nul = buf.find(0)
            byte_len = (nul + 1) if nul >= 0 else min(len(buf), 64)
        ty = Type.array(Type.char(), max(1, byte_len))
    elif enc in ("utf16_le", "utf16_be"):
        if explicit_len is not None and int(explicit_len) > 0:
            elem_count = max(1, (int(explicit_len) + 1) // 2)
        else:
            elem_count = min(len(buf) // 2, 64)
            for off in range(0, len(buf) - 1, 2):
                if buf[off] == 0 and buf[off + 1] == 0:
                    elem_count = off // 2 + 1
                    break
        byte_len = elem_count * 2
        ty = Type.array(Type.wide_char(2), max(1, elem_count))
    elif enc in ("utf32_le", "utf32_be"):
        if explicit_len is not None and int(explicit_len) > 0:
            elem_count = max(1, (int(explicit_len) + 3) // 4)
        else:
            elem_count = min(len(buf) // 4, 64)
            for off in range(0, len(buf) - 3, 4):
                if buf[off : off + 4] == b"\x00\x00\x00\x00":
                    elem_count = off // 4 + 1
                    break
        byte_len = elem_count * 4
        ty = Type.array(Type.wide_char(4), max(1, elem_count))
    elif enc in ("pascal1", "pascal2", "pascal4", "delphi"):
        prefix_sz = {"pascal1": 1, "pascal2": 2, "pascal4": 4, "delphi": 4}[enc]
        endian_fmt = ">" if bv.endianness == Endianness.BigEndian else "<"
        fmt_ch = {1: "B", 2: "H", 4: "I"}[prefix_sz]
        if explicit_len is not None and int(explicit_len) > 0:
            byte_len = int(explicit_len)
        elif len(buf) >= prefix_sz:
            plen = struct.unpack(endian_fmt + fmt_ch, buf[:prefix_sz])[0]
            byte_len = prefix_sz + min(int(plen), max(0, len(buf) - prefix_sz))
        else:
            byte_len = len(buf)
        ty = Type.array(Type.char(), max(1, byte_len))
    else:
        raise ValueError(f"unsupported string encoding: {enc}")

    if bv.define_user_data_var(ea, ty) is None:
        raise ValueError(f"cannot define {enc} string at {_hex(ea)}")
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": int(ea),
        "summary": f"Defined {byte_len}-byte {enc} string at {_hex(ea)}",
        "invalidated": ["disasm", "strings", "nav_band"],
    }


def _mut_make_data_ex(params):
    bv = _bv()
    ea = resolve(params["ea"])
    kind = (params.get("kind") or "byte").lower()
    struct_name = (params.get("struct_name") or "").strip() if params.get("struct_name") is not None else ""
    count = params.get("count")
    count_int = int(count) if count is not None and int(count) > 0 else None

    if kind == "byte":
        ty = Type.int(1, False)
    elif kind == "word":
        ty = Type.int(2, False)
    elif kind == "dword":
        ty = Type.int(4, False)
    elif kind == "qword":
        ty = Type.int(8, False)
    elif kind == "oword":
        try:
            ty = Type.int(16, False)
        except Exception:
            ty = Type.array(Type.int(1, False), 16)
    elif kind == "float":
        ty = Type.float(4)
    elif kind == "double":
        ty = Type.float(8)
    elif kind == "align":
        if count_int is not None:
            pad = count_int
        else:
            align = 16
            pad = (align - (ea % align)) % align
            if pad == 0:
                pad = align
            seg = bv.get_segment_at(ea)
            if seg is not None and ea + pad > seg.end:
                pad = max(1, int(seg.end - ea))
        ty = Type.array(Type.int(1, False), max(1, pad))
        count_int = None
    elif kind == "struct":
        if not struct_name:
            raise ValueError("struct data kind requires struct_name")
        base_ty = bv.get_type_by_name(struct_name) or bv.types.get(struct_name)
        if base_ty is None:
            raise LookupError(f"unknown struct type: {struct_name}")
        if hasattr(Type, "named_type_from_type"):
            try:
                ty = Type.named_type_from_type(struct_name, base_ty)
            except Exception:
                ty = base_ty
        else:
            ty = base_ty
    else:
        raise ValueError(f"unsupported data kind: {kind}")

    if count_int is not None and count_int > 1:
        ty = Type.array(ty, count_int)

    if bv.define_user_data_var(ea, ty) is None:
        raise ValueError(f"cannot define {kind} data at {_hex(ea)}")
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": int(ea),
        "summary": f"Defined {ty} at {_hex(ea)}",
        "invalidated": ["disasm", "nav_band"],
    }


def _mut_delete_function(params):
    bv = _bv()
    ea = resolve(params["ea"])
    f = bv.get_function_at(ea) or _function_containing(ea)
    if f is None:
        raise LookupError(f"no function at {_hex(ea)}")
    start = int(f.start)
    fname = f.name
    bv.remove_user_function(f)
    if bv.get_function_at(start) is not None:
        bv.remove_function(f)
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": start,
        "summary": f"Deleted function {fname} at {_hex(start)}",
        "invalidated": ["disasm", "cfg", "pseudo", "functions", "nav_band"],
    }


def _mut_edit_function(params):
    bv = _bv()
    ea = resolve(params["ea"])
    f = bv.get_function_at(ea) or _function_containing(ea)
    if f is None:
        raise LookupError(f"no function at {_hex(ea)}")

    changes = []
    if params.get("name"):
        f.name = str(params["name"])
        changes.append(f"name={f.name}")
    if params.get("comment") is not None:
        f.comment = str(params["comment"])
        changes.append("comment")
    if params.get("noreturn") is not None:
        noreturn = bool(params["noreturn"])
        f.can_return = not noreturn
        changes.append(f"noreturn={str(noreturn).lower()}")
    if params.get("library") is not None:
        is_lib = bool(params["library"])
        stype = SymbolType.LibraryFunctionSymbol if is_lib else SymbolType.FunctionSymbol
        bv.define_user_symbol(Symbol(stype, f.start, f.name))
        changes.append(f"library={str(is_lib).lower()}")
    if params.get("thunk") is not None:
        changes.append("thunk (inferred by Binary Ninja)")
    if params.get("color") is not None:
        col = int(params["color"])
        if col == 0xFFFFFFFF:
            _set_func_color(f, None)
            changes.append("color=cleared")
        else:
            rgb = col & 0xFFFFFF
            _set_func_color(f, rgb)
            changes.append(f"color=#{rgb:06x}")
    if params.get("start_ea") is not None:
        new_start = int(params["start_ea"])
        if new_start != f.start:
            old_name = f.name
            bv.remove_user_function(f)
            if bv.get_function_at(f.start) is not None:
                bv.remove_function(f)
            nf = bv.create_user_function(new_start)
            if nf is not None:
                nf.name = old_name
                f = nf
            changes.append(f"start={_hex(new_start)}")
    if params.get("end_ea") is not None:
        f.reanalyze()
        changes.append(f"end={_hex(int(params['end_ea']))} (CFG-derived)")

    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": int(f.start),
        "summary": f"Edited function {f.name}: {', '.join(changes) if changes else 'no changes'}",
        "invalidated": ["disasm", "cfg", "pseudo", "functions", "nav_band"],
    }


def _mut_set_func_end(params):
    bv = _bv()
    ea = resolve(params["ea"])
    end_ea = int(params["end_ea"])
    f = bv.get_function_at(ea) or _function_containing(ea)
    if f is None:
        raise LookupError(f"no function at {_hex(ea)}")
    if end_ea <= f.start:
        raise ValueError(f"function end {_hex(end_ea)} must be greater than start {_hex(f.start)}")
    # Binary Ninja derives function bounds from CFG reachability; trigger reanalysis.
    f.reanalyze()
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": int(f.start),
        "summary": f"Binary Ninja computes function bounds from CFG; reanalyzed {f.name} (current end {_hex(_func_end(f))})",
        "invalidated": ["disasm", "cfg", "functions", "nav_band"],
    }


def _mut_rename_stack_var(params):
    bv = _bv()
    f = func(params["func_ea"])
    offset = int(params["offset"])
    name = (params.get("name") or "").strip()
    if not name:
        raise ValueError("stack variable name cannot be empty")
    existing = next((sv for sv in getattr(f, "stack_layout", ()) if int(sv.storage) == offset), None)
    ty = (existing.type if existing is not None and existing.type is not None else Type.int(int(bv.address_size or 8), False))
    old_name = existing.name if existing is not None else f"stack{offset:+x}"
    f.create_user_stack_var(offset, ty, name)
    _wait_analysis(bv)
    return {
        "ea": int(f.start),
        "summary": f"Renamed stack variable {old_name} ({offset:+#x}) to {name} in {f.name}",
        "invalidated": ["disasm", "cfg", "pseudo"],
    }


def _mut_set_stack_var_type(params):
    bv = _bv()
    f = func(params["func_ea"])
    offset = int(params["offset"])
    decl = (params.get("decl") or "").strip().rstrip(";")
    if not decl:
        raise ValueError("empty stack variable type declaration")
    try:
        ty, parsed_name = bv.parse_type_string(decl)
    except SyntaxError as e:
        raise ValueError(f"cannot parse type {decl!r}: {e}") from None
    existing = next((sv for sv in getattr(f, "stack_layout", ()) if int(sv.storage) == offset), None)
    var_name = (existing.name if existing is not None and existing.name else None) or parsed_name or f"var_{abs(offset):x}"
    f.create_user_stack_var(offset, ty, var_name)
    _wait_analysis(bv)
    return {
        "ea": int(f.start),
        "summary": f"Set stack variable {var_name} ({offset:+#x}) type to {ty} in {f.name}",
        "invalidated": ["disasm", "cfg", "pseudo"],
    }


def _mut_set_sp_delta(params):
    bv = _bv()
    f = func(params["func_ea"])
    ea = resolve(params["ea"])
    delta = int(params["delta"])
    if hasattr(f, "set_call_stack_adjustment"):
        f.set_call_stack_adjustment(ea, delta, f.arch)
    elif hasattr(f, "set_user_call_stack_adjustment"):
        f.set_user_call_stack_adjustment(ea, delta, f.arch)
    elif hasattr(f, "stack_adjustment"):
        f.stack_adjustment = delta
    else:
        raise RuntimeError("Binary Ninja version does not expose stack adjustment API")
    _wait_analysis(bv)
    return {
        "ea": int(ea),
        "summary": f"Set SP delta to {delta:+#x} at {_hex(ea)} in {f.name}",
        "invalidated": ["disasm", "cfg", "pseudo"],
    }


def _mut_rename_register(params):
    bv = _bv()
    f = func(params["func_ea"])
    reg = (params.get("reg") or "").strip()
    name = (params.get("name") or "").strip()
    cmt = params.get("comment")
    if not reg:
        raise ValueError("register name cannot be empty")
    arch = f.arch or bv.arch
    matched = []
    for v in list(f.parameter_vars) + list(getattr(f, "vars", ())):
        if v.source_type != VariableSourceType.RegisterVariableSourceType:
            continue
        try:
            rname = arch.get_reg_name(v.storage) if arch is not None else ""
        except Exception:
            rname = ""
        if rname.lower() == reg.lower():
            matched.append(v)

    if not matched:
        raise LookupError(f"no register variable using {reg!r} found in {f.name}")

    for v in matched:
        if name:
            f.create_user_var(v, v.type, name)
            if cmt is not None:
                _set_lvar_comment(bv, f.start, name, cmt)
        else:
            if hasattr(f, "delete_user_var"):
                f.delete_user_var(v)
            if cmt is not None:
                _set_lvar_comment(bv, f.start, v.name, cmt)
    _wait_analysis(bv)
    action = f"Renamed register {reg} to {name}" if name else f"Cleared custom name for register {reg}"
    return {
        "ea": int(f.start),
        "summary": f"{action} in {f.name}",
        "invalidated": ["disasm", "cfg", "pseudo"],
    }


def _find_func_lvar(f, name):
    for v in list(f.parameter_vars) + list(getattr(f, "vars", ())) + list(getattr(f, "stack_layout", ())):
        if v.name == name:
            return v
    return None


def _mut_set_lvar_type(params):
    bv = _bv()
    f = func(params["func_ea"])
    name = (params.get("name") or "").strip()
    decl = (params.get("decl") or "").strip().rstrip(";")
    if not decl:
        raise ValueError("empty variable type declaration")
    target_var = _find_func_lvar(f, name)
    if target_var is None:
        raise LookupError(f"local variable {name!r} not found in {f.name}")
    try:
        ty, _ = bv.parse_type_string(decl)
    except SyntaxError as e:
        raise ValueError(f"cannot parse type {decl!r}: {e}") from None
    try:
        f.create_user_var(target_var, ty, target_var.name)
    except Exception:
        target_var.type = ty
    _wait_analysis(bv)
    return {
        "ea": int(f.start),
        "summary": f"Set type of {name} to {ty} in {f.name}",
        "invalidated": ["pseudo", "disasm"],
    }


def _mut_set_lvar_comment(params):
    bv = _bv()
    f = func(params["func_ea"])
    name = (params.get("name") or "").strip()
    text = params.get("text") or ""
    if _find_func_lvar(f, name) is None:
        raise LookupError(f"local variable {name!r} not found in {f.name}")
    _set_lvar_comment(bv, f.start, name, text)
    action = "Set" if text else "Cleared"
    return {
        "ea": int(f.start),
        "summary": f"{action} comment on variable {name} in {f.name}",
        "invalidated": ["pseudo"],
    }


def _rpc_map_lvar(params):
    wait_analysis()
    f = func(params["func_ea"])
    return {
        "ea": int(f.start),
        "summary": "Binary Ninja does not support manual local variable mapping",
        "invalidated": [],
    }


def _rpc_unmap_lvar(params):
    wait_analysis()
    f = func(params["func_ea"])
    return {
        "ea": int(f.start),
        "summary": "Binary Ninja does not support local variable unmapping",
        "invalidated": [],
    }


def _mut_force_call_type(params):
    bv = _bv()
    f = func(params["func_ea"])
    call_ea = resolve(params["call_ea"])
    decl = params.get("decl")
    if decl is None or not str(decl).strip():
        try:
            f.set_call_type_adjustment(call_ea, None, f.arch)
        except TypeError:
            f.set_call_type_adjustment(call_ea, None)
        summary = f"Cleared forced call type at {_hex(call_ea)}"
    else:
        raw_decl = str(decl).strip().rstrip(";")
        try:
            ty, _ = bv.parse_type_string(raw_decl)
        except SyntaxError as e:
            raise ValueError(f"cannot parse call declaration {raw_decl!r}: {e}") from None
        try:
            f.set_call_type_adjustment(call_ea, ty, f.arch)
        except TypeError:
            f.set_call_type_adjustment(call_ea, ty)
        summary = f"Forced call type at {_hex(call_ea)} to {ty}"
    _wait_analysis(bv)
    return {
        "ea": int(call_ea),
        "summary": summary,
        "invalidated": ["disasm", "cfg", "pseudo"],
    }


def _rpc_reset_decompiler(params):
    wait_analysis()
    bv = _bv()
    f = func(params["func_ea"])
    f.reanalyze()
    _wait_analysis(bv)
    return {
        "ea": int(f.start),
        "summary": f"Reanalyzed decompiler IL for {f.name}",
        "invalidated": ["pseudo", "cfg", "disasm"],
    }


def _mut_copy_pseudo_comments(params):
    bv = _bv()
    f = func(params["func_ea"])
    synced = 0
    # Binary Ninja shares instruction comments between disassembly and HLIL/Pseudo-C;
    # ensure any view-level address comments inside the function are also mirrored onto the function.
    addr_comments = getattr(bv, "address_comments", {}) or {}
    for r in f.address_ranges:
        for ea, cmt in addr_comments.items():
            if r.start <= ea < r.end and cmt and not f.get_comment_at(ea):
                f.set_comment_at(ea, cmt)
                synced += 1
    total = len(getattr(f, "comments", {}) or {})
    return {
        "ea": int(f.start),
        "summary": f"Synchronized {synced} comment(s) ({total} shared comment(s) in {f.name})",
        "invalidated": ["disasm", "cfg", "pseudo"],
    }


def _mut_load_type_lib(params):
    bv = _bv()
    name = (params.get("name") or "").strip()
    if not name:
        raise ValueError("type library name cannot be empty")
    tl = None
    plat = getattr(bv, "platform", None)
    if plat is not None:
        for cand in getattr(plat, "type_libraries", None) or ():
            cname = str(getattr(cand, "name", "") or "")
            if cname == name or cname.lower() == name.lower():
                tl = cand
                break
    if tl is None and os.path.isfile(name):
        tl_cls = getattr(binaryninja, "TypeLibrary", None)
        if tl_cls is not None and hasattr(tl_cls, "load_from_file"):
            tl = tl_cls.load_from_file(name)
    if tl is None:
        raise LookupError(f"type library not found: {name}")
    bv.add_type_library(tl)
    _wait_analysis(bv)
    return {
        "ea": None,
        "summary": f"Loaded type library {tl.name}",
        "invalidated": ["types", "disasm", "pseudo"],
    }


def _rpc_apply_signature(params):
    wait_analysis()
    _bv()
    name = (params.get("name") or "").strip()
    return {
        "ea": None,
        "summary": f"Binary Ninja does not support IDA FLIRT signatures ({name or 'none'})",
        "invalidated": [],
    }


def _mut_revert_patch(params):
    bv = _bv()
    ea = resolve(params["ea"])
    size = max(1, int(params.get("size") or 1))
    orig_file = _original_contents(bv)
    current = bv.read(ea, size)
    if not current:
        raise ValueError(f"cannot read bytes at {_hex(ea)}")

    restored = bytearray(current)
    reverted_count = 0
    for i in range(len(current)):
        addr = ea + i
        orig_byte = None
        if orig_file is not None:
            fo = _file_offset_at(bv, addr)
            if fo is not None and 0 <= fo < len(orig_file):
                orig_byte = orig_file[fo]
        if orig_byte is None and addr in _SESSION_PATCHES:
            orig_byte = _SESSION_PATCHES[addr]
        if orig_byte is not None:
            if restored[i] != orig_byte:
                reverted_count += 1
            restored[i] = orig_byte

    if reverted_count == 0 and all((ea + i) not in _SESSION_PATCHES for i in range(len(current))):
        return {
            "ea": int(ea),
            "summary": f"No patched bytes to revert in {_hex(ea)}..{_hex(ea + len(current))}",
            "invalidated": [],
        }

    written = bv.write(ea, bytes(restored))
    if written != len(restored):
        raise ValueError(f"only reverted {written}/{len(restored)} byte(s) at {_hex(ea)}")
    for i in range(len(restored)):
        _SESSION_PATCHES.pop(ea + i, None)
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": int(ea),
        "summary": f"Reverted {reverted_count} patched byte(s) at {_hex(ea)}",
        "invalidated": ["disasm", "cfg", "pseudo", "bytes", "nav_band"],
    }


def _mut_set_item_color(params):
    bv = _bv()
    ea = resolve(params["ea"])
    raw_color = params.get("color")
    rgb = None if (raw_color is None or int(raw_color) == 0xFFFFFFFF) else (int(raw_color) & 0xFFFFFF)

    owner = _function_containing(ea)
    if owner is not None:
        _set_bn_instr_highlight(owner, ea, rgb)
    if rgb is None:
        _ITEM_COLORS.pop(int(ea), None)
        summary = f"Cleared item color at {_hex(ea)}"
    else:
        _ITEM_COLORS[int(ea)] = rgb
        summary = f"Set item color #{rgb:06x} at {_hex(ea)}"
    _save_tern_metadata(bv, "tern.item_colors", {f"0x{a:x}": c for a, c in _ITEM_COLORS.items()})
    return {
        "ea": int(ea),
        "summary": summary,
        "invalidated": ["disasm", "cfg"],
    }


def _mut_edit_segment(params):
    bv = _bv()
    ea = resolve(params["ea"])
    new_name = (params.get("name") or "").strip() if params.get("name") is not None else ""
    new_class = (params.get("class") or "").strip().upper() if params.get("class") is not None else ""
    new_perms = (params.get("perms") or "").strip().lower() if params.get("perms") is not None else ""

    secs = bv.get_sections_at(ea)
    seg = bv.get_segment_at(ea)
    if not secs and seg is None:
        raise LookupError(f"no segment or section at {_hex(ea)}")

    sem_by_class = {
        "CODE": SectionSemantics.ReadOnlyCodeSectionSemantics,
        "CONST": SectionSemantics.ReadOnlyDataSectionSemantics,
        "DATA": SectionSemantics.ReadWriteDataSectionSemantics,
        "BSS": SectionSemantics.ReadWriteDataSectionSemantics,
        "EXTERN": SectionSemantics.ExternalSectionSemantics,
    }
    changes = []

    if new_name or new_class:
        if secs:
            sec = secs[0]
            target_name = new_name or sec.name
            target_sem = sem_by_class.get(new_class, sec.semantics) if new_class else sec.semantics
            try:
                bv.remove_user_section(sec.name)
            except Exception:
                pass
            if sec.name in bv.sections and hasattr(bv, "remove_auto_section"):
                try:
                    bv.remove_auto_section(sec.name)
                except Exception:
                    pass
            bv.add_user_section(target_name, sec.start, sec.length, target_sem)
            if new_name:
                changes.append(f"name={target_name}")
            if new_class:
                changes.append(f"class={new_class}")
        elif seg is not None:
            target_name = new_name or _seg_name_at(bv, ea) or f"seg_{seg.start:x}"
            target_sem = sem_by_class.get(new_class, SectionSemantics.DefaultSectionSemantics)
            bv.add_user_section(target_name, seg.start, seg.length, target_sem)
            changes.append(f"section={target_name}")

    if new_perms and seg is not None:
        sf = getattr(binaryninja, "SegmentFlag", None)
        if sf is not None:
            flags = 0
            if "r" in new_perms:
                flags |= int(sf.SegmentReadable)
            if "w" in new_perms:
                flags |= int(sf.SegmentWritable)
            if "x" in new_perms:
                flags |= int(sf.SegmentExecutable)
                flags |= int(getattr(sf, "SegmentContainsCode", 0))
            else:
                flags |= int(getattr(sf, "SegmentContainsData", 0))
            bv.add_user_segment(seg.start, seg.length, seg.data_offset, seg.data_length, flags)
            changes.append(f"perms={new_perms}")

    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": int(ea),
        "summary": f"Edited segment at {_hex(ea)}: {', '.join(changes) if changes else 'no changes'}",
        "invalidated": ["all"],
    }


def _rpc_rebase_program(params):
    global BV
    wait_analysis()
    bv = _bv()
    delta = int(params.get("delta") or 0)
    if delta == 0:
        return {"ea": int(bv.start), "summary": "Program base unchanged (delta = 0)", "invalidated": []}
    new_base = int(bv.start) + delta
    if new_base < 0:
        raise ValueError(f"rebase delta {delta:+#x} yields negative base address")

    rebased = bv.rebase(new_base)
    if rebased is None:
        raise RuntimeError(f"failed to rebase binary to {_hex(new_base)}")

    BV = rebased
    NS["bv"] = rebased
    if _SESSION_PATCHES:
        shifted = {ea + delta: b for ea, b in _SESSION_PATCHES.items()}
        _SESSION_PATCHES.clear()
        _SESSION_PATCHES.update(shifted)
    if _ITEM_COLORS:
        shifted = {ea + delta: c for ea, c in _ITEM_COLORS.items()}
        _ITEM_COLORS.clear()
        _ITEM_COLORS.update(shifted)
    if _LVAR_COMMENTS:
        shifted = {(fea + delta, vn): txt for (fea, vn), txt in _LVAR_COMMENTS.items()}
        _LVAR_COMMENTS.clear()
        _LVAR_COMMENTS.update(shifted)
    if _EXTRA_COMMENTS:
        shifted = {(ea + delta, slot): txt for (ea, slot), txt in _EXTRA_COMMENTS.items()}
        _EXTRA_COMMENTS.clear()
        _EXTRA_COMMENTS.update(shifted)

    _wait_analysis(rebased)
    _invalidate_linear()
    return {
        "ea": int(rebased.start),
        "summary": f"Rebased program by {delta:+#x} to {_hex(rebased.start)}",
        "invalidated": ["all"],
    }


def _rpc_reanalyze(params):
    bv = _bv()
    start_ea = params.get("start_ea")
    end_ea = params.get("end_ea")
    if start_ea is not None and end_ea is not None:
        s, e = int(start_ea), int(end_ea)
        count = 0
        for f in bv.functions:
            if any(r.start < e and r.end > s for r in f.address_ranges):
                f.reanalyze()
                count += 1
        _wait_analysis(bv)
        _invalidate_linear()
        return {
            "ea": s,
            "summary": f"Reanalyzed {count} function(s) in {_hex(s)}..{_hex(e)}",
            "invalidated": ["all"],
        }
    bv.reanalyze()
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": int(bv.start),
        "summary": "Reanalyzed binary",
        "invalidated": ["all"],
    }


def _mut_load_header(params):
    bv = _bv()
    path = (params.get("path") or "").strip()
    if not path or not os.path.isfile(path):
        raise FileNotFoundError(f"header file not found: {path}")

    parsed = None
    if hasattr(bv, "parse_types_from_source_file"):
        parsed = bv.parse_types_from_source_file(path)
    elif hasattr(bv, "parse_types_from_file"):
        parsed = bv.parse_types_from_file(path)
    else:
        with open(path, "r", encoding="utf-8", errors="replace") as fp:
            parsed = bv.parse_types_from_string(fp.read())

    defined = []
    if parsed is not None:
        for tname, ty in getattr(parsed, "types", {}).items():
            bv.define_user_type(tname, ty)
            defined.append(str(tname))
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": None,
        "summary": f"Loaded {len(defined)} type(s) from {os.path.basename(path)}",
        "invalidated": ["types", "disasm", "pseudo"],
    }


def _mut_patch_bytes(params):
    bv = _bv()
    ea = resolve(params["ea"])
    raw_list = params.get("bytes") or []
    patch = bytes(int(b) & 0xFF for b in raw_list)
    if not patch:
        raise ValueError("empty patch bytes")
    before = bv.read(ea, len(patch))
    if len(before) < len(patch):
        raise ValueError(f"cannot read {len(patch)} bytes at {_hex(ea)}")
    for i, orig_b in enumerate(before):
        _SESSION_PATCHES.setdefault(ea + i, orig_b)
    written = bv.write(ea, patch)
    if written != len(patch):
        raise ValueError(f"only patched {written}/{len(patch)} bytes at {_hex(ea)}")
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": int(ea),
        "summary": f"Patched {len(patch)} byte(s) at {_hex(ea)}",
        "invalidated": ["disasm", "cfg", "pseudo", "bytes", "nav_band"],
    }


def _rpc_undo(params):
    bv = _bv()
    bv.undo()
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": None,
        "summary": "Undid last database action",
        "invalidated": ["all"],
    }


def _rpc_redo(params):
    bv = _bv()
    bv.redo()
    _wait_analysis(bv)
    _invalidate_linear()
    return {
        "ea": None,
        "summary": "Redid database action",
        "invalidated": ["all"],
    }


# ---------------------------------------------------------------------------
# Lifecycle, Open, Status, Exec, Save, Close
# ---------------------------------------------------------------------------


def _load(path):
    try:
        bv = binaryninja.load(path, update_analysis=False)
    except Exception as e:
        raise RuntimeError(f"Binary Ninja cannot open {path}: {e}") from None
    if bv is None:
        raise RuntimeError(f"Binary Ninja cannot open {path}")
    return bv


def _create_database(binary, database):
    part = database + ".part"
    bv = _load(binary)
    try:
        try:
            _wait_analysis(bv)
            if not bv.create_database(part):
                raise RuntimeError(f"cannot create database {database}")
        finally:
            bv.file.close()
        os.replace(part, database)
    except BaseException:
        try:
            os.unlink(part)
        except OSError:
            pass
        raise


def _binary_meta():
    bv = _bv()
    core_ver = ""
    try:
        core_ver = str(binaryninja.core_version() or "").strip()
    except Exception:
        pass
    backend_label = f"Binary Ninja {core_ver}" if core_ver else "Binary Ninja"
    return {
        "backend": "binja",
        "backend_label": backend_label,
        "module": _module(),
        "format": bv.view_type or "Raw",
        "arch": _normalize_arch(_arch()),
        "bitness": int(bv.address_size * 8 if bv.address_size else 64),
        "endian": "big" if bv.endianness == Endianness.BigEndian else "little",
        "base_ea": int(bv.start),
        "min_ea": int(bv.start),
        "max_ea": int(bv.end),
        "entry_ea": int(bv.entry_point),
        "db_path": _DATABASE_PATH,
        "sha256": _sha256(),
        "capabilities": {
            "decompiler": True,
            "il_levels": ["pseudocode", "hlil", "mlil", "llil"],
            "undo": True,
            "patch_bytes": True,
            "edit_types": True,
            "python_repl": True,
            "microcode": False,
            "assemble": True,
            "stack_frames": True,
            "segment_edit": True,
            "lvar_mapping": False,
            "type_libs": True,
            "signatures": False,
            "export_files": True,
        },
        "counts": {
            "functions": len(bv.functions),
            "strings": len(_strings()),
            "types": len(bv.types),
            "imports": len(imports()),
            "exports": len(_exports()),
            "segments": len(_segments_list()),
            "names": len(_collect_names(bv)),
            "problems": len(_collect_problems(bv)),
        },
    }


def _rpc_open(params):
    global BV, _DATABASE_PATH, _INPUT_PATH, _INPUT_DIGESTS, _EXEC_SINCE_SAVE, _ROOT_SNAPSHOT_CACHE
    if BV is not None:
        raise RuntimeError("a database is already open in this worker")
    path = params["path"]
    database = path
    if params.get("new"):
        database = path + ".bndb"
        _create_database(path, database)
    bv = _load(database)
    try:
        if database.lower().endswith(".bndb") and not bv.file.has_database:
            raise ValueError(f"{database} is not a Binary Ninja database")
        _wait_analysis(bv)
    except BaseException:
        bv.file.close()
        raise
    binary = params.get("binary")
    BV = bv
    _DATABASE_PATH = database
    _INPUT_PATH = binary if binary and binary != database else (path if params.get("new") else None)
    _INPUT_DIGESTS = None
    _EXEC_SINCE_SAVE = False
    _SESSION_PATCHES.clear()
    _ROOT_SNAPSHOT_CACHE = None
    _load_tern_metadata(bv)
    _invalidate_linear()
    NS.clear()
    NS.update({"__name__": "__binja_exec__", "__builtins__": __builtins__, "bv": bv, "binaryninja": binaryninja})
    NS.update({h.__name__: h for h in _HELPERS})
    return _binary_meta()


def _rpc_status(params):
    if BV is None:
        return {"open": False, "dirty": False}
    bv = BV
    return {
        "open": True,
        "dirty": _dirty(),
        "db_path": _DATABASE_PATH,
        "module": _module(),
        "format": bv.view_type or "Raw",
        "arch": _normalize_arch(_arch()),
        "bitness": int(bv.address_size * 8 if bv.address_size else 64),
    }


def _exec_python_source(code, filename):
    global _EXEC_SINCE_SAVE
    _bv()
    _EXEC_SINCE_SAVE = True
    buf = io.StringIO()
    value = None
    error = None

    def run():
        wait_analysis()
        tree = ast.parse(code, filename, "exec")
        last = None
        if tree.body and isinstance(tree.body[-1], ast.Expr):
            last = ast.Expression(tree.body.pop().value)
        sys.stdout = sys.stderr = buf
        if tree.body:
            exec(compile(tree, filename, "exec"), NS)
        if last is not None:
            v = eval(compile(last, filename, "eval"), NS)
            if v is not None:
                return repr(v)
        return None

    streams = sys.stdout, sys.stderr
    try:
        value = _in_undo_span(run)
    except KeyboardInterrupt:
        error = "KeyboardInterrupt: interrupted (timeout or cancel)"
    except BaseException:
        error = traceback.format_exc()
    finally:
        sys.stdout, sys.stderr = streams

    if error is None:
        _invalidate_linear()

    out = {
        "output": buf.getvalue(),
        "invalidated": ["all"] if error is None else [],
    }
    if value is not None:
        out["value"] = value
    if error is not None:
        out["error"] = error
    return out


def _rpc_exec(params):
    return _exec_python_source(params.get("code") or "", _EXEC_FILE)


def _rpc_run_script_file(params):
    _bv()
    path = (params.get("path") or "").strip()
    if not path or not os.path.isfile(path):
        return {
            "output": "",
            "error": f"script file not found: {path}",
            "invalidated": [],
        }
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as fp:
            code = fp.read()
    except OSError as e:
        return {"output": "", "error": str(e), "invalidated": []}

    prev_file = NS.get("__file__")
    NS["__file__"] = path
    try:
        return _exec_python_source(code, path)
    finally:
        if prev_file is None:
            NS.pop("__file__", None)
        else:
            NS["__file__"] = prev_file


def _rpc_save(params):
    global _EXEC_SINCE_SAVE
    bv = _bv()
    if bv.file.has_database:
        if not bv.save_auto_snapshot():
            raise RuntimeError(f"cannot save {_DATABASE_PATH}")
    elif _DATABASE_PATH:
        target = _DATABASE_PATH if _DATABASE_PATH.lower().endswith(".bndb") else (_DATABASE_PATH + ".bndb")
        if not bv.create_database(target):
            raise RuntimeError(f"cannot save {target}")
    _EXEC_SINCE_SAVE = False
    return {"path": _DATABASE_PATH or "", "idb": _DATABASE_PATH or ""}


def _close(save):
    global BV
    bv, BV = BV, None
    NS.clear()
    _invalidate_linear()
    if bv is None:
        return
    try:
        changed = _EXEC_SINCE_SAVE or bv.file.modified or bv.file.analysis_changed
        if save and changed and bv.file.has_database and not bv.save_auto_snapshot():
            raise RuntimeError(f"cannot save {_DATABASE_PATH}")
    finally:
        bv.file.close()


def _dirty():
    return BV is not None and bool(_EXEC_SINCE_SAVE or BV.file.modified or BV.file.analysis_changed)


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
    "list_names": _rpc_list_names,
    "list_problems": _rpc_list_problems,
    "list_type_libs": _rpc_list_type_libs,
    "list_signatures": _rpc_list_signatures,
    "get_stack_frame": _rpc_get_stack_frame,
    "xrefs": _rpc_xrefs,
    "xref_tree": _rpc_xref_tree,
    "read_bytes": _rpc_read_bytes,
    "ea_info": _rpc_ea_info,
    "search": _rpc_search,
    "find_next": _rpc_find_next,
    "find_reg_access": _rpc_find_reg_access,
    "eval_expr": _rpc_eval_expr,
    "assemble": _rpc_assemble,
    "export_file": _rpc_export_file,
    "patched_bytes": _rpc_patched_bytes,
    "rename": _mutation(_mut_rename),
    "rename_lvar": _mutation(_mut_rename_lvar),
    "comment": _mutation(_mut_comment),
    "set_type": _mutation(_mut_set_type),
    "upsert_type": _mutation(_mut_upsert_type),
    "delete_type": _mutation(_mut_delete_type),
    "make_code": _mutation(_mut_make_code),
    "make_data": _mutation(_mut_make_data),
    "make_data_ex": _mutation(_mut_make_data_ex),
    "make_string": _mutation(_mut_make_string),
    "make_string_ex": _mutation(_mut_make_string_ex),
    "make_array": _mutation(_mut_make_array),
    "undefine": _mutation(_mut_undefine),
    "make_function": _mutation(_mut_make_function),
    "delete_function": _mutation(_mut_delete_function),
    "edit_function": _mutation(_mut_edit_function),
    "set_func_end": _mutation(_mut_set_func_end),
    "set_operand_repr": _mutation(_mut_set_operand_repr),
    "set_operand_repr_ex": _mutation(_mut_set_operand_repr_ex),
    "rename_stack_var": _mutation(_mut_rename_stack_var),
    "set_stack_var_type": _mutation(_mut_set_stack_var_type),
    "set_sp_delta": _mutation(_mut_set_sp_delta),
    "rename_register": _mutation(_mut_rename_register),
    "set_lvar_type": _mutation(_mut_set_lvar_type),
    "set_lvar_comment": _mutation(_mut_set_lvar_comment),
    "map_lvar": _rpc_map_lvar,
    "unmap_lvar": _rpc_unmap_lvar,
    "force_call_type": _mutation(_mut_force_call_type),
    "reset_decompiler": _rpc_reset_decompiler,
    "copy_pseudo_comments": _mutation(_mut_copy_pseudo_comments),
    "load_type_lib": _mutation(_mut_load_type_lib),
    "apply_signature": _rpc_apply_signature,
    "patch_bytes": _mutation(_mut_patch_bytes),
    "revert_patch": _mutation(_mut_revert_patch),
    "set_item_color": _mutation(_mut_set_item_color),
    "edit_segment": _mutation(_mut_edit_segment),
    "rebase_program": _rpc_rebase_program,
    "reanalyze": _rpc_reanalyze,
    "load_header": _mutation(_mut_load_header),
    "undo": _rpc_undo,
    "redo": _rpc_redo,
    "exec": _rpc_exec,
    "run_script_file": _rpc_run_script_file,
    "save": _rpc_save,
}


if __name__ == "__main__":
    transport.serve(_METHODS, _close, dirty=_dirty)
