"""Tern / omp IDA Pro worker: drives one idalib database over the NDJSON v2 socket protocol.

Launched as `ida_worker.py --socket PATH` (Unix socket) or `ida_worker.py --port-file PATH`
(loopback TCP; the bound port is written atomically to PATH). The supervisor connects, sends
`{"token": $OMP_DISASM_WORKER_TOKEN}` as its first line, then speaks:

Request:  {"id": int, "method": str, "params": dict}
Response: {"id", "ok": true, "result", "dirty": bool} | {"id", "ok": false, "error": {"type", "message"}, "dirty": bool}
(an error from before the method ran has no "dirty")

A dropped connection does not close the database: the supervisor reconnects after a restart.
With no connection for `_ORPHAN_S` the worker saves and exits.
"""

import _thread
import ast
import bisect
import io
import json
import os
import queue
import re
import signal
import socket
import sys
import threading
import time
import traceback
import warnings
from contextlib import redirect_stderr, redirect_stdout


def _listen():
    """Bind the protocol listener before the slow idalib import so the supervisor can connect at once."""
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
        with open(tmp, "w", encoding="utf-8") as f:
            f.write(str(sock.getsockname()[1]))
        os.replace(tmp, args[1])
        return sock
    raise SystemExit("usage: ida_worker.py --socket PATH | --port-file PATH")


_TOKEN = os.environ.pop("OMP_DISASM_WORKER_TOKEN", "")
_listener = _listen()
# Set by SIGTERM: the main loop saves and exits once the running request (if any) finishes.
_terminate = False


def _on_sigterm(signum, frame):
    global _terminate
    _terminate = True


import idapro  # noqa: E402,F401  (loads libidalib before any ida_* module)


def _arm_sigint():
    # idalib resets SIGINT to SIG_DFL on load and again on kernel (re)initialisation (database
    # open, auto-analysis, Hex-Rays init, first decompile). Re-assert Python's handler so the
    # supervisor's timeout/abort SIGINT raises KeyboardInterrupt instead of killing the worker.
    if signal.getsignal(signal.SIGINT) is not signal.default_int_handler:
        signal.signal(signal.SIGINT, signal.default_int_handler)
    # SIGTERM must not kill the worker mid-request or mid-save: it only asks the main loop to
    # save and exit at the next request boundary.
    if signal.getsignal(signal.SIGTERM) is not _on_sigterm:
        signal.signal(signal.SIGTERM, _on_sigterm)


_arm_sigint()
import ida_auto  # noqa: E402
import ida_bytes  # noqa: E402
import ida_dirtree  # noqa: E402
import ida_domain  # noqa: E402
import ida_entry  # noqa: E402
import ida_funcs  # noqa: E402
import ida_gdl  # noqa: E402
import ida_hexrays  # noqa: E402
import ida_ida  # noqa: E402
import ida_idaapi  # noqa: E402
import ida_idp  # noqa: E402
import ida_lines  # noqa: E402
import ida_loader  # noqa: E402
import ida_nalt  # noqa: E402
import ida_name  # noqa: E402
import ida_offset  # noqa: E402
import ida_pro  # noqa: E402
import ida_search  # noqa: E402
import ida_segment  # noqa: E402
import ida_typeinf  # noqa: E402
import ida_ua  # noqa: E402
import ida_xref  # noqa: E402
import idautils  # noqa: E402
from ida_domain import Database  # noqa: E402
from ida_domain.database import IdaCommandOptions  # noqa: E402
from ida_domain.xrefs import XrefType  # noqa: E402

try:
    import ida_kernwin  # noqa: E402
except ImportError:
    ida_kernwin = None

try:
    import ida_undo  # noqa: E402
except ImportError:
    ida_undo = None

try:
    import ida_frame  # noqa: E402
except ImportError:
    ida_frame = None

try:
    import ida_problems  # noqa: E402
except ImportError:
    ida_problems = None

try:
    import ida_expr  # noqa: E402
except ImportError:
    ida_expr = None

try:
    import ida_fpro  # noqa: E402
except ImportError:
    ida_fpro = None

try:
    import ida_struct  # noqa: E402
except ImportError:
    ida_struct = None

try:
    import ida_enum  # noqa: E402
except ImportError:
    ida_enum = None

DB = None
NS = {}
_HAS_HEXRAYS = False

_EXEC_FILE = "<ida-exec>"
_NS_MODULES = tuple(
    m
    for m in (
        ida_bytes,
        ida_funcs,
        ida_name,
        ida_typeinf,
        ida_hexrays,
        ida_segment,
        ida_xref,
        ida_ua,
        ida_nalt,
        ida_auto,
        ida_lines,
        ida_loader,
        ida_gdl,
        ida_offset,
        ida_search,
        ida_frame,
        ida_problems,
        ida_expr,
        ida_fpro,
        idautils,
    )
    if m is not None
)

# IDA 9.5 deprecated the func_t/segment_t pointer APIs (the first call of each prints a
# DeprecationWarning into exec output) for ea-based ones that older IDA lacks; bind once here.
if ida_pro.IDA_SDK_VERSION >= 950:
    _Func = ida_funcs.func_entry_info_t

    def _get_func(ea):
        info = _Func()
        return info if ida_funcs.get_func_entry_info(info, ea) else None

    def _getn_func(n):
        info = _Func()
        return info if ida_funcs.get_func_entry_info_by_num(info, n) else None

    _set_func_cmt = ida_funcs.set_func_cmt_ea

    def _seg_bitness_val(info):
        b = getattr(info, "bitness", None)
        if callable(b):
            b = b()
        if b == 0:
            return 16
        if b == 1:
            return 32
        if b == 2:
            return 64
        if b in (16, 32, 64):
            return int(b)
        return int(DB.bitness) if DB is not None else 64

    def _segments_full():
        """(name, start_ea, end_ea, perm, class, bitness) per segment."""
        info = ida_segment.segment_info_t()
        for n in range(ida_segment.get_segm_qty()):
            if ida_segment.get_segment_info_by_num(info, n):
                ea = info.start_ea
                yield (
                    ida_segment.get_segment_name(ea) or "",
                    int(ea),
                    int(info.end_ea),
                    int(info.get_perm()),
                    ida_segment.get_segment_class(ea) or "",
                    _seg_bitness_val(info),
                )

    def _seg_name_at(ea):
        return ida_segment.get_segment_name(ea) or ""

else:
    _Func = ida_funcs.func_t
    _get_func = ida_funcs.get_func
    _getn_func = ida_funcs.getn_func

    def _set_func_cmt(ea, cmt, repeatable):
        f = ida_funcs.get_func(ea)
        return f is not None and ida_funcs.set_func_cmt(f, cmt, repeatable)

    def _seg_bitness_val(s):
        b = getattr(s, "bitness", None)
        if b == 0:
            return 16
        if b == 1:
            return 32
        if b == 2:
            return 64
        if b in (16, 32, 64):
            return int(b)
        return int(DB.bitness) if DB is not None else 64

    def _segments_full():
        """(name, start_ea, end_ea, perm, class, bitness) per segment."""
        for n in range(ida_segment.get_segm_qty()):
            s = ida_segment.getnseg(n)
            if s is not None:
                yield (
                    ida_segment.get_segm_name(s) or "",
                    int(s.start_ea),
                    int(s.end_ea),
                    int(s.perm),
                    ida_segment.get_segm_class(s) or "",
                    _seg_bitness_val(s),
                )

    def _seg_name_at(ea):
        s = ida_segment.getseg(ea)
        return (ida_segment.get_segm_name(s) or "") if s is not None else ""


def _segments():
    """(name, start_ea, end_ea, perm, class) per segment."""
    for name, start_ea, end_ea, perm, sclass, _bitness in _segments_full():
        yield name, start_ea, end_ea, perm, sclass


# ---------------------------------------------------------------------------
# Caches (invalidated on IDB mutations)
# ---------------------------------------------------------------------------

_LINEAR_INDEX = None  # Cached _LinearIndex instance
_PATCHED_EAS = None  # Cached set[int] of patched EAs


def _invalidate_caches():
    global _LINEAR_INDEX, _PATCHED_EAS
    _LINEAR_INDEX = None
    _PATCHED_EAS = None
    _invalidate_function_lists()


def _invalidate_function_lists():
    global _FUNC_FOLDERS
    _FUNC_FOLDERS = None
    _FUNC_ORDERS.clear()


def _invalidate_linear_cache():
    global _LINEAR_INDEX
    _LINEAR_INDEX = None


def _get_patched_eas():
    global _PATCHED_EAS
    if _PATCHED_EAS is None:
        patched = set()
        db = _db()

        def _visit(ea, fpos, org_val, patch_val):
            patched.add(int(ea))
            return 0

        ida_bytes.visit_patched_bytes(db.minimum_ea, db.maximum_ea, _visit)
        _PATCHED_EAS = patched
    return _PATCHED_EAS


# ---------------------------------------------------------------------------
# Shared helpers (used by RPC handlers and preloaded into the exec namespace)
# ---------------------------------------------------------------------------


def _db():
    if DB is None:
        raise RuntimeError("no IDA database open")
    return DB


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


def _in_range(ea):
    db = _db()
    return db.minimum_ea <= ea < db.maximum_ea


def _parse_ea(value):
    """Parse an int or hex/symbol string into an EA."""
    if isinstance(value, bool):
        raise TypeError(f"invalid address: {value!r}")
    if isinstance(value, int):
        return value
    if isinstance(value, str):
        s = value.strip()
        if s[:2].lower() == "0x":
            return int(s, 16)
        try:
            return int(s, 10)
        except ValueError:
            return resolve(s)
    raise TypeError(f"invalid address: {value!r}")


def resolve(t):
    """Resolve a symbol name, "0x" address string or int ea to an ea."""
    _db()
    if isinstance(t, bool):
        raise TypeError(f"invalid target: {t!r}")
    if isinstance(t, int):
        if not _in_range(t):
            raise LookupError(f"unknown symbol or address: 0x{t:x}")
        return t
    if not isinstance(t, str):
        raise TypeError(f"invalid target: {t!r}")
    s = t.strip()
    if s[:2].lower() == "0x":
        try:
            ea = int(s, 16)
        except ValueError:
            raise LookupError(f"unknown symbol or address: {s}") from None
        if not _in_range(ea):
            raise LookupError(f"unknown symbol or address: {s}")
        return ea
    ea = ida_name.get_name_ea(ida_idaapi.BADADDR, s)
    if ea == ida_idaapi.BADADDR:
        ea = ida_name.get_name_ea(ida_idaapi.BADADDR, "_" + s)
    if ea == ida_idaapi.BADADDR:
        raise LookupError(f"unknown symbol or address: {s}")
    return int(ea)


def func(t):
    """The function containing the target (start_ea, end_ea, size()): func_entry_info_t on IDA 9.5+, func_t before."""
    if isinstance(t, _Func):
        return t
    ea = resolve(t)
    f = _get_func(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    return f


resolve_func = func


def name_of(ea):
    """Name at ea, or its hex address when unnamed."""
    return ida_name.get_name(ea) or _hex(ea)


def _demangle(name):
    if not name:
        return None
    flags = getattr(ida_name, "MNG_SHORT_FORM", 0)
    try:
        dem = ida_name.demangle_name(name, flags)
    except Exception:
        return None
    if dem and dem != name:
        return dem
    return None


def _func_name(ea):
    return ida_funcs.get_func_name(ea) or None


def _file_offset(ea):
    try:
        off = ida_loader.get_fileregion_offset(ea)
    except Exception:
        return None
    if off is None or off < 0:
        return None
    return int(off)


def _asm_lines(f):
    return [
        f"0x{ea:x}  {ida_lines.tag_remove(ida_lines.generate_disasm_line(ea, 0) or '')}"
        for ea in idautils.FuncItems(f.start_ea)
    ]


def asm(t):
    """Disassembly of the function containing the target."""
    return _text(_asm_lines(func(t)))


def pseudocode(t):
    """Hex-Rays pseudocode of the function; falls back to disassembly."""
    f = func(t)
    header = f"// {ida_funcs.get_func_name(f.start_ea)} @ 0x{f.start_ea:x}-0x{f.end_ea:x}"
    try:
        body = _db().pseudocode.decompile(f.start_ea).to_text()
    except Exception as e:
        _arm_sigint()
        return _text([header, f"// decompilation failed: {e}; showing disassembly", *_asm_lines(f)])
    _arm_sigint()
    return _text([header, *body])


# Ordinary-flow xrefs are filtered here: ida_domain 0.5.0's XrefsFlags.NOFLOW alone maps to XREF_ALL.
def _xrefs_to(ea):
    return (x for x in _db().xrefs.to_ea(ea) if x.type != XrefType.ORDINARY_FLOW)


def _xrefs_from(t):
    ea = resolve(t)
    f = _get_func(ea)
    sources = idautils.FuncItems(f.start_ea) if f is not None and f.start_ea == ea else (ea,)
    db = _db()
    for src in sources:
        yield from (x for x in db.xrefs.from_ea(src) if x.type != XrefType.ORDINARY_FLOW)


def _count_xrefs_to(ea):
    """Fast incoming non-flow xref count using ida_xref.xrefblk_t."""
    count = 0
    xb = ida_xref.xrefblk_t()
    ok = xb.first_to(ea, ida_xref.XREF_NOFLOW)
    while ok:
        if xb.type != ida_xref.fl_F:
            count += 1
        ok = xb.next_to()
    return count


def xrefs_to(t):
    """Cross-references to the target: [{"from", "type", "func"}]."""
    return [
        {"from": x.from_ea, "type": x.type.name, "func": _func_name(x.from_ea)}
        for x in _xrefs_to(resolve(t))
    ]


def xrefs_from(t):
    """Cross-references from the target (whole body for a function start): [{"to", "type", "func"}]."""
    return [{"to": x.to_ea, "type": x.type.name, "func": _func_name(x.to_ea)} for x in _xrefs_from(t)]


def _unique(names):
    return list(dict.fromkeys(n for n in names if n))


def callers(t):
    """Unique names of functions with code references to the target."""
    return _unique(_func_name(x.from_ea) for x in _xrefs_to(resolve(t)) if x.is_code)


def _callee_name(x, own):
    if x.is_code:
        target = _get_func(x.to_ea)
        if target is None:
            return name_of(x.to_ea) if x.is_call else None
        if target.start_ea == own.start_ea or (not x.is_call and target.start_ea != x.to_ea):
            return None
        return ida_funcs.get_func_name(target.start_ea)
    # Indirect calls through import pointers (e.g. PE `call [__imp_X]`) only carry a data xref.
    insn = ida_ua.insn_t()
    if ida_ua.decode_insn(insn, x.from_ea) and ida_idp.is_call_insn(insn):
        return name_of(x.to_ea)
    return None


def callees(t):
    """Unique names of functions called (or tail-jumped to) from the function body."""
    f = func(t)
    return _unique(_callee_name(x, f) for x in _xrefs_from(f.start_ea))


def _funcs():
    _db()
    return (f for f in map(_getn_func, range(ida_funcs.get_func_qty())) if f is not None)


def functions(pattern=None):
    """[(ea, name)] of all functions, optionally filtered by case-insensitive regex."""
    rx = _regex(pattern)
    out = []
    for f in _funcs():
        name = ida_funcs.get_func_name(f.start_ea)
        if rx is None or rx.search(name):
            out.append((f.start_ea, name))
    return out


def strings(pattern=None):
    """[(ea, text)] of all strings, optionally filtered by case-insensitive regex."""
    rx = _regex(pattern)
    out = []
    for item in _db().strings.get_all():
        raw = ida_bytes.get_strlit_contents(item.address, item.length, item.internal_type) or b""
        s = raw.decode("utf-8", "replace")
        if rx is None or rx.search(s):
            out.append((item.address, s))
    return out


def imports(pattern=None):
    """[(ea, module, name)] of all imports, regex-filtered on "module!name"."""
    rx = _regex(pattern)
    out = []
    for imp in _db().imports.get_all_imports():
        name = imp.name or f"#{imp.ordinal}"
        if rx is None or rx.search(f"{imp.module_name}!{name}"):
            out.append((imp.address, imp.module_name, name))
    return out


def read_bytes(t, size):
    """Raw bytes at the target."""
    return ida_bytes.get_bytes(resolve(t), int(size)) or b""


def hexdump(t, size=64):
    """Classic 16-bytes-per-line hex dump at the target."""
    ea = resolve(t)
    data = ida_bytes.get_bytes(ea, int(size)) or b""
    lines = []
    for off in range(0, len(data), 16):
        chunk = data[off : off + 16]
        hexpart = " ".join(f"{b:02x}" for b in chunk)
        ascii_part = "".join(chr(b) if 32 <= b < 127 else "." for b in chunk)
        lines.append(f"0x{ea + off:x}  {hexpart:<47}  |{ascii_part}|")
    return _text(lines)


def rename(t, name):
    """Rename the target; returns {"ea", "old", "new"}."""
    ea = resolve(t)
    old = ida_name.get_name(ea)
    if not ida_name.set_name(ea, name, ida_name.SN_CHECK | ida_name.SN_NOWARN):
        raise ValueError(f"rename failed at 0x{ea:x}")
    _mark_cfunc_dirty_if_needed(ea)
    return {"ea": _hex(ea), "old": old, "new": ida_name.get_name(ea)}


def comment(t, text, repeatable=False):
    """Set a (repeatable) comment at the target, and the function comment at a function start."""
    ea = resolve(t)
    rpt = bool(repeatable)
    if not ida_bytes.set_cmt(ea, text, rpt):
        raise ValueError(f"comment failed at 0x{ea:x}")
    f = _get_func(ea)
    if f is not None and f.start_ea == ea:
        _set_func_cmt(ea, text, rpt)
    return {"ea": _hex(ea)}


def set_type(t, decl):
    """Apply a C declaration to the target; returns {"ea", "type"}."""
    ea = resolve(t)
    d = decl.strip()
    if not d.endswith(";"):
        d += ";"
    tif = ida_typeinf.tinfo_t()
    parsed = ida_typeinf.parse_decl(tif, None, d, ida_typeinf.PT_SIL)
    if parsed is None or parsed is False:
        raise ValueError(f"cannot parse declaration: {decl}")
    if not ida_typeinf.apply_tinfo(ea, tif, ida_typeinf.TINFO_DEFINITE):
        raise ValueError(f"cannot apply type at 0x{ea:x}")
    _mark_cfunc_dirty_if_needed(ea)
    return {"ea": _hex(ea), "type": str(tif)}


def make_function(t):
    """Create a function at the target; returns {"ea", "name"}."""
    ea = resolve(t)
    if not ida_funcs.add_func(ea):
        raise ValueError(f"cannot create function at 0x{ea:x}")
    ida_auto.auto_wait()
    _arm_sigint()
    _invalidate_linear_cache()
    return {"ea": _hex(ea), "name": ida_funcs.get_func_name(ea)}


def help_ida():
    """One line per preloaded helper."""
    return "\n".join(
        [
            "db: ida_domain Database; modules: ida_domain, " + ", ".join(m.__name__ for m in _NS_MODULES),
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
    help_ida,
)


_DEFCOLOR = 0xFFFFFFFF


def _bgr_to_rgb(bgr):
    """Convert an IDA 0xBBGGRR item/func color to 0xRRGGBB, or None if DEFCOLOR."""
    if bgr is None:
        return None
    v = int(bgr) & 0xFFFFFFFF
    if v == _DEFCOLOR:
        return None
    r = v & 0xFF
    g = (v >> 8) & 0xFF
    b = (v >> 16) & 0xFF
    return (r << 16) | (g << 8) | b


def _rgb_to_bgr(rgb):
    """Convert a 0xRRGGBB color (or None) to IDA's 0xBBGGRR (or DEFCOLOR)."""
    if rgb is None:
        return _DEFCOLOR
    v = int(rgb) & 0xFFFFFFFF
    if v == _DEFCOLOR:
        return _DEFCOLOR
    r = (v >> 16) & 0xFF
    g = (v >> 8) & 0xFF
    b = v & 0xFF
    return (b << 16) | (g << 8) | r


def _get_item_color_rgb(ea):
    try:
        return _bgr_to_rgb(ida_nalt.get_item_color(ea))
    except Exception:
        return None


def _func_flags(f):
    if f is None:
        return 0
    gf = getattr(f, "get_flags", None)
    if callable(gf):
        try:
            return int(gf())
        except Exception:
            pass
    return int(getattr(f, "flags", 0))


def _bool_attr(obj, name):
    val = getattr(obj, name, False)
    if callable(val):
        try:
            return bool(val())
        except Exception:
            return False
    return bool(val)


def _parse_type_decl(decl):
    """Parse a C declaration or bare type name into an ida_typeinf.tinfo_t."""
    d = (decl or "").strip()
    if not d:
        raise ValueError("empty type declaration")
    til = ida_typeinf.get_idati()
    pt_sil = getattr(ida_typeinf, "PT_SIL", 1)
    # Try direct declaration first, then synthetic variable declaration for bare types like "int *"
    candidates = [d if d.endswith(";") else d + ";"]
    if not d.endswith(";"):
        candidates.append(f"{d} _tern_var;")
    for cand in candidates:
        tif = ida_typeinf.tinfo_t()
        try:
            parsed = ida_typeinf.parse_decl(tif, til, cand, pt_sil)
            if parsed is not None and parsed is not False and not tif.empty():
                return tif
        except Exception:
            pass
    # Also try looking up a named local type directly
    tif = ida_typeinf.tinfo_t()
    if til is not None and tif.get_named_type(til, d.rstrip(";").strip()):
        return tif
    raise ValueError(f"cannot parse type declaration: {decl}")


def _resolve_type_tid(name):
    """Resolve a struct/union/enum name to its TID, supporting IDA 9.x tinfo and legacy modules."""
    n = (name or "").strip()
    if not n:
        return ida_idaapi.BADADDR
    if hasattr(ida_typeinf, "get_named_type_tid"):
        try:
            tid = ida_typeinf.get_named_type_tid(n)
            if tid != ida_idaapi.BADADDR:
                return int(tid)
        except Exception:
            pass
    if ida_struct is not None and hasattr(ida_struct, "get_struc_id"):
        try:
            sid = ida_struct.get_struc_id(n)
            if sid != ida_idaapi.BADADDR:
                return int(sid)
        except Exception:
            pass
    if ida_enum is not None and hasattr(ida_enum, "get_enum"):
        try:
            eid = ida_enum.get_enum(n)
            if eid != ida_idaapi.BADADDR:
                return int(eid)
        except Exception:
            pass
    return ida_idaapi.BADADDR


def _mark_cfunc_dirty_if_needed(ea):
    if _HAS_HEXRAYS:
        try:
            f = _get_func(ea)
            target_ea = f.start_ea if f is not None else ea
            ida_hexrays.mark_cfunc_dirty(target_ea)
        except Exception:
            pass


# ---------------------------------------------------------------------------
# Color-tag parser & semantic tokenizer (Disassembly + Hex-Rays Pseudocode)
# ---------------------------------------------------------------------------


def _as_char(v):
    """Convert an IDA COLOR_* int or SCOLOR_* 1-char str to a 1-char str."""
    if v is None:
        return None
    if isinstance(v, int):
        return chr(v)
    return str(v)


def _tag_char(name):
    """Look up an IDA color tag constant as a 1-char str, preferring SCOLOR_*."""
    val = getattr(ida_lines, "S" + name, None)
    if val is None:
        val = getattr(ida_lines, name, None)
    return _as_char(val)


def _strip_ctrl(text):
    """Strip any stray ASCII control bytes (< 0x20 except tab) from emitted token text."""
    if not text:
        return ""
    if all(ord(c) >= 0x20 or c == "\t" for c in text):
        return text
    return "".join(c for c in text if ord(c) >= 0x20 or c == "\t")


_C_ON = _tag_char("COLOR_ON") or "\x01"
_C_OFF = _tag_char("COLOR_OFF") or "\x02"
_C_ESC = _tag_char("COLOR_ESC") or "\x03"
_C_INV = _tag_char("COLOR_INV") or "\x04"
_C_ADDR = _tag_char("COLOR_ADDR") or "("
_C_ADDR_EXPR = _tag_char("COLOR_ADDR_EXPR")
_C_SEMSPAN = _tag_char("COLOR_SEMSPAN") or _tag_char("COLOR_GROUP")
_C_ADDR_SIZE = int(getattr(ida_lines, "COLOR_ADDR_SIZE", 16))
_C_FG_MAX = int(getattr(ida_lines, "COLOR_FG_MAX", 40))

_OPND_COLOR_TO_IDX = {}
for _op_i in range(8):
    _op_ch = _tag_char(f"COLOR_OPND{_op_i + 1}")
    if _op_ch is not None:
        _OPND_COLOR_TO_IDX[_op_ch] = _op_i

_COLOR_TAG_BY_NAME = {}
for _name in (
    "COLOR_DEFAULT",
    "COLOR_REGCMT",
    "COLOR_RPTCMT",
    "COLOR_AUTOCMT",
    "COLOR_INSN",
    "COLOR_DATNAME",
    "COLOR_DNAME",
    "COLOR_DEMNAME",
    "COLOR_SYMBOL",
    "COLOR_CHAR",
    "COLOR_STRING",
    "COLOR_NUMBER",
    "COLOR_VOIDOP",
    "COLOR_CREF",
    "COLOR_DREF",
    "COLOR_CREFTAIL",
    "COLOR_DREFTAIL",
    "COLOR_ERROR",
    "COLOR_PREFIX",
    "COLOR_BINPREF",
    "COLOR_EXTRA",
    "COLOR_ALTOP",
    "COLOR_HIDNAME",
    "COLOR_LIBNAME",
    "COLOR_LOCNAME",
    "COLOR_CODNAME",
    "COLOR_ASMDIR",
    "COLOR_MACRO",
    "COLOR_DSTR",
    "COLOR_DCHAR",
    "COLOR_DNUM",
    "COLOR_KEYWORD",
    "COLOR_REG",
    "COLOR_IMPNAME",
    "COLOR_SEGNAME",
    "COLOR_UNKNAME",
    "COLOR_CNAME",
    "COLOR_UNAME",
    "COLOR_COLLAPSED",
    "COLOR_VAR",
    "COLOR_TYPE",
    "COLOR_NAME",
    "COLOR_ATTR",
    "COLOR_TNUM",
    "COLOR_CMT",
    "COLOR_ARGLOC",
    "COLOR_ARGNAME",
    "COLOR_PRAGMA",
):
    _ch = _tag_char(_name)
    if _ch is not None:
        _COLOR_TAG_BY_NAME[_name] = _ch

_COMMENT_COLORS = {
    _COLOR_TAG_BY_NAME[k]
    for k in ("COLOR_REGCMT", "COLOR_RPTCMT", "COLOR_AUTOCMT")
    if k in _COLOR_TAG_BY_NAME
}
_SYMBOL_REF_COLORS = {
    _COLOR_TAG_BY_NAME[k]
    for k in (
        "COLOR_DATNAME",
        "COLOR_DNAME",
        "COLOR_DEMNAME",
        "COLOR_CREF",
        "COLOR_DREF",
        "COLOR_CREFTAIL",
        "COLOR_DREFTAIL",
        "COLOR_LIBNAME",
        "COLOR_LOCNAME",
        "COLOR_CODNAME",
        "COLOR_CNAME",
        "COLOR_UNAME",
        "COLOR_UNKNAME",
        "COLOR_HIDNAME",
    )
    if k in _COLOR_TAG_BY_NAME
}
# In Hex-Rays pseudocode, COLOR_HIDNAME == COLOR_TYPE (23) and COLOR_LIBNAME (24) is used
# for local variables and `// reg` comments, so exclude them from generic symbol refs.
_PSEUDO_SYMBOL_COLORS = {
    _COLOR_TAG_BY_NAME[k]
    for k in (
        "COLOR_DATNAME",
        "COLOR_DNAME",
        "COLOR_DEMNAME",
        "COLOR_CREF",
        "COLOR_DREF",
        "COLOR_CREFTAIL",
        "COLOR_DREFTAIL",
        "COLOR_LOCNAME",
        "COLOR_CODNAME",
        "COLOR_CNAME",
        "COLOR_UNAME",
        "COLOR_UNKNAME",
    )
    if k in _COLOR_TAG_BY_NAME
}
_STRING_COLORS = {
    _COLOR_TAG_BY_NAME[k]
    for k in ("COLOR_CHAR", "COLOR_STRING", "COLOR_DSTR", "COLOR_DCHAR")
    if k in _COLOR_TAG_BY_NAME
}
_NUMBER_COLORS = {
    _COLOR_TAG_BY_NAME[k]
    for k in ("COLOR_NUMBER", "COLOR_DNUM")
    if k in _COLOR_TAG_BY_NAME
}
_DIRECTIVE_COLORS = {
    _COLOR_TAG_BY_NAME[k]
    for k in ("COLOR_ASMDIR", "COLOR_MACRO", "COLOR_SEGNAME", "COLOR_PREFIX")
    if k in _COLOR_TAG_BY_NAME
}

_ASM_BRANCH_MNEMONICS = frozenset(
    {
        "jmp", "je", "jne", "jz", "jnz", "ja", "jae", "jb", "jbe", "jg", "jge", "jl", "jle",
        "jo", "jno", "js", "jns", "jp", "jnp", "jpe", "jpo", "jc", "jnc", "jcxz", "jecxz", "jrcxz",
        "loop", "loope", "loopne", "loopz", "loopnz",
        "call", "ret", "retn", "retf", "iret", "iretd", "iretq", "syscall", "sysret", "sysenter",
        "sysexit", "int", "int3", "into", "ud2", "hlt",
        "b", "bl", "blr", "br", "bx", "blx", "cbz", "cbnz", "tbz", "tbnz", "svc", "hvc", "smc",
        "eret", "retaa", "retab", "blraa", "blrab", "braa", "brab",
        "beq", "bne", "blt", "bge", "bltu", "bgeu", "bgt", "ble", "bgtz", "blez", "bltz", "bgez",
        "jal", "jalr", "jr", "j", "ecall", "ebreak", "bal", "bctr", "bctrl", "blr", "sc",
    }
)
_ASM_MNEMONICS = frozenset(
    {
        "mov", "movzx", "movsx", "movsxd", "movabs", "movsb", "movsw", "movsd", "movsq", "movss",
        "movaps", "movups", "movdqa", "movdqu", "movq", "movd", "cmove", "cmovne", "cmovz", "cmovnz",
        "cmova", "cmovae", "cmovb", "cmovbe", "cmovg", "cmovge", "cmovl", "cmovle", "cmovs", "cmovns",
        "lea", "push", "pop", "pusha", "popa", "pushad", "popad", "pushf", "popf", "pushfq", "popfq",
        "add", "adc", "sub", "sbb", "inc", "dec", "neg", "mul", "imul", "div", "idiv",
        "and", "or", "xor", "not", "shl", "shr", "sal", "sar", "rol", "ror", "rcl", "rcr", "shld", "shrd",
        "cmp", "test", "bt", "bts", "btr", "btc", "bsf", "bsr", "bswap", "xchg", "cmpxchg", "xadd",
        "nop", "leave", "enter", "cdq", "cqo", "cdqe", "cwde", "cbw", "cwd",
        "sete", "setne", "setz", "setnz", "seta", "setae", "setb", "setbe", "setg", "setge", "setl", "setle",
        "stosb", "stosw", "stosd", "stosq", "lodsb", "lodsw", "lodsd", "lodsq", "scasb", "scasw", "scasd", "scasq",
        "cmpsb", "cmpsw", "cmpsd", "cmpsq", "rep", "repe", "repz", "repne", "repnz", "lock", "endbr64", "endbr32",
        "xorps", "xorpd", "pxor", "por", "pand", "pandn", "addss", "addsd", "subss", "subsd", "mulss", "mulsd",
        "divss", "divsd", "ucomiss", "ucomisd", "comiss", "comisd", "cvtsi2ss", "cvtsi2sd", "cvttss2si", "cvttsd2si",
        "ldr", "ldrb", "ldrh", "ldrsb", "ldrsh", "ldrsw", "ldp", "ldur", "ldxr", "ldar",
        "str", "strb", "strh", "stp", "stur", "stxr", "stlr",
        "adr", "adrp", "movz", "movk", "movn", "mvn", "madd", "msub", "udiv", "sdiv", "lsl", "lsr", "asr",
        "and", "ands", "orr", "orn", "eor", "eon", "bic", "bics", "tst", "cmn", "csel", "csinc", "csinv", "csneg",
        "cset", "csetm", "sxtw", "sxtb", "sxth", "uxtb", "uxth", "ubfm", "sbfm", "bfm", "extr", "pacibsp", "autibsp",
        "li", "la", "lw", "ld", "sw", "sd", "lb", "lbu", "lh", "lhu", "sb", "sh", "addi", "addiw", "auipc", "lui",
    }
) | _ASM_BRANCH_MNEMONICS
_ASM_DIRECTIVES = frozenset(
    {
        "db", "dw", "dd", "dq", "dt", "do", "dy", "dz", "unicode",
        "public", "extrn", "extern", "proc", "endp", "ends", "end",
        "align", "segment", "assume", "struc", "enum", "equ", "dup", "org", "include", "model",
    }
)
_ASM_KEYWORDS = frozenset(
    {
        "ptr", "byte", "word", "dword", "qword", "oword", "tbyte", "fword",
        "xmmword", "ymmword", "zmmword", "short", "near", "far", "offset",
        "large", "small", "flat", "rel", "abs",
    }
)
_ASM_REGISTERS = frozenset(
    {
        "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rbp", "rsp", "rip",
        "eax", "ebx", "ecx", "edx", "esi", "edi", "ebp", "esp", "eip",
        "ax", "bx", "cx", "dx", "si", "di", "bp", "sp", "ip",
        "al", "bl", "cl", "dl", "ah", "bh", "ch", "dh", "sil", "dil", "bpl", "spl",
        "cs", "ds", "es", "fs", "gs", "ss", "eflags", "rflags",
        "lr", "pc", "xzr", "wzr", "fp", "cpsr", "spsr", "nzcv", "sp_el0",
        "zero", "ra", "gp", "tp", "s0", "s1",
    }
    | {f"r{i}{suf}" for i in range(8, 16) for suf in ("", "d", "w", "b")}
    | {f"{p}{i}" for p in ("xmm", "ymm", "zmm") for i in range(32)}
    | {f"mm{i}" for i in range(8)}
    | {f"st{i}" for i in range(8)}
    | {f"k{i}" for i in range(8)}
    | {f"{p}{i}" for p in ("x", "w", "v", "q", "d", "s", "h", "b") for i in range(32)}
    | {f"r{i}" for i in range(16)}
    | {f"cr{i}" for i in range(16)}
    | {f"dr{i}" for i in range(8)}
    | {f"a{i}" for i in range(8)}
    | {f"t{i}" for i in range(7)}
    | {f"s{i}" for i in range(12)}
)

_C_KEYWORDS = frozenset(
    {
        "if",
        "else",
        "for",
        "while",
        "do",
        "switch",
        "case",
        "default",
        "break",
        "continue",
        "return",
        "goto",
        "sizeof",
        "struct",
        "union",
        "enum",
        "typedef",
        "const",
        "volatile",
        "static",
        "extern",
        "register",
        "inline",
        "restrict",
        "auto",
        "true",
        "false",
        "NULL",
        "nullptr",
    }
)
_C_TYPE_WORDS = frozenset(
    {
        "void",
        "bool",
        "_Bool",
        "char",
        "short",
        "int",
        "long",
        "signed",
        "unsigned",
        "float",
        "double",
        "int8_t",
        "uint8_t",
        "int16_t",
        "uint16_t",
        "int32_t",
        "uint32_t",
        "int64_t",
        "uint64_t",
        "size_t",
        "ssize_t",
        "ptrdiff_t",
        "intptr_t",
        "uintptr_t",
        "__int8",
        "__int16",
        "__int32",
        "__int64",
        "__int128",
        "_BYTE",
        "_WORD",
        "_DWORD",
        "_QWORD",
        "_OWORD",
        "BYTE",
        "WORD",
        "DWORD",
        "QWORD",
        "BOOL",
        "HANDLE",
        "PVOID",
        "LPVOID",
        "__fastcall",
        "__cdecl",
        "__stdcall",
        "__thiscall",
        "__usercall",
        "__userpurge",
        "__noreturn",
    }
)

_HEX_LIT_RE = re.compile(r"^(?:0x[0-9a-fA-F]+|[0-9][0-9a-fA-F]*[hH])$")
_PSEUDO_CHUNK_RE = re.compile(
    r'("(?:\\.|[^"\\])*"|\'(?:\\.|[^\'\\])*\'|0x[0-9a-fA-F]+[uUlL]*|\b[0-9]+[uUlL]*\b|[A-Za-z_][A-Za-z0-9_]*|::|->|<<|>>|<=|>=|==|!=|&&|\|\||\s+|.)'
)
_ASM_CHUNK_RE = re.compile(
    r'("(?:\\.|[^"\\])*"|\'(?:\\.|[^\'\\])*\'|0x[0-9a-fA-F]+\b|\b[0-9][0-9a-fA-F]*[hH]\b|\b[0-9]+\b|[A-Za-z_.@?$][A-Za-z0-9_.@?$]*|\s+|.)'
)
_ASM_PUNCT_CHARS = frozenset("[](),+-*:{}#!=")


def _skip_tag_header(tagged, i, default_skip=2):
    """Step over an IDA color tag header starting at `tagged[i]` using tag_skipcode."""
    try:
        skip = int(ida_lines.tag_skipcode(tagged[i:]))
        if skip >= 2:
            return skip
    except Exception:
        pass
    return default_skip


def _iter_color_spans(tagged):
    """Yield (text, color_tag, anchor_val_or_None, op_index_or_None) spans from an IDA color-tagged line."""
    if not tagged:
        return
    n = len(tagged)
    i = 0
    stack = []
    op_stack = []
    anchor = None
    buf = []
    cur_color = None
    cur_anchor = None
    cur_op = None

    def _flush():
        if buf:
            text = _strip_ctrl("".join(buf))
            buf.clear()
            if text:
                yield (text, cur_color, cur_anchor, cur_op)

    while i < n:
        ch = tagged[i]
        if ch == _C_ON and i + 1 < n:
            code = tagged[i + 1]
            if code == _C_ADDR:
                yield from _flush()
                hex_start = i + 2
                hex_end = hex_start + _C_ADDR_SIZE
                raw_hex = tagged[hex_start:hex_end]
                try:
                    anchor = int(raw_hex, 16) if len(raw_hex) == _C_ADDR_SIZE else None
                except ValueError:
                    anchor = None
                i += _skip_tag_header(tagged, i, 2 + _C_ADDR_SIZE)
                continue
            if code == _C_SEMSPAN:
                yield from _flush()
                i += _skip_tag_header(tagged, i, 3)
                continue
            if code in _OPND_COLOR_TO_IDX:
                yield from _flush()
                op_stack.append(_OPND_COLOR_TO_IDX[code])
                i += 2
                continue
            if code == _C_ADDR_EXPR or ord(code) >= _C_FG_MAX:
                # Non-visual structural markers (COLOR_ADDR_EXPR, etc.)
                i += _skip_tag_header(tagged, i, 2)
                continue
            yield from _flush()
            stack.append(code)
            i += 2
            continue
        if ch == _C_OFF and i + 1 < n:
            code = tagged[i + 1]
            if code == _C_ADDR:
                yield from _flush()
                anchor = None
                i += 2
                continue
            if code == _C_SEMSPAN:
                yield from _flush()
                i += 2
                continue
            if code in _OPND_COLOR_TO_IDX:
                yield from _flush()
                op_val = _OPND_COLOR_TO_IDX[code]
                if op_stack and op_stack[-1] == op_val:
                    op_stack.pop()
                elif op_val in op_stack:
                    op_stack.remove(op_val)
                i += 2
                continue
            if code == _C_ADDR_EXPR or ord(code) >= _C_FG_MAX:
                i += 2
                continue
            yield from _flush()
            if stack and stack[-1] == code:
                stack.pop()
            elif code in stack:
                stack.remove(code)
            i += 2
            continue
        if ch == _C_ESC and i + 1 < n:
            lit = tagged[i + 1]
            if ord(lit) >= 0x20 or lit == "\t":
                active_color = stack[-1] if stack else None
                active_op = op_stack[-1] if op_stack else None
                if not buf:
                    cur_color = active_color
                    cur_anchor = anchor
                    cur_op = active_op
                elif active_color != cur_color or anchor != cur_anchor or active_op != cur_op:
                    yield from _flush()
                    cur_color = active_color
                    cur_anchor = anchor
                    cur_op = active_op
                buf.append(lit)
            i += 2
            continue
        if ch == _C_INV:
            i += 1
            continue
        if ord(ch) < 0x20 and ch != "\t":
            i += 1
            continue
        active_color = stack[-1] if stack else None
        active_op = op_stack[-1] if op_stack else None
        if not buf:
            cur_color = active_color
            cur_anchor = anchor
            cur_op = active_op
        elif active_color != cur_color or anchor != cur_anchor or active_op != cur_op:
            yield from _flush()
            cur_color = active_color
            cur_anchor = anchor
            cur_op = active_op
        buf.append(ch)
        i += 1
    yield from _flush()


def _resolve_symbol_target(text):
    """Best-effort symbol/address lookup for clickable disassembly/pseudocode tokens."""
    s = text.strip()
    if not s:
        return None
    if _HEX_LIT_RE.match(s):
        try:
            val = int(s[:-1], 16) if s.endswith(("h", "H")) else int(s, 16)
            if _in_range(val):
                return val
        except ValueError:
            pass
        return None
    # Strip common IDA operand prefixes like "short ", "near ptr ", "offset "
    for prefix in ("short ", "near ptr ", "far ptr ", "offset ", "cs:", "ds:", "es:", "fs:", "gs:"):
        if s.startswith(prefix):
            s = s[len(prefix) :].strip()
    ea = ida_name.get_name_ea(ida_idaapi.BADADDR, s)
    if ea != ida_idaapi.BADADDR:
        return int(ea)
    return None


def _is_branch_mnemonic(text):
    low = text.strip().lower()
    return low in _ASM_BRANCH_MNEMONICS or low.startswith("b.")


def _tokenize_disasm_plain(text, is_first_token=False, is_branch=False):
    """Smart sub-tokenizer for untagged/default disassembly text."""
    out = []
    seen_head = not is_first_token
    for m in _ASM_CHUNK_RE.finditer(text):
        part = _strip_ctrl(m.group(0))
        if not part:
            continue
        if part.isspace():
            out.append({"text": part, "kind": "plain"})
            continue
        if part[0] in ('"', "'"):
            out.append({"text": part, "kind": "string_lit"})
            seen_head = True
            continue
        if part[0].isdigit():
            target = _resolve_symbol_target(part)
            if target is not None:
                out.append({"text": part, "kind": "address", "target": target})
            else:
                out.append({"text": part, "kind": "immediate"})
            seen_head = True
            continue
        if len(part) == 1 and part in _ASM_PUNCT_CHARS:
            out.append({"text": part, "kind": "punctuation"})
            continue
        low = part.lower()
        if low in _ASM_DIRECTIVES:
            out.append({"text": part, "kind": "directive"})
            seen_head = True
            continue
        if not seen_head and (_is_branch_mnemonic(part) or low in _ASM_MNEMONICS):
            kind = "branch_mnemonic" if (is_branch or _is_branch_mnemonic(part)) else "mnemonic"
            out.append({"text": part, "kind": kind})
            seen_head = True
            continue
        if low in _ASM_KEYWORDS:
            out.append({"text": part, "kind": "keyword"})
            seen_head = True
            continue
        if low in _ASM_REGISTERS:
            out.append({"text": part, "kind": "register", "ident": f"reg:{low}"})
            seen_head = True
            continue
        target = _resolve_symbol_target(part)
        if target is not None:
            out.append({"text": part, "kind": "symbol", "target": target, "ident": f"sym:{part}"})
            seen_head = True
            continue
        out.append({"text": part, "kind": "plain"})
        seen_head = True
    return out


def _assign_fallback_op_indices(tokens):
    """Fallback operand indexing by commas after mnemonic when COLOR_OPND* tags were absent."""
    if any("op_index" in t for t in tokens):
        return
    seen_mnem = False
    cur_op = 0
    depth = 0
    for tok in tokens:
        txt = tok["text"]
        kind = tok["kind"]
        if not seen_mnem:
            if kind in ("mnemonic", "branch_mnemonic", "directive"):
                seen_mnem = True
            continue
        if txt.isspace():
            continue
        if txt in ("[", "(", "{"):
            depth += 1
            tok["op_index"] = cur_op
            continue
        if txt in ("]", ")", "}"):
            tok["op_index"] = cur_op
            depth = max(0, depth - 1)
            continue
        if txt == "," and depth == 0:
            cur_op += 1
            continue
        tok["op_index"] = cur_op


def _tokenize_disasm_tagged(tagged, is_branch=False):
    """Parse an IDA color-tagged disassembly line into (tokens, inline_comment)."""
    tokens = []
    comment_parts = []
    in_comment = False
    c_insn = _COLOR_TAG_BY_NAME.get("COLOR_INSN")
    c_reg = _COLOR_TAG_BY_NAME.get("COLOR_REG")
    c_imp = _COLOR_TAG_BY_NAME.get("COLOR_IMPNAME")
    c_loc = _COLOR_TAG_BY_NAME.get("COLOR_LOCNAME")
    c_sym = _COLOR_TAG_BY_NAME.get("COLOR_SYMBOL")
    c_kw = _COLOR_TAG_BY_NAME.get("COLOR_KEYWORD")
    c_default = _COLOR_TAG_BY_NAME.get("COLOR_DEFAULT")

    def _tag_op(tok_or_list, op_idx):
        if op_idx is None:
            return
        if isinstance(tok_or_list, dict):
            if not tok_or_list["text"].isspace():
                tok_or_list["op_index"] = op_idx
        else:
            for t in tok_or_list:
                if not t["text"].isspace():
                    t["op_index"] = op_idx

    for text, color, anchor, op_idx in _iter_color_spans(tagged):
        if not text:
            continue
        if in_comment or color in _COMMENT_COLORS:
            in_comment = True
            cleaned = text.lstrip()
            if cleaned.startswith(";"):
                cleaned = cleaned[1:].strip()
            else:
                cleaned = cleaned.strip()
            if cleaned:
                comment_parts.append(cleaned)
            continue

        anchor_ea = int(anchor) if (anchor is not None and _in_range(anchor)) else None

        if color == c_insn:
            kind = "branch_mnemonic" if (is_branch or _is_branch_mnemonic(text)) else "mnemonic"
            tok = {"text": text, "kind": kind}
            _tag_op(tok, op_idx)
            tokens.append(tok)
        elif color == c_reg:
            tok = {"text": text, "kind": "register"}
            key = text.strip().lower()
            if key:
                tok["ident"] = f"reg:{key}"
            _tag_op(tok, op_idx)
            tokens.append(tok)
        elif color == c_imp:
            tok = {"text": text, "kind": "import"}
            target = _resolve_symbol_target(text) or anchor_ea
            if target is not None:
                tok["target"] = target
            key = text.strip()
            if key:
                tok["ident"] = f"sym:{key}"
            _tag_op(tok, op_idx)
            tokens.append(tok)
        elif color == c_loc:
            tok = {"text": text, "kind": "label"}
            target = _resolve_symbol_target(text) or anchor_ea
            if target is not None:
                tok["target"] = target
            key = text.strip()
            if key:
                tok["ident"] = f"sym:{key}"
            _tag_op(tok, op_idx)
            tokens.append(tok)
        elif color in _SYMBOL_REF_COLORS:
            tok = {"text": text, "kind": "symbol"}
            target = _resolve_symbol_target(text) or anchor_ea
            if target is not None:
                tok["target"] = target
            key = text.strip()
            if key:
                tok["ident"] = f"sym:{key}"
            _tag_op(tok, op_idx)
            tokens.append(tok)
        elif color in _NUMBER_COLORS:
            target = _resolve_symbol_target(text)
            kind = "address" if target is not None else "immediate"
            tok = {"text": text, "kind": kind}
            if target is not None:
                tok["target"] = target
            _tag_op(tok, op_idx)
            tokens.append(tok)
        elif color in _STRING_COLORS:
            tok = {"text": text, "kind": "string_lit"}
            _tag_op(tok, op_idx)
            tokens.append(tok)
        elif color in _DIRECTIVE_COLORS:
            tok = {"text": text, "kind": "directive"}
            _tag_op(tok, op_idx)
            tokens.append(tok)
        elif color == c_kw:
            tok = {"text": text, "kind": "keyword"}
            _tag_op(tok, op_idx)
            tokens.append(tok)
        elif color == c_sym:
            tok = {"text": text, "kind": "punctuation"}
            _tag_op(tok, op_idx)
            tokens.append(tok)
        elif color is None or color == c_default:
            if text.isspace():
                tokens.append({"text": text, "kind": "plain"})
            elif ";" in text:
                before, _, after = text.partition(";")
                if before:
                    is_first = not any(not t["text"].isspace() for t in tokens)
                    sub = _tokenize_disasm_plain(before, is_first_token=is_first, is_branch=is_branch)
                    _tag_op(sub, op_idx)
                    tokens.extend(sub)
                in_comment = True
                after_clean = after.strip()
                if after_clean:
                    comment_parts.append(after_clean)
            else:
                is_first = not any(not t["text"].isspace() for t in tokens)
                sub = _tokenize_disasm_plain(text, is_first_token=is_first, is_branch=is_branch)
                _tag_op(sub, op_idx)
                tokens.extend(sub)
        else:
            if text.isspace():
                tokens.append({"text": text, "kind": "plain"})
            else:
                is_first = not any(not t["text"].isspace() for t in tokens)
                sub = _tokenize_disasm_plain(text, is_first_token=is_first, is_branch=is_branch)
                _tag_op(sub, op_idx)
                tokens.extend(sub)

    # Trim trailing whitespace tokens left behind after stripping inline comment
    while tokens and tokens[-1]["kind"] == "plain" and tokens[-1]["text"].isspace():
        tokens.pop()

    _assign_fallback_op_indices(tokens)
    inline_cmt = "; ".join(comment_parts).strip() or None
    return tokens, inline_cmt


# ---------------------------------------------------------------------------
# Linear virtual-row index & DisasmLine formatter
# ---------------------------------------------------------------------------

_ROW_SEG_HEADER = 0
_ROW_FUNC_HEADER = 1
_ROW_ANTERIOR = 2
_ROW_LABEL = 3
_ROW_INSN = 4
_ROW_DATA = 5
_ROW_FOLDED = 6
_ROW_POSTERIOR = 7


def _next_defined(ea, seg_end):
    """Find the next defined (code or data) EA in (ea, seg_end), or seg_end."""
    try:
        nxt = ida_search.find_defined(ea, ida_search.SEARCH_DOWN | ida_search.SEARCH_NEXT)
        if nxt != ida_idaapi.BADADDR and ea < nxt < seg_end:
            return int(nxt)
    except Exception:
        pass
    return int(seg_end)


def _extra_comments(ea, base_idx):
    """Read anterior (E_PREV) or posterior (E_NEXT) extra comment lines at ea."""
    lines = []
    idx = 0
    while idx < 64:
        line = ida_lines.get_extra_cmt(ea, base_idx + idx)
        if line is None:
            break
        lines.append(ida_lines.tag_remove(line))
        idx += 1
    return lines


class _LinearIndex:
    """Cached flat virtual-row index over all mapped segments in the IDB."""

    __slots__ = ("rows", "eas", "seg_names", "seg_spans")

    def __init__(self):
        self.rows = []  # list of (row_kind, ea, seg_idx, extra)
        self.eas = []  # parallel sorted list of EAs for O(log N) bisect
        self.seg_names = []
        self.seg_spans = []
        self._build()

    def _build(self):
        segs = sorted(_segments_full(), key=lambda s: s[1])
        func_starts = {int(f.start_ea) for f in _funcs()}
        rows = self.rows
        eas = self.eas
        seg_names = self.seg_names
        seg_spans = self.seg_spans

        is_code = ida_bytes.is_code
        is_data = ida_bytes.is_data
        get_flags = ida_bytes.get_flags
        get_item_size = ida_bytes.get_item_size
        has_any_name = ida_bytes.has_any_name
        has_extra_cmts = ida_bytes.has_extra_cmts
        e_prev = ida_lines.E_PREV
        e_next = ida_lines.E_NEXT

        for seg_idx, (name, start_ea, end_ea, perm, sclass, _bitness) in enumerate(segs):
            seg_names.append(name)
            start_row = len(rows)

            # Segment header banner row
            rows.append((_ROW_SEG_HEADER, start_ea, seg_idx, (end_ea, perm, sclass)))
            eas.append(start_ea)

            ea = start_ea
            while ea < end_ea:
                flags = get_flags(ea)
                if is_code(flags) or is_data(flags):
                    size = max(1, int(get_item_size(ea)))
                    if ea + size > end_ea:
                        size = max(1, end_ea - ea)
                    if ea in func_starts:
                        rows.append((_ROW_FUNC_HEADER, ea, seg_idx, 0))
                        eas.append(ea)
                    elif is_code(flags) and has_any_name(flags):
                        rows.append((_ROW_LABEL, ea, seg_idx, 0))
                        eas.append(ea)

                    extra_flag = has_extra_cmts(flags)
                    if extra_flag:
                        for k in range(len(_extra_comments(ea, e_prev))):
                            rows.append((_ROW_ANTERIOR, ea, seg_idx, k))
                            eas.append(ea)

                    rkind = _ROW_INSN if is_code(flags) else _ROW_DATA
                    rows.append((rkind, ea, seg_idx, size))
                    eas.append(ea)

                    if extra_flag:
                        for k in range(len(_extra_comments(ea, e_next))):
                            rows.append((_ROW_POSTERIOR, ea, seg_idx, k))
                            eas.append(ea)

                    ea += size
                else:
                    nxt = _next_defined(ea, end_ea)
                    span = max(1, nxt - ea)
                    rows.append((_ROW_FOLDED, ea, seg_idx, span))
                    eas.append(ea)
                    ea = nxt

            seg_spans.append(
                {
                    "name": name,
                    "start_ea": start_ea,
                    "end_ea": end_ea,
                    "start_row": start_row,
                    "row_count": len(rows) - start_row,
                }
            )

    def locate(self, ea):
        if not self.eas:
            return None
        idx = bisect.bisect_left(self.eas, ea)
        n = len(self.rows)
        # Check exact EA matches: prefer the actual instruction/data/folded row over banners.
        if idx < n and self.eas[idx] == ea:
            best = idx
            j = idx
            while j < n and self.eas[j] == ea:
                rkind = self.rows[j][0]
                if rkind in (_ROW_INSN, _ROW_DATA, _ROW_FOLDED):
                    return j
                j += 1
            return best
        # Check if `ea` falls inside the previous multi-byte item or folded span.
        if idx > 0:
            prev = idx - 1
            rkind, row_ea, _seg_idx, extra = self.rows[prev]
            if rkind in (_ROW_INSN, _ROW_DATA, _ROW_FOLDED):
                if row_ea <= ea < row_ea + extra:
                    return prev
            return prev
        return 0 if self.rows else None


def _get_linear_index():
    global _LINEAR_INDEX
    _db()
    if _LINEAR_INDEX is None:
        _LINEAR_INDEX = _LinearIndex()
    return _LINEAR_INDEX


def _perm(perm):
    return "".join(c if perm & bit else "-" for c, bit in (("r", 4), ("w", 2), ("x", 1)))


def _format_item_line(row_idx, ea, seg_name, rkind, size, func_bounds=None):
    """Build a complete DisasmLine dict for an instruction or data item at `ea`."""
    raw = ida_bytes.get_bytes(ea, min(size, 16)) or b""
    bytes_hex = " ".join(f"{b:02x}" for b in raw)

    patched_set = _get_patched_eas()
    is_patched = bool(patched_set) and any((ea + off) in patched_set for off in range(min(size, 16)))

    is_call = False
    is_cond = False
    is_branch = False
    branch_to = None

    if rkind == _ROW_INSN:
        insn = ida_ua.insn_t()
        if ida_ua.decode_insn(insn, ea):
            is_call = bool(ida_idp.is_call_insn(insn))
            is_ret = bool(ida_idp.is_ret_insn(insn))
            has_flow = False
            jump_target = None

            xb = ida_xref.xrefblk_t()
            ok = xb.first_from(ea, ida_xref.XREF_ALL)
            while ok:
                if xb.type == ida_xref.fl_F:
                    has_flow = True
                elif xb.type in (ida_xref.fl_JN, ida_xref.fl_JF):
                    if jump_target is None and xb.to != ida_idaapi.BADADDR:
                        jump_target = int(xb.to)
                ok = xb.next_from()

            is_branch = is_call or is_ret or (jump_target is not None)
            if jump_target is not None and not is_call:
                is_cond = has_flow
                if func_bounds is None:
                    f = _get_func(ea)
                    func_bounds = (f.start_ea, f.end_ea) if f is not None else None
                if func_bounds is not None and func_bounds[0] <= jump_target < func_bounds[1]:
                    branch_to = jump_target

    tagged = ida_lines.generate_disasm_line(ea, 0) or ""
    tokens, inline_cmt = _tokenize_disasm_tagged(tagged, is_branch=is_branch)
    if not tokens:
        plain = _strip_ctrl(ida_lines.tag_remove(tagged)).strip()
        if plain:
            tokens = _tokenize_disasm_plain(plain, is_first_token=True, is_branch=is_branch)
            if rkind == _ROW_INSN:
                _assign_fallback_op_indices(tokens)

    cmt = ida_bytes.get_cmt(ea, False) or ida_bytes.get_cmt(ea, True) or inline_cmt
    lbl = ida_name.get_name(ea) or None
    xref_count = _count_xrefs_to(ea)
    item_color = _get_item_color_rgb(ea)

    return {
        "row_idx": int(row_idx),
        "ea": int(ea),
        "seg": seg_name,
        "kind": "instruction" if rkind == _ROW_INSN else "data",
        "bytes": bytes_hex,
        "size": int(size),
        "label": lbl,
        "tokens": tokens,
        "comment": cmt,
        "xref_count": int(xref_count),
        "branch_to": branch_to,
        "is_cond": is_cond,
        "is_call": is_call,
        "patched": is_patched,
        "color": item_color,
    }


def _format_linear_row(index, row_idx):
    rkind, ea, seg_idx, extra = index.rows[row_idx]
    seg_name = index.seg_names[seg_idx]

    if rkind == _ROW_SEG_HEADER:
        end_ea, perm, sclass = extra
        return {
            "row_idx": int(row_idx),
            "ea": int(ea),
            "seg": seg_name,
            "kind": "segment_header",
            "bytes": "",
            "size": 0,
            "label": None,
            "tokens": [
                {"text": "segment ", "kind": "directive"},
                {"text": seg_name or "<unnamed>", "kind": "label"},
                {"text": f"  0x{ea:x}..0x{end_ea:x}  {_perm(perm)}  {sclass}", "kind": "comment"},
            ],
            "comment": None,
            "xref_count": 0,
            "branch_to": None,
            "is_cond": False,
            "is_call": False,
            "patched": False,
        }

    if rkind == _ROW_FUNC_HEADER:
        fname = ida_funcs.get_func_name(ea) or f"sub_{ea:x}"
        f = _get_func(ea)
        fsize = int(f.size()) if f is not None else 0
        tif = ida_typeinf.tinfo_t()
        proto = None
        if ida_nalt.get_tinfo(tif, ea):
            try:
                proto = tif._print(fname, ida_typeinf.PRTYPE_1LINE) or str(tif)
            except Exception:
                proto = str(tif)
        fcmt = None
        if f is not None:
            try:
                if ida_pro.IDA_SDK_VERSION >= 950 and hasattr(ida_funcs, "get_func_cmt_ea"):
                    fcmt = ida_funcs.get_func_cmt_ea(ea, False) or ida_funcs.get_func_cmt_ea(ea, True)
                else:
                    raw_f = ida_funcs.get_func(ea)
                    if raw_f is not None:
                        fcmt = ida_funcs.get_func_cmt(raw_f, False) or ida_funcs.get_func_cmt(raw_f, True)
            except Exception:
                fcmt = None
        tokens = [
            {"text": "proc ", "kind": "directive"},
            {"text": fname, "kind": "symbol", "target": int(ea), "ident": f"sym:{fname}"},
        ]
        if proto:
            tokens.append({"text": f"  ; {proto}", "kind": "comment"})
        else:
            tokens.append({"text": f"  ; size 0x{fsize:x}", "kind": "comment"})
        return {
            "row_idx": int(row_idx),
            "ea": int(ea),
            "seg": seg_name,
            "kind": "function_header",
            "bytes": "",
            "size": 0,
            "label": fname,
            "tokens": tokens,
            "comment": fcmt or None,
            "xref_count": _count_xrefs_to(ea),
            "branch_to": None,
            "is_cond": False,
            "is_call": False,
            "patched": False,
        }

    if rkind == _ROW_LABEL:
        lbl = ida_name.get_name(ea) or f"loc_{ea:x}"
        return {
            "row_idx": int(row_idx),
            "ea": int(ea),
            "seg": seg_name,
            "kind": "label",
            "bytes": "",
            "size": 0,
            "label": lbl,
            "tokens": [
                {"text": lbl, "kind": "label", "target": int(ea), "ident": f"sym:{lbl}"},
                {"text": ":", "kind": "punctuation"},
            ],
            "comment": None,
            "xref_count": _count_xrefs_to(ea),
            "branch_to": None,
            "is_cond": False,
            "is_call": False,
            "patched": False,
        }

    if rkind in (_ROW_ANTERIOR, _ROW_POSTERIOR):
        base = ida_lines.E_PREV if rkind == _ROW_ANTERIOR else ida_lines.E_NEXT
        raw_line = ida_lines.get_extra_cmt(ea, base + extra) or ""
        text = ida_lines.tag_remove(raw_line)
        return {
            "row_idx": int(row_idx),
            "ea": int(ea),
            "seg": seg_name,
            "kind": "anterior" if rkind == _ROW_ANTERIOR else "posterior",
            "bytes": "",
            "size": 0,
            "label": None,
            "tokens": [{"text": f"; {text}", "kind": "comment"}],
            "comment": None,
            "xref_count": 0,
            "branch_to": None,
            "is_cond": False,
            "is_call": False,
            "patched": False,
        }

    if rkind == _ROW_FOLDED:
        span = int(extra)
        preview_bytes = ida_bytes.get_bytes(ea, min(span, 8)) or b""
        bytes_hex = " ".join(f"{b:02x}" for b in preview_bytes)
        if span > 8:
            bytes_hex = f"{bytes_hex} ..." if bytes_hex else "..."
        return {
            "row_idx": int(row_idx),
            "ea": int(ea),
            "seg": seg_name,
            "kind": "folded",
            "bytes": bytes_hex,
            "size": min(span, 0xFFFFFFFF),
            "label": ida_name.get_name(ea) or None,
            "tokens": [
                {"text": "db ", "kind": "directive"},
                {"text": f"unexplored ({span} bytes, 0x{ea:x}..0x{ea + span:x})", "kind": "comment"},
            ],
            "comment": None,
            "xref_count": _count_xrefs_to(ea),
            "branch_to": None,
            "is_cond": False,
            "is_call": False,
            "patched": False,
        }

    return _format_item_line(row_idx, ea, seg_name, rkind, int(extra))


# ---------------------------------------------------------------------------
# Metadata & Capability helpers
# ---------------------------------------------------------------------------

_ARCH_MAP_64 = {
    "metapc": "x86_64",
    "pc": "x86_64",
    "x86": "x86_64",
    "arm": "arm64",
    "armb": "arm64",
    "aarch64": "arm64",
    "riscv": "riscv64",
    "mips": "mips64",
    "mipsl": "mips64",
    "mipsb": "mips64",
    "ppc": "ppc64",
    "sparc": "sparc64",
}
_ARCH_MAP_32 = {
    "metapc": "x86",
    "pc": "x86",
    "arm": "arm",
    "armb": "arm",
    "riscv": "riscv32",
    "mips": "mips",
    "mipsl": "mips",
    "mipsb": "mips",
    "ppc": "ppc",
}


def _normalize_arch(raw_arch, bitness):
    key = (raw_arch or "").strip().lower()
    if bitness == 64 and key in _ARCH_MAP_64:
        return _ARCH_MAP_64[key]
    if key in _ARCH_MAP_32:
        return _ARCH_MAP_32[key]
    return key or "unknown"


def _detect_endian():
    try:
        if hasattr(ida_ida, "inf_is_be"):
            return "big" if ida_ida.inf_is_be() else "little"
    except Exception:
        pass
    try:
        inf = ida_idaapi.get_inf_structure()
        return "big" if inf.is_be() else "little"
    except Exception:
        return "little"


def _backend_label():
    if ida_kernwin is not None and hasattr(ida_kernwin, "get_kernel_version"):
        try:
            ver = ida_kernwin.get_kernel_version()
            if ver:
                return f"IDA {ver}"
        except Exception:
            pass
    v = int(getattr(ida_pro, "IDA_SDK_VERSION", 900))
    major = v // 100
    minor = v % 100
    if minor % 10 == 0:
        minor //= 10
    return f"IDA {major}.{minor}"


def _idb_path():
    return ida_loader.get_path(ida_loader.PATH_TYPE_IDB) or None


def _ordinal_limit(til):
    for fn_name in ("get_ordinal_limit", "get_ordinal_qty", "get_ordinal_count"):
        fn = getattr(ida_typeinf, fn_name, None)
        if fn is not None:
            try:
                val = int(fn(til))
                if val >= 0:
                    return val
            except Exception:
                pass
    return 0


def _count_types():
    try:
        til = ida_typeinf.get_idati()
        if til is None:
            return 0
        limit = _ordinal_limit(til)
        return max(0, limit - 1) if limit > 0 else 0
    except Exception:
        return 0


_PROBLEM_QUEUES = (
    ("PR_NOBASE", "NOBASE"),
    ("PR_NONAME", "NONAME"),
    ("PR_NOFOP", "NOFOP"),
    ("PR_NOCMT", "NOCMT"),
    ("PR_NOXREFS", "NOXREFS"),
    ("PR_JUMP", "JUMP"),
    ("PR_DISASM", "DISASM"),
    ("PR_HEAD", "HEAD"),
    ("PR_ILLADDR", "ILLADDR"),
    ("PR_MANYLINES", "MANYLINES"),
    ("PR_BADSTACK", "BADSTACK"),
    ("PR_ATTN", "ATTN"),
    ("PR_FINAL", "FINAL"),
    ("PR_ROLLED", "ROLLED"),
    ("PR_COLLISION", "COLLISION"),
    ("PR_DECIMP", "DECIMP"),
)


def _iter_problems():
    """Yield (ea, kind, description) across all IDA problem queues."""
    if ida_problems is None:
        return
    db = _db()
    min_ea = int(db.minimum_ea)
    for attr_name, fallback_label in _PROBLEM_QUEUES:
        pr = getattr(ida_problems, attr_name, None)
        if pr is None:
            continue
        cur = min_ea
        guard = 0
        while guard < 100_000:
            guard += 1
            try:
                ea = ida_problems.get_problem(pr, cur)
            except Exception:
                break
            if ea == ida_idaapi.BADADDR or ea < cur:
                break
            iea = int(ea)
            try:
                kind = ida_problems.get_problem_name(pr, False) or fallback_label
            except Exception:
                kind = fallback_label
            try:
                desc = ida_problems.get_problem_desc(pr, iea) or ida_problems.get_problem_name(pr, True) or kind
            except Exception:
                desc = kind
            yield iea, str(kind), str(desc)
            cur = iea + 1


def _count_problems():
    if ida_problems is None:
        return 0
    db = _db()
    min_ea = int(db.minimum_ea)
    total = 0
    for attr_name, _ in _PROBLEM_QUEUES:
        pr = getattr(ida_problems, attr_name, None)
        if pr is None:
            continue
        cur = min_ea
        guard = 0
        while guard < 100_000:
            guard += 1
            try:
                ea = ida_problems.get_problem(pr, cur)
            except Exception:
                break
            if ea == ida_idaapi.BADADDR or ea < cur:
                break
            total += 1
            cur = int(ea) + 1
    return total


def _count_names():
    try:
        if hasattr(ida_name, "get_nlist_size"):
            return int(ida_name.get_nlist_size())
    except Exception:
        pass
    try:
        return sum(1 for _ in idautils.Names())
    except Exception:
        return 0


def _binary_meta():
    db = _db()
    bitness = int(db.bitness or 64)
    entry_ea = int(db.start_ip) if db.start_ip not in (None, ida_idaapi.BADADDR) else 0
    if entry_ea == 0 or not _in_range(entry_ea):
        qty = ida_entry.get_entry_qty()
        if qty > 0:
            ord0 = ida_entry.get_entry_ordinal(0)
            e0 = ida_entry.get_entry(ord0)
            if e0 != ida_idaapi.BADADDR:
                entry_ea = int(e0)
        if entry_ea == 0:
            entry_ea = int(db.minimum_ea)

    n_funcs = int(ida_funcs.get_func_qty())
    n_segs = int(ida_segment.get_segm_qty())
    n_exports = int(ida_entry.get_entry_qty())
    try:
        n_strings = sum(1 for _ in db.strings.get_all())
    except Exception:
        n_strings = 0
    try:
        n_imports = sum(1 for _ in db.imports.get_all_imports())
    except Exception:
        n_imports = 0
    n_types = _count_types()
    n_names = _count_names()
    n_problems = _count_problems()

    return {
        "backend": "ida",
        "backend_label": _backend_label(),
        "module": db.module or "",
        "format": db.format or "",
        "arch": _normalize_arch(db.architecture, bitness),
        "bitness": bitness,
        "endian": _detect_endian(),
        "base_ea": int(db.base_address),
        "min_ea": int(db.minimum_ea),
        "max_ea": int(db.maximum_ea),
        "entry_ea": entry_ea,
        "db_path": _idb_path(),
        "sha256": db.sha256 or None,
        "capabilities": {
            "decompiler": bool(_HAS_HEXRAYS),
            "il_levels": ["pseudocode", "microcode"] if _HAS_HEXRAYS else [],
            "undo": ida_undo is not None and hasattr(ida_undo, "perform_undo"),
            "patch_bytes": True,
            "edit_types": True,
            "python_repl": True,
            "microcode": bool(_HAS_HEXRAYS) and hasattr(ida_hexrays, "gen_microcode"),
            "assemble": hasattr(ida_idp, "AssembleLine") or hasattr(ida_idp, "assemble"),
            "stack_frames": ida_frame is not None,
            "segment_edit": True,
            "lvar_mapping": bool(_HAS_HEXRAYS) and hasattr(ida_hexrays, "save_user_lvar_settings"),
            "type_libs": hasattr(ida_typeinf, "add_til"),
            "signatures": hasattr(ida_funcs, "get_idasgn_qty"),
            "export_files": True,
            "function_folders": _func_dirtree() is not None,
        },
        "counts": {
            "functions": n_funcs,
            "strings": n_strings,
            "types": n_types,
            "imports": n_imports,
            "exports": n_exports,
            "segments": n_segs,
            "names": n_names,
            "problems": n_problems,
        },
    }


# ---------------------------------------------------------------------------
# Dirty tracking hooks (IDB + Hex-Rays)
# ---------------------------------------------------------------------------

_DIRTY = False
_IDB_HOOKS = None
_FOLDER_HOOKS = None
_HEXRAYS_HOOKS = None


def _mark_dirty():
    global _DIRTY
    _DIRTY = True


def _dirty_hooks(base, events, invalidate_linear=False):
    def _on_event(self, *args):
        _mark_dirty()
        if invalidate_linear:
            _invalidate_caches()
        return 0

    return type(f"_Dirty{base.__name__}", (base,), {name: _on_event for name in events})


_DirtyIdbHooks = _dirty_hooks(
    ida_idp.IDB_Hooks,
    (
        "renamed",
        "cmt_changed",
        "extra_cmt_changed",
        "range_cmt_changed",
        "ti_changed",
        "func_added",
        "deleting_func",
        "func_updated",
        "set_func_start",
        "set_func_end",
        "byte_patched",
        "op_type_changed",
        "make_code",
        "make_data",
        "destroyed_items",
        "local_types_changed",
        "segm_added",
        "deleting_segm",
        "frame_udm_renamed",
        "lt_udm_renamed",
        "callee_addr_changed",
        "sgr_changed",
    ),
    invalidate_linear=True,
)

class _FolderHooks(ida_idp.IDB_Hooks):
    """Tracks folder edits, including those a script makes."""

    def _on_event(self, *args):
        _mark_dirty()
        _invalidate_function_lists()
        return 0

    dirtree_mkdir = dirtree_rmdir = dirtree_link = dirtree_move = dirtree_rminode = dirtree_bulk_move = _on_event


_DirtyHexraysHooks = _dirty_hooks(
    ida_hexrays.Hexrays_Hooks,
    ("lvar_name_changed", "lvar_type_changed", "lvar_cmt_changed", "lvar_mapping_changed", "cmt_changed"),
    invalidate_linear=False,
)


# ---------------------------------------------------------------------------
# RPC handlers
# ---------------------------------------------------------------------------


def _open_db(path, opts):
    db = Database.open(path, opts, save_on_close=False)
    _arm_sigint()
    return db


def _rpc_open(params):
    global DB, _DIRTY, _IDB_HOOKS, _FOLDER_HOOKS, _HEXRAYS_HOOKS, _HAS_HEXRAYS
    if DB is not None:
        raise RuntimeError("a database is already open in this worker")
    path = params["path"]
    new = bool(params.get("new"))
    if new:
        db = _open_db(path, IdaCommandOptions(auto_analysis=True, new_database=True, output_database=path + ".i64"))
    else:
        db = _open_db(path, IdaCommandOptions(auto_analysis=True, new_database=False))
    DB = db
    ida_auto.auto_wait()
    _arm_sigint()
    _invalidate_caches()
    _IDB_HOOKS = _DirtyIdbHooks()
    _IDB_HOOKS.hook()
    _FOLDER_HOOKS = _FolderHooks()
    _FOLDER_HOOKS.hook()
    _HAS_HEXRAYS = False
    try:
        if ida_hexrays.init_hexrays_plugin():
            _HAS_HEXRAYS = True
            _HEXRAYS_HOOKS = _DirtyHexraysHooks()
            _HEXRAYS_HOOKS.hook()
    except Exception:
        _HAS_HEXRAYS = False
    _arm_sigint()
    # A freshly analyzed database has never been written; the first idle autosave persists it.
    _DIRTY = new
    NS.clear()
    NS.update({"__name__": "__ida_exec__", "__builtins__": __builtins__, "db": DB, "ida_domain": ida_domain})
    NS.update({m.__name__: m for m in _NS_MODULES})
    NS.update({h.__name__: h for h in _HELPERS})
    return _binary_meta()


def _rpc_status(params):
    if DB is None:
        return {"open": False, "dirty": False}
    return {"open": True, "dirty": _DIRTY, "idb": _idb_path(), "meta": _binary_meta()}


def _list_segments_payload():
    out = []
    for name, start_ea, end_ea, perm, sclass, bitness in _segments_full():
        out.append(
            {
                "name": name,
                "start_ea": start_ea,
                "end_ea": end_ea,
                "file_offset": _file_offset(start_ea),
                "perm": _perm(perm),
                "class": sclass,
                "bitness": bitness,
            }
        )
    return out


def _rpc_list_segments(params):
    _db()
    return _list_segments_payload()


def _classify_ea(ea, seg_class):
    if seg_class.upper() in ("EXTERN", "XTRN"):
        return "external"
    f = _get_func(ea)
    if f is not None:
        fflags = _func_flags(f)
        if fflags & ida_funcs.FUNC_THUNK:
            return "external"
        if fflags & ida_funcs.FUNC_LIB:
            return "library_func"
        return "regular_func"
    flags = ida_bytes.get_flags(ea)
    if ida_bytes.is_code(flags):
        return "instruction"
    if ida_bytes.is_strlit(flags):
        return "string"
    if ida_bytes.is_data(flags):
        return "data"
    return "unexplored"


def _rpc_nav_band(params):
    db = _db()
    num_buckets = max(1, min(4096, int(params.get("buckets") or 512)))
    segs = _list_segments_payload()
    segs_sorted = sorted(segs, key=lambda s: s["start_ea"])
    if not segs_sorted:
        return {"min_ea": int(db.minimum_ea), "max_ea": int(db.maximum_ea), "buckets": [], "segments": []}

    min_ea = segs_sorted[0]["start_ea"]
    max_ea = max(s["end_ea"] for s in segs_sorted)
    span = max_ea - min_ea
    if span <= 0:
        return {"min_ea": min_ea, "max_ea": max_ea, "buckets": [], "segments": segs}

    seg_starts = [s["start_ea"] for s in segs_sorted]
    buckets = []

    for i in range(num_buckets):
        b_start = min_ea + (span * i) // num_buckets
        b_end = min_ea + (span * (i + 1)) // num_buckets
        if b_end <= b_start:
            b_end = min(max_ea, b_start + 1)

        # Locate overlapping segment via bisect
        pos = bisect.bisect_right(seg_starts, b_start) - 1
        seg = None
        if pos >= 0 and segs_sorted[pos]["end_ea"] > b_start:
            seg = segs_sorted[pos]
        elif pos + 1 < len(segs_sorted) and segs_sorted[pos + 1]["start_ea"] < b_end:
            seg = segs_sorted[pos + 1]

        if seg is None:
            kind = "hole"
        else:
            ov_start = max(b_start, seg["start_ea"])
            ov_end = min(b_end, seg["end_ea"])
            mid = (ov_start + ov_end) // 2
            kind = _classify_ea(mid, seg["class"])
            if kind == "unexplored":
                kind = _classify_ea(ov_start, seg["class"])
                if kind == "unexplored" and ov_end > ov_start + 1:
                    nxt = _next_defined(ov_start, ov_end)
                    if nxt < ov_end:
                        kind = _classify_ea(nxt, seg["class"])

        buckets.append({"kind": kind, "start_ea": int(b_start), "end_ea": int(b_end)})

    return {"min_ea": int(min_ea), "max_ea": int(max_ea), "buckets": buckets, "segments": segs}


def _rpc_linear_metrics(params):
    index = _get_linear_index()
    return {"total_rows": len(index.rows), "segments": index.seg_spans}


def _rpc_linear_slice(params):
    index = _get_linear_index()
    total = len(index.rows)
    start_row = max(0, int(params.get("start_row") or 0))
    count = max(0, min(2000, int(params.get("count") or 100)))
    end_row = min(total, start_row + count)
    rows = [_format_linear_row(index, idx) for idx in range(start_row, end_row)]
    return {"start_row": start_row, "total_rows": total, "rows": rows}


def _rpc_linear_locate(params):
    index = _get_linear_index()
    ea = _parse_ea(params["ea"])
    row_idx = index.locate(ea)
    return {"row_idx": int(row_idx) if row_idx is not None else None}


def _get_flowchart_for_func(f):
    """Build an ida_gdl.FlowChart for function `f`, working on IDA 9.5+ and earlier."""
    try:
        return ida_gdl.FlowChart(f, flags=ida_gdl.FC_PREDS)
    except TypeError:
        pass
    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        raw_f = ida_funcs.get_func(f.start_ea)
    if raw_f is not None:
        return ida_gdl.FlowChart(raw_f, flags=ida_gdl.FC_PREDS)
    return ida_gdl.FlowChart(None, bounds=(f.start_ea, f.end_ea), flags=ida_gdl.FC_PREDS)


def _rpc_cfg(params):
    ea = _parse_ea(params["func_ea"])
    f = _get_func(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    func_ea = int(f.start_ea)
    func_name = ida_funcs.get_func_name(func_ea) or f"sub_{func_ea:x}"
    func_bounds = (func_ea, int(f.end_ea))

    fc = _get_flowchart_for_func(f)
    raw_blocks = [bb for bb in fc if bb.start_ea < bb.end_ea]
    if not raw_blocks:
        return {"func_ea": func_ea, "func_name": func_name, "entry_id": 0, "blocks": [], "edges": []}

    ea_to_id = {}
    blocks = []
    entry_id = 0
    for idx, bb in enumerate(raw_blocks):
        ea_to_id[int(bb.start_ea)] = idx
        if int(bb.start_ea) == func_ea:
            entry_id = idx

    for idx, bb in enumerate(raw_blocks):
        start_ea = int(bb.start_ea)
        end_ea = int(bb.end_ea)
        seg_name = _seg_name_at(start_ea)
        label = ida_name.get_name(start_ea) or None
        lines = []
        cur = start_ea
        local_row = 0
        while cur < end_ea:
            flags = ida_bytes.get_flags(cur)
            size = max(1, int(ida_bytes.get_item_size(cur)))
            if cur + size > end_ea:
                size = max(1, end_ea - cur)
            rkind = _ROW_INSN if ida_bytes.is_code(flags) else _ROW_DATA
            lines.append(_format_item_line(local_row, cur, seg_name, rkind, size, func_bounds=func_bounds))
            cur += size
            local_row += 1
        blocks.append(
            {
                "id": idx,
                "start_ea": start_ea,
                "end_ea": end_ea,
                "label": label,
                "lines": lines,
            }
        )

    edges = []
    for idx, bb in enumerate(raw_blocks):
        succs = [s for s in bb.succs() if int(s.start_ea) in ea_to_id]
        if not succs:
            continue
        last_ea = blocks[idx]["lines"][-1]["ea"] if blocks[idx]["lines"] else int(bb.start_ea)
        switch_info = None
        try:
            switch_info = ida_nalt.get_switch_info(last_ea)
        except Exception:
            switch_info = None

        if switch_info is not None or len(succs) > 2:
            case_labels = {}
            if switch_info is not None and hasattr(ida_xref, "calc_switch_cases"):
                try:
                    results = ida_xref.calc_switch_cases(last_ea, switch_info)
                    if results is not None:
                        for cases, target in zip(results.cases, results.targets):
                            t = int(target)
                            if cases:
                                lbl = ", ".join(str(c) for c in cases[:3])
                                if len(cases) > 3:
                                    lbl += ", ..."
                                case_labels[t] = f"case {lbl}"
                except Exception:
                    pass
            for s in succs:
                s_ea = int(s.start_ea)
                edges.append(
                    {
                        "from": idx,
                        "to": ea_to_id[s_ea],
                        "kind": "switch",
                        "label": case_labels.get(s_ea),
                    }
                )
        elif len(succs) == 2:
            s0_ea = int(succs[0].start_ea)
            s1_ea = int(succs[1].start_ea)
            end_ea = int(bb.end_ea)
            if s0_ea == end_ea and s1_ea != end_ea:
                edges.append({"from": idx, "to": ea_to_id[s0_ea], "kind": "false", "label": None})
                edges.append({"from": idx, "to": ea_to_id[s1_ea], "kind": "true", "label": None})
            elif s1_ea == end_ea and s0_ea != end_ea:
                edges.append({"from": idx, "to": ea_to_id[s0_ea], "kind": "true", "label": None})
                edges.append({"from": idx, "to": ea_to_id[s1_ea], "kind": "false", "label": None})
            else:
                # Neither is adjacent fallthrough; check explicit jump cref target
                jump_ea = blocks[idx]["lines"][-1]["branch_to"] if blocks[idx]["lines"] else None
                for s in succs:
                    s_ea = int(s.start_ea)
                    k = "true" if s_ea == jump_ea else "false"
                    edges.append({"from": idx, "to": ea_to_id[s_ea], "kind": k, "label": None})
        else:
            s_ea = int(succs[0].start_ea)
            edges.append({"from": idx, "to": ea_to_id[s_ea], "kind": "unconditional", "label": None})

    return {
        "func_ea": func_ea,
        "func_name": func_name,
        "entry_id": entry_id,
        "blocks": blocks,
        "edges": edges,
    }


def _proximity_node_kind(ea):
    seg_class = ""
    try:
        if ida_pro.IDA_SDK_VERSION >= 950:
            seg_class = ida_segment.get_segment_class(ea) or ""
        else:
            s = ida_segment.getseg(ea)
            seg_class = (ida_segment.get_segm_class(s) or "") if s is not None else ""
    except Exception:
        seg_class = ""
    if seg_class.upper() in ("EXTERN", "XTRN"):
        return "import"
    f = _get_func(ea)
    if f is not None and int(f.start_ea) == ea:
        if _func_flags(f) & ida_funcs.FUNC_THUNK:
            return "import"
        return "func"
    flags = ida_bytes.get_flags(ea)
    if ida_bytes.is_strlit(flags):
        return "string"
    return "data"


def _rpc_call_graph(params):
    _db()
    raw_ea = _parse_ea(params["ea"])
    depth = max(1, min(3, int(params.get("depth") or 1)))
    direction = (params.get("dir") or "both").lower()

    f0 = _get_func(raw_ea)
    center_ea = int(f0.start_ea) if f0 is not None else int(raw_ea)

    max_nodes = 120
    ea_to_id = {}
    nodes = []
    edges_seen = set()
    edges = []

    def _add_node(ea, is_center=False):
        ea = int(ea)
        if ea in ea_to_id:
            return ea_to_id[ea]
        if len(nodes) >= max_nodes:
            return None
        nid = len(nodes)
        ea_to_id[ea] = nid
        nodes.append(
            {
                "id": nid,
                "ea": ea,
                "name": name_of(ea),
                "kind": _proximity_node_kind(ea),
                "is_center": is_center,
            }
        )
        return nid

    def _add_edge(src_id, dst_id, kind="unconditional"):
        if src_id is None or dst_id is None or src_id == dst_id:
            return
        key = (src_id, dst_id)
        if key in edges_seen:
            return
        edges_seen.add(key)
        edges.append({"from": src_id, "to": dst_id, "kind": kind, "label": None})

    _add_node(center_ea, is_center=True)
    frontier = [(center_ea, 0)]
    visited_callers = set()
    visited_callees = set()

    while frontier and len(nodes) < max_nodes:
        cur_ea, d = frontier.pop(0)
        if d >= depth:
            continue
        cur_id = ea_to_id[cur_ea]

        if direction in ("both", "callers") and cur_ea not in visited_callers:
            visited_callers.add(cur_ea)
            xb = ida_xref.xrefblk_t()
            ok = xb.first_to(cur_ea, ida_xref.XREF_NOFLOW)
            while ok and len(nodes) < max_nodes:
                if xb.type != ida_xref.fl_F:
                    src = int(xb.frm)
                    sf = _get_func(src)
                    caller_ea = int(sf.start_ea) if sf is not None else src
                    if caller_ea != cur_ea:
                        cid = _add_node(caller_ea)
                        if cid is not None:
                            _add_edge(cid, cur_id, "unconditional" if xb.iscode else "indirect")
                            if d + 1 < depth:
                                frontier.append((caller_ea, d + 1))
                ok = xb.next_to()

        if direction in ("both", "callees") and cur_ea not in visited_callees:
            visited_callees.add(cur_ea)
            cf = _get_func(cur_ea)
            sources = list(idautils.FuncItems(cf.start_ea)) if cf is not None and int(cf.start_ea) == cur_ea else [cur_ea]
            for src in sources:
                if len(nodes) >= max_nodes:
                    break
                xb = ida_xref.xrefblk_t()
                ok = xb.first_from(src, ida_xref.XREF_NOFLOW)
                while ok and len(nodes) < max_nodes:
                    if xb.type != ida_xref.fl_F and xb.to != ida_idaapi.BADADDR:
                        dst = int(xb.to)
                        is_call_edge = False
                        edge_kind = "unconditional"
                        if xb.iscode:
                            tf = _get_func(dst)
                            if tf is not None and int(tf.start_ea) != cur_ea:
                                if xb.type in (ida_xref.fl_CN, ida_xref.fl_CF) or int(tf.start_ea) == dst:
                                    dst = int(tf.start_ea)
                                    is_call_edge = True
                            elif xb.type in (ida_xref.fl_CN, ida_xref.fl_CF):
                                is_call_edge = True
                        else:
                            insn = ida_ua.insn_t()
                            if ida_ua.decode_insn(insn, src) and ida_idp.is_call_insn(insn):
                                is_call_edge = True
                                edge_kind = "indirect"
                        if is_call_edge and dst != cur_ea:
                            tid = _add_node(dst)
                            if tid is not None:
                                _add_edge(cur_id, tid, edge_kind)
                                if d + 1 < depth:
                                    frontier.append((dst, d + 1))
                    ok = xb.next_from()

    return {"center_ea": center_ea, "nodes": nodes, "edges": edges}


# ---------------------------------------------------------------------------
# Decompilation (Hex-Rays pseudocode + microcode)
# ---------------------------------------------------------------------------


def _anchor_ea_and_lvar(anchor_val, treeitems, lvar_names):
    """Resolve a Hex-Rays COLOR_ADDR anchor value to (ea_or_None, lvar_name_or_None)."""
    if anchor_val is None:
        return None, None
    try:
        anchor = ida_hexrays.ctree_anchor_t()
        anchor.value = anchor_val
        if anchor.is_citem_anchor():
            idx = anchor.get_index()
            if 0 <= idx < len(treeitems):
                ea = treeitems[idx].ea
                if ea != ida_idaapi.BADADDR:
                    return int(ea), None
        elif anchor.is_lvar_anchor():
            idx = anchor.get_index()
            if 0 <= idx < len(lvar_names):
                return None, lvar_names[idx]
    except Exception:
        pass
    # Fallback: treat raw index directly into treeitems if valid
    if 0 <= anchor_val < len(treeitems):
        ea = treeitems[anchor_val].ea
        if ea != ida_idaapi.BADADDR:
            return int(ea), None
    return None, None


def _tokenize_pseudo_text(text, base_kind, lvar_set, prev_punct, anchor_lvar=None):
    """Split an uncolored/default pseudocode span into refined C syntax tokens."""
    out = []
    cleaned = _strip_ctrl(text)
    if not cleaned:
        return out
    # Split off trailing // line comments if present outside strings.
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
    if cmt_idx >= 0:
        code_part = cleaned[:cmt_idx]
        cmt_part = cleaned[cmt_idx:]
    else:
        code_part = cleaned
        cmt_part = ""

    after_member_op = prev_punct in (".", "->")
    for m in _PSEUDO_CHUNK_RE.finditer(code_part):
        part = m.group(0)
        if part.isspace():
            out.append({"text": part, "kind": "plain"})
            continue
        if part in (".", "->"):
            out.append({"text": part, "kind": "punctuation"})
            after_member_op = True
            continue
        if part[0] in ('"', "'"):
            out.append({"text": part, "kind": "string_lit"})
            after_member_op = False
            continue
        if part[0].isdigit():
            tok = {"text": part, "kind": "immediate"}
            target = _resolve_symbol_target(part)
            if target is not None:
                tok["target"] = target
            out.append(tok)
            after_member_op = False
            continue
        if part[0].isalpha() or part[0] == "_":
            if after_member_op:
                out.append({"text": part, "kind": "field", "ident": f"field:{part}"})
            elif part in _C_KEYWORDS:
                out.append({"text": part, "kind": "keyword"})
            elif part in _C_TYPE_WORDS:
                out.append({"text": part, "kind": "type_name"})
            elif part in lvar_set or (anchor_lvar is not None and part == anchor_lvar):
                out.append({"text": part, "kind": "variable", "ident": f"lvar:{part}", "lvar_name": part})
            else:
                tok = {"text": part, "kind": base_kind}
                target = _resolve_symbol_target(part)
                if target is not None:
                    tok["kind"] = "symbol"
                    tok["target"] = target
                    tok["ident"] = f"sym:{part}"
                out.append(tok)
            after_member_op = False
            continue
        out.append({"text": part, "kind": "punctuation"})
        after_member_op = False
    if cmt_part:
        out.append({"text": cmt_part, "kind": "comment"})
    return out


def _parse_pseudo_line(line_idx, tagged, treeitems, lvar_names, lvar_set):
    """Decode one Hex-Rays pseudocode simpleline_t into (PseudoLine, [PseudoEaSpan])."""
    c_kw = _COLOR_TAG_BY_NAME.get("COLOR_KEYWORD")
    c_type = _COLOR_TAG_BY_NAME.get("COLOR_TYPE")
    c_reg = _COLOR_TAG_BY_NAME.get("COLOR_REG")
    c_lib = _COLOR_TAG_BY_NAME.get("COLOR_LIBNAME")
    c_var = _COLOR_TAG_BY_NAME.get("COLOR_VAR")
    c_imp = _COLOR_TAG_BY_NAME.get("COLOR_IMPNAME")
    c_loc = _COLOR_TAG_BY_NAME.get("COLOR_LOCNAME")
    c_sym = _COLOR_TAG_BY_NAME.get("COLOR_SYMBOL")
    c_macro = _COLOR_TAG_BY_NAME.get("COLOR_MACRO")

    tokens = []
    ea_spans = []
    line_ea = None
    col = 0
    prev_punct = ""

    def _update_prev_punct(tok_list):
        nonlocal prev_punct
        for rt in reversed(tok_list):
            if rt["kind"] != "plain" or not rt["text"].isspace():
                prev_punct = rt["text"].strip() if rt["kind"] == "punctuation" else ""
                break

    for text, color, anchor_val, _op_idx in _iter_color_spans(tagged):
        if not text:
            continue
        ea, anchor_lvar = _anchor_ea_and_lvar(anchor_val, treeitems, lvar_names)
        if ea is not None:
            if line_ea is None:
                line_ea = ea
            col_start = col
            col_end = col + len(text)
            if ea_spans and ea_spans[-1]["ea"] == ea and ea_spans[-1]["col_end"] == col_start:
                ea_spans[-1]["col_end"] = col_end
            else:
                ea_spans.append({"ea": ea, "line": line_idx, "col_start": col_start, "col_end": col_end})
        col += len(text)

        lstrip = text.lstrip()
        if color in _COMMENT_COLORS or lstrip.startswith("//") or lstrip.startswith("/*"):
            tokens.append({"text": text, "kind": "comment"})
            prev_punct = ""
        elif color in _STRING_COLORS:
            tokens.append({"text": text, "kind": "string_lit"})
            prev_punct = ""
        elif color in _NUMBER_COLORS:
            tok = {"text": text, "kind": "immediate"}
            target = _resolve_symbol_target(text)
            if target is not None:
                tok["target"] = target
            tokens.append(tok)
            prev_punct = ""
        elif color == c_kw:
            stripped = text.strip()
            if stripped and (stripped[0].isdigit() or stripped.startswith("-0x") or stripped.startswith("0x")):
                tok = {"text": text, "kind": "immediate"}
                target = _resolve_symbol_target(stripped)
                if target is not None:
                    tok["target"] = target
                tokens.append(tok)
                prev_punct = ""
            elif stripped in _C_TYPE_WORDS:
                tokens.append({"text": text, "kind": "type_name"})
                prev_punct = ""
            elif stripped in _C_KEYWORDS:
                tokens.append({"text": text, "kind": "keyword"})
                prev_punct = ""
            else:
                refined = _tokenize_pseudo_text(text, "keyword", lvar_set, prev_punct, anchor_lvar)
                tokens.extend(refined)
                _update_prev_punct(refined)
        elif color == c_type or color == c_reg:
            # Hex-Rays wraps declarations (types + pointers + lvar/func names) in COLOR_TYPE or COLOR_REG.
            refined = _tokenize_pseudo_text(text, "type_name", lvar_set, prev_punct, anchor_lvar)
            tokens.extend(refined)
            _update_prev_punct(refined)
        elif color == c_var or color == c_lib:
            # Hex-Rays uses COLOR_LIBNAME (24) for local variable references in expressions.
            stripped = text.strip()
            if stripped and (stripped[0].isalpha() or stripped[0] == "_") and all(c.isalnum() or c == "_" for c in stripped):
                if prev_punct in (".", "->"):
                    tokens.append({"text": text, "kind": "field", "ident": f"field:{stripped}"})
                else:
                    vname = anchor_lvar if (anchor_lvar and stripped == anchor_lvar) else stripped
                    tokens.append({"text": text, "kind": "variable", "ident": f"lvar:{vname}", "lvar_name": vname})
                prev_punct = ""
            else:
                refined = _tokenize_pseudo_text(text, "variable", lvar_set, prev_punct, anchor_lvar)
                tokens.extend(refined)
                _update_prev_punct(refined)
        elif color == c_macro:
            tokens.append({"text": text, "kind": "type_name"})
            prev_punct = ""
        elif color == c_imp:
            tok = {"text": text, "kind": "import"}
            target = _resolve_symbol_target(text)
            if target is not None:
                tok["target"] = target
            key = text.strip()
            if key:
                tok["ident"] = f"sym:{key}"
            tokens.append(tok)
            prev_punct = ""
        elif color in _PSEUDO_SYMBOL_COLORS:
            key = text.strip()
            target = _resolve_symbol_target(text)
            if prev_punct in (".", "->") and target is None and key:
                tokens.append({"text": text, "kind": "field", "ident": f"field:{key}"})
            else:
                kind = "label" if (color == c_loc and key.startswith("LABEL_")) else "symbol"
                tok = {"text": text, "kind": kind}
                if target is not None:
                    tok["target"] = target
                if key:
                    tok["ident"] = f"sym:{key}"
                tokens.append(tok)
            prev_punct = ""
        elif color == c_sym:
            tokens.append({"text": text, "kind": "punctuation"})
            prev_punct = text.strip()
        else:
            refined = _tokenize_pseudo_text(text, "plain", lvar_set, prev_punct, anchor_lvar)
            tokens.extend(refined)
            _update_prev_punct(refined)

    return {"line": line_idx, "ea": line_ea, "tokens": tokens}, ea_spans


def _lvar_loc_key(ll):
    """Build a comparable tuple key for an ida_hexrays lvar_locator_t / lvar_t."""
    try:
        defea = int(getattr(ll, "defea", 0))
    except Exception:
        defea = 0
    try:
        if _bool_attr(ll, "is_stk_var"):
            return ("stk", int(ll.get_stkoff()), defea)
        if _bool_attr(ll, "is_reg_var"):
            return ("reg", int(ll.get_reg1()), defea)
    except Exception:
        pass
    try:
        return ("raw", str(ll.location), defea)
    except Exception:
        return ("id", id(ll), defea)


def _extract_lvars(cfunc):
    out = []
    names = []
    try:
        lvars = cfunc.get_lvars()
    except Exception:
        return out, names
    stk_delta = 0
    try:
        stk_delta = int(cfunc.get_stkoff_delta())
    except Exception:
        stk_delta = 0

    # Load user lvar settings to resolve lvar mappings and saved comments.
    func_ea = None
    try:
        func_ea = int(cfunc.entry_ea)
    except Exception:
        func_ea = None
    loc_to_name = {}
    for lv in lvars:
        if lv.name:
            loc_to_name[_lvar_loc_key(lv)] = lv.name

    mapped_by_loc = {}
    saved_cmt_by_loc = {}
    if func_ea is not None and hasattr(ida_hexrays, "restore_user_lvar_settings"):
        try:
            lvinf = ida_hexrays.lvar_uservec_t()
            if ida_hexrays.restore_user_lvar_settings(lvinf, func_ea):
                for sv in getattr(lvinf, "lvvec", ()):
                    cmt = getattr(sv, "cmt", None) or ""
                    if cmt:
                        saved_cmt_by_loc[_lvar_loc_key(sv.ll)] = cmt
                lmaps = getattr(lvinf, "lmaps", None)
                if lmaps is not None:
                    for src_ll, dst_ll in lmaps.items():
                        dst_name = loc_to_name.get(_lvar_loc_key(dst_ll))
                        if dst_name:
                            mapped_by_loc[_lvar_loc_key(src_ll)] = dst_name
        except Exception:
            pass

    for lv in lvars:
        name = lv.name or ""
        names.append(name)
        if not name:
            continue
        ty = ""
        try:
            ty = str(lv.type())
        except Exception:
            ty = ""
        is_arg = _bool_attr(lv, "is_arg_var")
        location = ""
        stack_off = None
        try:
            if lv.is_stk_var():
                off = int(lv.get_stkoff()) - stk_delta
                stack_off = off
                location = f"stack+0x{off:x}" if off >= 0 else f"stack-0x{-off:x}"
            elif lv.is_reg_var():
                reg_id = lv.get_reg1()
                reg_name = ida_hexrays.get_mreg_name(reg_id, lv.width)
                location = reg_name or f"reg{reg_id}"
        except Exception:
            pass
        lk = _lvar_loc_key(lv)
        cmt = (getattr(lv, "cmt", None) or "").strip() or saved_cmt_by_loc.get(lk) or None
        mapped_to = mapped_by_loc.get(lk)
        is_user_name = _bool_attr(lv, "has_user_name")
        is_user_type = _bool_attr(lv, "has_user_type")
        out.append(
            {
                "name": name,
                "ty": ty,
                "location": location,
                "is_arg": is_arg,
                "stack_off": stack_off,
                "comment": cmt,
                "mapped_to": mapped_to,
                "is_user_name": is_user_name,
                "is_user_type": is_user_type,
            }
        )
    return out, names


def _decompile_fallback(f, func_name, il_level, notice):
    """Graceful fallback to disassembly lines when Hex-Rays is unavailable or fails."""
    lines = []
    ea_map = []
    for idx, item_ea in enumerate(idautils.FuncItems(f.start_ea)):
        tagged = ida_lines.generate_disasm_line(item_ea, 0) or ""
        toks, cmt = _tokenize_disasm_tagged(tagged, is_branch=False)
        prefix = [{"text": f"0x{item_ea:x}:  ", "kind": "address", "target": int(item_ea)}]
        if cmt:
            toks.append({"text": f"  ; {cmt}", "kind": "comment"})
        line_toks = prefix + toks
        line_len = sum(len(t["text"]) for t in line_toks)
        lines.append({"line": idx, "ea": int(item_ea), "tokens": line_toks})
        ea_map.append({"ea": int(item_ea), "line": idx, "col_start": 0, "col_end": line_len})
    return {
        "func_ea": int(f.start_ea),
        "func_name": func_name,
        "il_level": il_level,
        "signature": f"void {func_name}(void)",
        "lines": lines,
        "ea_map": ea_map,
        "lvars": [],
        "notice": notice,
    }


def _decompile_microcode(f, func_name):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        raw_f = ida_funcs.get_func(f.start_ea)
    if raw_f is None:
        return _decompile_fallback(f, func_name, "microcode", "Could not resolve function for microcode.")
    hf = ida_hexrays.hexrays_failure_t()
    mbr = ida_hexrays.mba_ranges_t(raw_f)
    maturity = getattr(ida_hexrays, "MMAT_LVARS", getattr(ida_hexrays, "MMAT_LOCOPT", 2))
    mba = ida_hexrays.gen_microcode(mbr, hf, None, ida_hexrays.DECOMP_NO_WAIT, maturity)
    _arm_sigint()
    if mba is None:
        return _decompile_fallback(f, func_name, "microcode", f"Microcode generation failed: {hf.desc()}")

    lines = []
    ea_map = []
    line_idx = 0
    for blk_idx in range(mba.qty):
        blk = mba.get_mblock(blk_idx)
        lines.append(
            {
                "line": line_idx,
                "ea": int(blk.start) if blk.start != ida_idaapi.BADADDR else None,
                "tokens": [
                    {"text": f"block {blk_idx}:", "kind": "label"},
                    {"text": f"  ; 0x{blk.start:x}..0x{blk.end:x}", "kind": "comment"},
                ],
            }
        )
        line_idx += 1
        insn = blk.head
        while insn is not None:
            text = _strip_ctrl(ida_lines.tag_remove(insn.dstr() or ""))
            iea = int(insn.ea) if insn.ea != ida_idaapi.BADADDR else None
            parts = text.split(None, 1)
            toks = [{"text": "    ", "kind": "plain"}]
            if parts:
                mnem_kind = "branch_mnemonic" if _is_branch_mnemonic(parts[0]) else "mnemonic"
                toks.append({"text": parts[0], "kind": mnem_kind})
                if len(parts) > 1:
                    toks.append({"text": " ", "kind": "plain"})
                    toks.extend(_tokenize_disasm_plain(parts[1], is_first_token=False, is_branch=False))
            total_len = sum(len(t["text"]) for t in toks)
            lines.append({"line": line_idx, "ea": iea, "tokens": toks})
            if iea is not None:
                ea_map.append({"ea": iea, "line": line_idx, "col_start": 4, "col_end": total_len})
            line_idx += 1
            insn = insn.next

    return {
        "func_ea": int(f.start_ea),
        "func_name": func_name,
        "il_level": "microcode",
        "signature": f"// microcode for {func_name}",
        "lines": lines,
        "ea_map": ea_map,
        "lvars": [],
        "notice": None,
    }


def _format_hexrays_failure(hf):
    """Format an ida_hexrays.hexrays_failure_t into a concise diagnostic string."""
    if hf is None:
        return ""
    try:
        desc = (hf.desc() or "").strip()
    except Exception:
        desc = ""
    if not desc:
        try:
            desc = (getattr(hf, "str", "") or "").strip()
        except Exception:
            desc = ""
    if not desc and getattr(hf, "code", 0) == 0:
        return ""
    errea = getattr(hf, "errea", ida_idaapi.BADADDR)
    if errea is not None and errea != ida_idaapi.BADADDR:
        return f"0x{int(errea):x}: {desc}" if desc else f"0x{int(errea):x}: error {hf.code}"
    return desc or f"error {hf.code}"


_CAST_ALLOWED_KEYWORDS = frozenset(
    {"const", "volatile", "signed", "unsigned", "struct", "union", "enum", "restrict", "long", "short"}
)
_CAST_DISALLOWED_PREV_WORDS = frozenset({"if", "while", "for", "switch", "sizeof", "typeof", "alignof"})
_CAST_DISALLOWED_NEXT_TEXT = frozenset({";", ",", ")", "{", "}", "=", "==", "!=", "<=", ">=", "&&", "||", ":"})


def _strip_casts_from_tokens(tokens):
    """Strip simple C-style cast prefixes like `(unsigned __int64)` from a pseudocode line's tokens."""
    n = len(tokens)
    out = []
    i = 0

    def _prev_sig():
        for t in reversed(out):
            if not t["text"].isspace():
                return t
        return None

    while i < n:
        tok = tokens[i]
        if tok["kind"] == "punctuation" and tok["text"] == "(":
            prev = _prev_sig()
            can_be_cast = True
            if prev is not None:
                pk = prev["kind"]
                pt = prev["text"].strip()
                if pk in ("symbol", "import", "variable", "field", "type_name"):
                    can_be_cast = False
                elif pk == "keyword" and pt in _CAST_DISALLOWED_PREV_WORDS:
                    can_be_cast = False
                elif pt in (")", "]"):
                    can_be_cast = False

            if can_be_cast:
                # Scan for matching ')' containing only type/qualifier/pointer tokens.
                j = i + 1
                has_type = False
                valid_cast = True
                while j < n:
                    tj = tokens[j]
                    ttext = tj["text"].strip()
                    tkind = tj["kind"]
                    if tkind == "punctuation" and ttext == ")":
                        break
                    if not ttext:
                        j += 1
                        continue
                    if tkind == "type_name":
                        has_type = True
                    elif tkind == "keyword" and ttext in _CAST_ALLOWED_KEYWORDS:
                        has_type = True
                    elif tkind == "punctuation" and ttext in ("*", "&", "[", "]"):
                        pass
                    else:
                        valid_cast = False
                        break
                    j += 1

                if valid_cast and has_type and j < n and tokens[j]["kind"] == "punctuation" and tokens[j]["text"] == ")":
                    # Ensure next significant token begins an expression (not declaration/terminator).
                    k = j + 1
                    while k < n and tokens[k]["text"].isspace():
                        k += 1
                    if k < n and tokens[k]["text"].strip() not in _CAST_DISALLOWED_NEXT_TEXT:
                        i = j + 1
                        # Consume a single separating space after the cast if present.
                        if i < n and tokens[i]["kind"] == "plain" and tokens[i]["text"] == " ":
                            i += 1
                        continue
        out.append(tok)
        i += 1
    return out


def _collapse_pseudo_decls(lines, ea_map):
    """Collapse leading local variable declaration lines after `{` into one summary comment line."""
    brace_idx = None
    for idx, line in enumerate(lines[:12]):
        txt = "".join(t["text"] for t in line["tokens"]).strip()
        if txt == "{":
            brace_idx = idx
            break
    if brace_idx is None:
        return lines, ea_map

    decl_start = brace_idx + 1
    decl_end = decl_start
    stmt_starts = ("if ", "if(", "for ", "for(", "while ", "while(", "switch ", "switch(", "return", "goto ", "do ", "do{", "break;", "continue;")
    while decl_end < len(lines):
        raw = "".join(t["text"] for t in lines[decl_end]["tokens"])
        code = raw.split("//", 1)[0].strip()
        if not code:
            break
        if code.startswith(stmt_starts) or "=" in code or "(" in code or code.endswith(":"):
            break
        if not code.endswith(";"):
            break
        decl_end += 1

    count = decl_end - decl_start
    if count < 1:
        return lines, ea_map

    summary_text = f"  // {count} local variable declaration{'s' if count != 1 else ''} collapsed"
    collapsed_line = {
        "line": decl_start,
        "ea": None,
        "tokens": [{"text": summary_text, "kind": "comment"}],
    }
    new_lines = list(lines[:decl_start]) + [collapsed_line] + list(lines[decl_end:])
    for new_idx, ln in enumerate(new_lines):
        ln["line"] = new_idx

    delta = count - 1
    new_ea_map = []
    for sp in ea_map:
        ln_no = sp["line"]
        if decl_start <= ln_no < decl_end:
            continue
        if ln_no >= decl_end:
            new_ea_map.append({**sp, "line": ln_no - delta})
        else:
            new_ea_map.append(sp)
    return new_lines, new_ea_map


def _apply_decompile_options(res, options):
    """Apply DecompileOptions (hide_casts, collapse_decls) post-processing to a DecompiledFunc dict."""
    if not options:
        return res
    if options.get("hide_casts"):
        for ln in res.get("lines") or ():
            ln["tokens"] = _strip_casts_from_tokens(ln["tokens"])
    if options.get("collapse_decls"):
        new_lines, new_map = _collapse_pseudo_decls(res.get("lines") or [], res.get("ea_map") or [])
        res["lines"] = new_lines
        res["ea_map"] = new_map
    return res


def _decompile_impl(params, options=None):
    global _HAS_HEXRAYS
    ea = _parse_ea(params["func_ea"])
    f = _get_func(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    func_ea = int(f.start_ea)
    func_name = ida_funcs.get_func_name(func_ea) or f"sub_{func_ea:x}"
    il_level = (params.get("il_level") or "pseudocode").lower()
    opts = options or {}

    if not _HAS_HEXRAYS:
        try:
            _HAS_HEXRAYS = bool(ida_hexrays.init_hexrays_plugin())
        except Exception:
            _HAS_HEXRAYS = False
        _arm_sigint()
    if not _HAS_HEXRAYS:
        return _decompile_fallback(f, func_name, il_level, "Hex-Rays decompiler is not available for this binary.")

    if il_level == "microcode":
        try:
            return _decompile_microcode(f, func_name)
        except Exception as e:
            _arm_sigint()
            return _decompile_fallback(f, func_name, "microcode", f"Microcode failed: {e}")

    hf = ida_hexrays.hexrays_failure_t()
    decomp_flags = getattr(ida_hexrays, "DECOMP_NO_WAIT", 0)
    if opts.get("no_cache"):
        decomp_flags |= getattr(ida_hexrays, "DECOMP_NO_CACHE", 0)
    cfunc = None
    last_err = None

    try:
        cfunc = ida_hexrays.decompile(func_ea, hf, decomp_flags)
    except Exception as e:
        last_err = str(e)
    _arm_sigint()

    if cfunc is None and getattr(hf, "code", 0) == 0:
        # Retry with decompile_function / decompile_func if no explicit failure code was set.
        try:
            if hasattr(ida_hexrays, "decompile_function"):
                cfunc = ida_hexrays.decompile_function(func_ea, hf, decomp_flags)
            if cfunc is None and hasattr(ida_hexrays, "decompile_func"):
                with warnings.catch_warnings():
                    warnings.simplefilter("ignore")
                    raw_f = ida_funcs.get_func(func_ea)
                if raw_f is not None:
                    cfunc = ida_hexrays.decompile_func(raw_f, hf, decomp_flags)
        except Exception as e:
            if not last_err:
                last_err = str(e)
        _arm_sigint()

    domain_pf = None
    if cfunc is None:
        try:
            domain_pf = _db().pseudocode.decompile(func_ea)
            for attr in ("raw_cfunc", "_raw", "cfunc", "_cfunc"):
                raw_cf = getattr(domain_pf, attr, None)
                if raw_cf is not None:
                    cfunc = raw_cf
                    break
        except Exception as e:
            if not last_err:
                last_err = str(e)
        _arm_sigint()

    if cfunc is None and domain_pf is not None:
        # ida_domain returned a PseudocodeFunction without exposing raw cfunc; tokenize its lines.
        try:
            raw_lines = domain_pf.to_text(remove_tags=False)
            tagged_mode = True
        except Exception:
            raw_lines = domain_pf.to_text()
            tagged_mode = False
        lines = []
        signature = ""
        for line_idx, raw_line in enumerate(raw_lines):
            if not signature:
                plain = _strip_ctrl(ida_lines.tag_remove(raw_line) if tagged_mode else raw_line).strip()
                if plain and not plain.startswith("//"):
                    signature = plain
            if tagged_mode:
                pline, _ = _parse_pseudo_line(line_idx, raw_line, [], [], set())
                lines.append(pline)
            else:
                lines.append(
                    {
                        "line": line_idx,
                        "ea": func_ea if line_idx == 0 else None,
                        "tokens": _tokenize_pseudo_text(raw_line, "plain", set(), ""),
                    }
                )
        res = {
            "func_ea": func_ea,
            "func_name": func_name,
            "il_level": "pseudocode",
            "signature": signature or func_name,
            "lines": lines,
            "ea_map": [],
            "lvars": [],
            "notice": None,
        }
        return _apply_decompile_options(res, opts)

    if cfunc is None:
        hf_msg = _format_hexrays_failure(hf)
        reason = hf_msg or last_err or "unknown Hex-Rays failure"
        return _decompile_fallback(f, func_name, "pseudocode", f"Decompilation failed ({reason}); showing disassembly")

    sv = cfunc.get_pseudocode()
    treeitems = list(cfunc.treeitems)
    lvars, lvar_names = _extract_lvars(cfunc)
    lvar_set = {lv["name"] for lv in lvars}

    lines = []
    ea_map = []
    signature = ""
    for line_idx, sline in enumerate(sv):
        tagged = sline.line or ""
        if not signature:
            plain = _strip_ctrl(ida_lines.tag_remove(tagged)).strip()
            if plain and not plain.startswith("//"):
                signature = plain
        pline, spans = _parse_pseudo_line(line_idx, tagged, treeitems, lvar_names, lvar_set)
        lines.append(pline)
        ea_map.extend(spans)

    res = {
        "func_ea": func_ea,
        "func_name": func_name,
        "il_level": "pseudocode",
        "signature": signature or func_name,
        "lines": lines,
        "ea_map": ea_map,
        "lvars": lvars,
        "notice": None,
    }
    return _apply_decompile_options(res, opts)


def _rpc_decompile(params):
    return _decompile_impl(params, options=None)


def _rpc_decompile_ex(params):
    return _decompile_impl(params, options=params.get("options") or {})


# ---------------------------------------------------------------------------
# Paginated Navigator Tables
# ---------------------------------------------------------------------------


# Largest page a list RPC returns.
_MAX_PAGE = 20000
# Function lists kept in order, so that paging through one doesn't rebuild it.
_MAX_FUNC_ORDERS = 8
_FUNC_ORDERS = {}
_FUNC_FOLDERS = None


def _func_dirtree():
    return ida_dirtree.get_std_dirtree(ida_dirtree.DIRTREE_FUNCS)


class _FolderVisitor(ida_dirtree.dirtree_visitor_t):
    def __init__(self, tree):
        super().__init__()
        self.tree = tree
        self.paths = {}
        self.entries = []

    def visit(self, cursor, entry):
        if entry.isdir:
            self.paths[entry.idx] = self.tree.get_abspath(cursor)
        elif cursor.parent != ida_dirtree.direntry_t.ROOTIDX:
            self.entries.append((cursor.parent, int(entry.idx)))
        return 0


def _function_folders():
    """(entries by folder path, folder path by function EA) for every folder but the root.

    A database can list a function in several folders, which all have it as an entry; the
    first in tree order is the function's own. One at the root as well does not count.
    """
    global _FUNC_FOLDERS
    if _FUNC_FOLDERS is None:
        members, folder_of = {}, {}
        tree = _func_dirtree()
        if tree is not None:
            visitor = _FolderVisitor(tree)
            tree.traverse(visitor)
            members = {path: set() for path in visitor.paths.values() if path != "/"}
            for parent, ea in visitor.entries:
                path = visitor.paths[parent]
                members[path].add(ea)
                folder_of.setdefault(ea, path)
        _FUNC_FOLDERS = (members, folder_of)
    return _FUNC_FOLDERS


def _is_named(ea):
    return not ida_bytes.has_dummy_name(ida_bytes.get_flags(ea))


def _function_order(sort, pattern, named_only, folder):
    """Start EAs of the matching functions in `sort` order; `folder` "/" is what no folder holds."""
    key = (sort, pattern, named_only, folder)
    order = _FUNC_ORDERS.get(key)
    if order is not None:
        return order
    if folder is None:
        order = [int(f.start_ea) for f in _funcs()]
    elif folder == "/":
        folder_of = _function_folders()[1]
        order = [ea for ea in (int(f.start_ea) for f in _funcs()) if ea not in folder_of]
    else:
        order = sorted(ea for ea in _function_folders()[0].get(folder, ()) if _is_func_start(ea))
    if named_only:
        order = [ea for ea in order if _is_named(ea)]
    rx = _regex(pattern)
    if rx is not None:
        order = [ea for ea in order if _function_matches(rx, ea)]
    if sort == "name":
        order.sort(key=lambda ea: _shown_name(ea).lower())
    elif sort == "size_desc":
        order.sort(key=lambda ea: -int(_get_func(ea).size()))
    elif sort == "xrefs_desc":
        order.sort(key=lambda ea: -_count_xrefs_to(ea))
    if len(_FUNC_ORDERS) >= _MAX_FUNC_ORDERS:
        del _FUNC_ORDERS[next(iter(_FUNC_ORDERS))]
    _FUNC_ORDERS[key] = order
    return order


def _is_func_start(ea):
    f = _get_func(ea)
    return f is not None and int(f.start_ea) == ea


def _function_name(ea):
    return ida_funcs.get_func_name(ea) or f"sub_{ea:x}"


def _shown_name(ea):
    name = _function_name(ea)
    return (_demangle(name) if _is_named(ea) else None) or name


def _function_matches(rx, ea):
    name = _function_name(ea)
    if rx.search(name) or rx.search(f"0x{ea:x}"):
        return True
    dem = _demangle(name) if _is_named(ea) else None
    return bool(dem and rx.search(dem))


def _rpc_list_functions(params):
    _db()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    folder = params.get("folder")
    order = _function_order(
        (params.get("sort") or "address").lower(),
        params.get("filter") or None,
        bool(params.get("named_only")),
        folder,
    )
    folder_of = _function_folders()[1]
    # What a folder lists is in that folder, whichever others list it too.
    listed_in = folder if folder != "/" else None
    items = []
    for start_ea in order[offset : offset + limit]:
        f = _get_func(start_ea)
        name = _function_name(start_ea)
        fflags = _func_flags(f)
        flags_list = []
        if fflags & ida_funcs.FUNC_LIB:
            flags_list.append("lib")
        if fflags & ida_funcs.FUNC_THUNK:
            flags_list.append("thunk")
        if fflags & ida_funcs.FUNC_NORET:
            flags_list.append("noreturn")
        if not flags_list:
            flags_list.append("user")
        items.append(
            {
                "ea": start_ea,
                "end_ea": int(f.end_ea),
                "name": name,
                "demangled": _demangle(name),
                "size": max(0, int(f.size())),
                "seg": _seg_name_at(start_ea),
                "flags": flags_list,
                "xrefs": _count_xrefs_to(start_ea),
                "folder": listed_in or folder_of.get(start_ea),
            }
        )
    return {"total": len(order), "offset": offset, "items": items}


def _rpc_list_function_folders(params):
    _db()
    named_only = bool(params.get("named_only"))
    members = _function_folders()[0]
    return [
        {
            "path": path,
            "functions": sum(1 for ea in members[path] if _is_func_start(ea) and (not named_only or _is_named(ea))),
        }
        for path in sorted(members, key=lambda path: [(part.lower(), part) for part in path.split("/")])
    ]


def _require_func_dirtree():
    _db()
    tree = _func_dirtree()
    if tree is None:
        raise RuntimeError("this database has no function folders")
    return tree


def _folder_path(raw):
    return "/" + "/".join(part for part in str(raw or "").split("/") if part)


def _folder_parent(path):
    return path.rsplit("/", 1)[0] or "/"


def _check_folder(tree, code, what):
    if code != ida_dirtree.DTE_OK:
        raise ValueError(f"{what}: {tree.errstr(code)}")


def _function_links(params):
    """(function EA, path of the folder holding the entry) per requested entry."""
    return [(int(link["ea"]), _folder_path(link["folder"])) for link in params.get("functions") or ()]


class _FolderEdits:
    """Folder writes that are undone, last first, when the block raises.

    Undoing them all also takes back that they made the database dirty.
    """

    def __init__(self, tree):
        self.tree = tree
        self.undo = []
        self.was_dirty = _DIRTY

    def __enter__(self):
        return self

    def __exit__(self, _type, error, _traceback):
        global _DIRTY
        if error is None:
            return
        failed = []
        for path, rank, inverse in reversed(self.undo):
            try:
                self._restore(path, rank, inverse)
            except Exception as e:
                failed.append(str(e))
        _invalidate_function_lists()
        if failed:
            _mark_dirty()
            message = _error(error)["message"]
            raise RuntimeError(f"{message}; the folders were not fully restored: {'; '.join(failed)}") from error
        _DIRTY = self.was_dirty

    def _rank(self, path):
        """Position of `path` in its folder, None if there is no such entry."""
        cursor = self.tree.make_cursor(path)
        return cursor.rank if self.tree.resolve_cursor(cursor).valid() else None

    def _write(self, path, what, write, inverse):
        """Run `write`, which adds or removes the entry `path`."""
        # Logged first: an interrupt can land right after the write.
        self.undo.append((path, self._rank(path), inverse))
        _check_folder(self.tree, write(), what)

    def _restore(self, path, rank, inverse):
        now = self._rank(path)
        if (now is None) == (rank is None):
            return
        _check_folder(self.tree, inverse(), f"cannot restore {path[1:]}")
        if rank is not None:
            delta = rank - self._rank(path)
            if delta:
                _check_folder(self.tree, self.tree.change_rank(path, delta), f"cannot reorder {path[1:]}")

    def mkdir(self, path, what):
        self._write(path, what, lambda: self.tree.mkdir(path), lambda: self.tree.rmdir(path))

    def rmdir(self, path, what):
        self._write(path, what, lambda: self.tree.rmdir(path), lambda: self.tree.mkdir(path))

    def link(self, path, what):
        self._write(path, what, lambda: self.tree.link(path), lambda: self.tree.unlink(path))

    def unlink(self, path, what):
        self._write(path, what, lambda: self.tree.unlink(path), lambda: self.tree.link(path))

    def rename_folder(self, src, dst, what):
        self._write(src, what, lambda: self.tree.rename(src, dst), lambda: self.tree.rename(dst, src))

    def move(self, src, dst, what):
        """Move the entry `src` to `dst`, which keeps its name."""
        self._write(
            src,
            what,
            lambda: self.tree.rename(src, _folder_parent(dst)),
            lambda: self.tree.rename(dst, _folder_parent(src)),
        )

    def move_functions(self, moves):
        for src, dst, what in moves:
            if self._rank(dst) is None:
                self.move(src, dst, what)
                continue
            # The target lists the function already: drop the other entry.
            self.unlink(src, what)
            if self._rank(dst) is None:
                self.link(dst, what)


def _plan_moves(tree, links, folder):
    """(path, new path, error text) per entry to move to `folder`; raises if one cannot move.

    `links` name the entries, as several folders can list one function.
    """
    moves = []
    for ea, source in dict.fromkeys(links):
        name = tree.get_entry_name(ida_dirtree.direntry_t(ea, False))
        if not name:
            raise LookupError(f"no function at 0x{ea:x}")
        what = f"cannot move {_function_name(ea)}"
        src = _folder_path(f"{source}/{name}")
        # A folder can have the function's name, and a path then means the folder.
        entry = tree.resolve_path(src)
        if not entry.valid() or entry.isdir or int(entry.idx) != ea:
            raise LookupError(f"{what}: it is not in {source[1:] or 'the root'}")
        if source == folder:
            continue
        dst = _folder_path(f"{folder}/{name}")
        target = tree.resolve_path(dst)
        if target.valid() and (target.isdir or int(target.idx) != ea):
            _check_folder(tree, ida_dirtree.DTE_ALREADY_EXISTS, what)
        moves.append((src, dst, what))
    return moves


def _folder_result(summary):
    return {"ea": None, "summary": summary, "invalidated": ["folders"]}


def _rpc_create_function_folder(params):
    tree = _require_func_dirtree()
    path = _folder_path(params.get("path"))
    if path == "/":
        raise ValueError("a folder needs a name")
    if tree.isdir(path):
        raise ValueError(f"{path[1:]} already exists")
    what = f"cannot create {path[1:]}"
    missing = []
    folder = path
    while not tree.isdir(folder):
        if tree.resolve_path(folder).valid():
            _check_folder(tree, ida_dirtree.DTE_ALREADY_EXISTS, what)
        missing.append(folder)
        folder = _folder_parent(folder)
    moves = _plan_moves(tree, _function_links(params), path)
    with _FolderEdits(tree) as edits:
        for folder in reversed(missing):
            edits.mkdir(folder, what)
        edits.move_functions(moves)
    return _folder_result(f"Created folder {path[1:]}")


def _rpc_rename_function_folder(params):
    tree = _require_func_dirtree()
    path, new_path = _folder_path(params.get("path")), _folder_path(params.get("new_path"))
    if path == "/" or not tree.isdir(path):
        raise LookupError(f"no folder {path[1:]}")
    if new_path == path:
        return _folder_result("")
    # IDA never returns from moving a folder into itself.
    if new_path == "/" or new_path.startswith(path + "/"):
        raise ValueError(f"cannot move {path[1:]} to {new_path}")
    if tree.isdir(new_path):
        raise ValueError(f"{new_path[1:]} already exists")
    with _FolderEdits(tree) as edits:
        edits.rename_folder(path, new_path, f"cannot rename {path[1:]}")
    return _folder_result(f"Renamed folder to {new_path[1:]}")


def _rpc_delete_function_folder(params):
    """Remove a folder, leaving what it held in its parent."""
    tree = _require_func_dirtree()
    path = _folder_path(params.get("path"))
    if path == "/" or not tree.isdir(path):
        raise LookupError(f"no folder {path[1:]}")
    parent = _folder_parent(path)
    members = _function_folders()[0]
    children = []
    for child in members:
        if _folder_parent(child) != path:
            continue
        target = _folder_path(f"{parent}/{child.rsplit('/', 1)[1]}")
        if tree.isdir(target):
            raise ValueError(f"{target[1:]} already exists")
        what = f"cannot move {child[1:]}"
        if tree.resolve_path(target).valid():
            _check_folder(tree, ida_dirtree.DTE_ALREADY_EXISTS, what)
        children.append((child, target, what))
    moves = _plan_moves(tree, [(ea, path) for ea in sorted(members[path])], parent)
    with _FolderEdits(tree) as edits:
        edits.move_functions(moves)
        for child, target, what in children:
            edits.move(child, target, what)
        edits.rmdir(path, f"cannot delete {path[1:]}")
    return _folder_result(f"Deleted folder {path[1:]}")


def _rpc_move_functions(params):
    tree = _require_func_dirtree()
    folder = _folder_path(params.get("folder"))
    if not tree.isdir(folder):
        raise LookupError(f"no folder {folder[1:]}")
    links = _function_links(params)
    moves = _plan_moves(tree, links, folder)
    with _FolderEdits(tree) as edits:
        edits.move_functions(moves)
    eas = {ea for ea, _source in links}
    what = _function_name(links[0][0]) if len(eas) == 1 else f"{len(eas)} functions"
    where = f"to {folder[1:]}" if folder != "/" else "out of its folder"
    return _folder_result(f"Moved {what} {where}")


def _string_encoding(strtype, text):
    try:
        width = ida_nalt.get_strtype_bpu(strtype)
    except Exception:
        width = 1
    if width == 2:
        return "utf16be" if _detect_endian() == "big" else "utf16le"
    if width == 4:
        return "utf32"
    layout = strtype & getattr(ida_nalt, "STRLYT_MASK", 0xFF)
    if layout and layout != getattr(ida_nalt, "STRLYT_TERMCHR", 0):
        return "pascal"
    return "ascii" if text.isascii() else "utf8"


def _rpc_list_strings(params):
    db = _db()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    rx = _regex(params.get("filter"))
    sort = (params.get("sort") or "address").lower()
    need_xrefs_all = sort == "xrefs_desc"

    entries = []
    for item in db.strings.get_all():
        ea = int(item.address)
        length = max(0, int(item.length))
        stype = int(item.internal_type)
        raw = ida_bytes.get_strlit_contents(ea, length, stype) or b""
        text = raw.decode("utf-8", "replace")
        if rx is not None and not (rx.search(text) or rx.search(f"0x{ea:x}")):
            continue
        xrefs = _count_xrefs_to(ea) if need_xrefs_all else 0
        entries.append((ea, text, length, stype, xrefs))

    if sort == "name":
        entries.sort(key=lambda e: e[1].lower())
    elif sort == "size_desc":
        entries.sort(key=lambda e: (-e[2], e[0]))
    elif sort == "xrefs_desc":
        entries.sort(key=lambda e: (-e[4], e[0]))
    else:
        entries.sort(key=lambda e: e[0])

    total = len(entries)
    page = entries[offset : offset + limit]
    items = [
        {
            "ea": ea,
            "text": text,
            "len": length,
            "encoding": _string_encoding(stype, text),
            "seg": _seg_name_at(ea),
            "xrefs": xrefs if need_xrefs_all else _count_xrefs_to(ea),
        }
        for ea, text, length, stype, xrefs in page
    ]
    return {"total": total, "offset": offset, "items": items}


def _rpc_list_imports(params):
    db = _db()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    rx = _regex(params.get("filter"))
    sort = (params.get("sort") or "address").lower()
    need_xrefs_all = sort == "xrefs_desc"

    entries = []
    for imp in db.imports.get_all_imports():
        ea = int(imp.address)
        mod = imp.module_name or ""
        name = imp.name or f"#{imp.ordinal}"
        ordinal = int(imp.ordinal) if getattr(imp, "ordinal", None) not in (None, 0) else None
        if rx is not None and not (rx.search(f"{mod}!{name}") or rx.search(f"0x{ea:x}")):
            continue
        xrefs = _count_xrefs_to(ea) if need_xrefs_all else 0
        entries.append((ea, mod, name, ordinal, xrefs))

    if sort == "name":
        entries.sort(key=lambda e: (e[2].lower(), e[1].lower()))
    elif sort == "xrefs_desc":
        entries.sort(key=lambda e: (-e[4], e[0]))
    else:
        entries.sort(key=lambda e: e[0])

    total = len(entries)
    page = entries[offset : offset + limit]
    items = [
        {
            "ea": ea,
            "module": mod,
            "name": name,
            "ordinal": ordinal,
            "xrefs": xrefs if need_xrefs_all else _count_xrefs_to(ea),
        }
        for ea, mod, name, ordinal, xrefs in page
    ]
    return {"total": total, "offset": offset, "items": items}


def _rpc_list_exports(params):
    db = _db()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    rx = _regex(params.get("filter"))
    sort = (params.get("sort") or "address").lower()

    entries = []
    for e in db.entries.get_all():
        ea = int(e.address)
        name = e.name or f"ord_{e.ordinal}"
        ordinal = int(e.ordinal) if getattr(e, "ordinal", None) is not None else None
        fwd = getattr(e, "forwarder_name", None) or None
        if rx is not None and not (rx.search(name) or (fwd and rx.search(fwd)) or rx.search(f"0x{ea:x}")):
            continue
        entries.append((ea, name, ordinal, fwd))

    if sort == "name":
        entries.sort(key=lambda e: e[1].lower())
    else:
        entries.sort(key=lambda e: e[0])

    total = len(entries)
    page = entries[offset : offset + limit]
    items = [
        {"ea": ea, "name": name, "ordinal": ordinal, "forwarder": fwd}
        for ea, name, ordinal, fwd in page
    ]
    return {"total": total, "offset": offset, "items": items}


# ---------------------------------------------------------------------------
# Local Types (ida_typeinf)
# ---------------------------------------------------------------------------


def _type_kind(tif):
    if tif.is_union():
        return "union"
    if tif.is_struct():
        return "struct"
    if tif.is_enum():
        return "enum"
    return "typedef"


def _tif_size(tif):
    sz = tif.get_size()
    badsize = getattr(ida_typeinf, "BADSIZE", 0xFFFFFFFFFFFFFFFF)
    if sz is None or sz == badsize or sz < 0 or sz >= (1 << 63):
        return 0
    return int(sz)


def _tif_summary_details(tif):
    kind = _type_kind(tif)
    size = _tif_size(tif)
    align = 0
    member_count = 0
    if kind in ("struct", "union"):
        udt = ida_typeinf.udt_type_data_t()
        if tif.get_udt_details(udt):
            member_count = int(udt.size())
            align = max(0, int(getattr(udt, "effalign", 0) or 0))
    elif kind == "enum":
        edt = ida_typeinf.enum_type_data_t()
        if tif.get_enum_details(edt):
            member_count = int(edt.size())
            align = size if size in (1, 2, 4, 8) else 0
    if align == 0 and hasattr(tif, "get_alignment"):
        try:
            a = int(tif.get_alignment())
            if a > 0:
                align = a
        except Exception:
            pass
    return kind, size, align, member_count


def _rpc_list_types(params):
    _db()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    rx = _regex(params.get("filter"))

    til = ida_typeinf.get_idati()
    if til is None:
        return {"total": 0, "offset": offset, "items": []}

    limit_ord = _ordinal_limit(til)
    entries = []
    for ordinal in range(1, limit_ord):
        tif = ida_typeinf.tinfo_t()
        if not tif.get_numbered_type(til, ordinal):
            continue
        name = tif.get_type_name() or ""
        if not name:
            continue
        if rx is not None and not rx.search(name):
            continue
        kind, size, align, member_count = _tif_summary_details(tif)
        entries.append(
            {
                "name": name,
                "kind": kind,
                "size": size,
                "align": align,
                "member_count": member_count,
            }
        )

    entries.sort(key=lambda e: e["name"].lower())
    total = len(entries)
    return {"total": total, "offset": offset, "items": entries[offset : offset + limit]}


def _rpc_type_detail(params):
    _db()
    name = (params.get("name") or "").strip()
    if not name:
        raise ValueError("type_detail requires a type name")
    til = ida_typeinf.get_idati()
    if til is None:
        raise LookupError(f"no local type library available")

    tif = ida_typeinf.tinfo_t()
    if not tif.get_named_type(til, name):
        raise LookupError(f"type not found: {name}")

    kind, size, align, _ = _tif_summary_details(tif)
    pr_flags = (
        getattr(ida_typeinf, "PRTYPE_MULTI", 0)
        | getattr(ida_typeinf, "PRTYPE_TYPE", 0)
        | getattr(ida_typeinf, "PRTYPE_SEMI", 0)
        | getattr(ida_typeinf, "PRTYPE_DEF", 0)
    )
    try:
        c_decl = tif._print(name, pr_flags) or str(tif)
    except Exception:
        c_decl = str(tif)

    members = []
    if kind in ("struct", "union"):
        udt = ida_typeinf.udt_type_data_t()
        if tif.get_udt_details(udt):
            for udm in udt:
                m_off = max(0, int(udm.offset) // 8)
                m_sz = max(0, int(udm.size) // 8)
                m_cmt = getattr(udm, "cmt", None) or None
                members.append(
                    {
                        "offset": m_off,
                        "name": udm.name or "",
                        "ty": str(udm.type),
                        "size": m_sz,
                        "comment": m_cmt,
                    }
                )
    elif kind == "enum":
        edt = ida_typeinf.enum_type_data_t()
        if tif.get_enum_details(edt):
            for edm in edt:
                m_val = int(edm.value) & 0xFFFFFFFFFFFFFFFF
                m_cmt = getattr(edm, "cmt", None) or None
                members.append(
                    {
                        "offset": m_val,
                        "name": edm.name or "",
                        "ty": "",
                        "size": size,
                        "comment": m_cmt,
                    }
                )

    return {
        "name": name,
        "kind": kind,
        "size": size,
        "align": align,
        "c_decl": c_decl,
        "members": members,
    }


# ---------------------------------------------------------------------------
# Xrefs, Bytes, EA Info, Search, Patched Bytes
# ---------------------------------------------------------------------------


def _xref_kind_label(xtype, is_code):
    if is_code:
        if xtype in (ida_xref.fl_CN, ida_xref.fl_CF):
            return "call"
        if xtype in (ida_xref.fl_JN, ida_xref.fl_JF):
            return "jump"
        return "jump"
    if xtype == ida_xref.dr_R:
        return "read"
    if xtype == ida_xref.dr_W:
        return "write"
    if xtype == ida_xref.dr_O:
        return "offset"
    return "data"


def _ea_preview(ea):
    tagged = ida_lines.generate_disasm_line(ea, 0) or ""
    plain = ida_lines.tag_remove(tagged).strip()
    if plain:
        return " ".join(plain.split())
    return name_of(ea)


def _rpc_xrefs(params):
    _db()
    ea = _parse_ea(params["ea"])
    max_entries = 500

    to_list = []
    xb = ida_xref.xrefblk_t()
    ok = xb.first_to(ea, ida_xref.XREF_NOFLOW)
    while ok and len(to_list) < max_entries:
        if xb.type != ida_xref.fl_F:
            src = int(xb.frm)
            to_list.append(
                {
                    "ea": src,
                    "func": _func_name(src),
                    "kind": _xref_kind_label(xb.type, bool(xb.iscode)),
                    "preview": _ea_preview(src),
                }
            )
        ok = xb.next_to()

    from_list = []
    f = _get_func(ea)
    sources = list(idautils.FuncItems(f.start_ea)) if f is not None and int(f.start_ea) == ea else [ea]
    seen_from = set()
    for src in sources:
        if len(from_list) >= max_entries:
            break
        xb = ida_xref.xrefblk_t()
        ok = xb.first_from(src, ida_xref.XREF_NOFLOW)
        while ok and len(from_list) < max_entries:
            if xb.type != ida_xref.fl_F and xb.to != ida_idaapi.BADADDR:
                dst = int(xb.to)
                kind = _xref_kind_label(xb.type, bool(xb.iscode))
                key = (dst, kind)
                if key not in seen_from:
                    seen_from.add(key)
                    from_list.append(
                        {
                            "ea": dst,
                            "func": _func_name(dst),
                            "kind": kind,
                            "preview": _ea_preview(dst),
                        }
                    )
            ok = xb.next_from()

    return {"ea": int(ea), "name": name_of(ea), "to": to_list, "from": from_list}


def _rpc_read_bytes(params):
    _db()
    ea = _parse_ea(params["ea"])
    size = max(0, min(1024 * 1024, int(params.get("size") or 0)))
    raw = ida_bytes.get_bytes(ea, size) or b""
    return {
        "ea": int(ea),
        "bytes": list(raw),
        "file_offset": _file_offset(ea),
    }


def _rpc_ea_info(params):
    _db()
    ea = _parse_ea(params["ea"])
    name = ida_name.get_name(ea) or None
    dem = _demangle(name) if name else None
    f = _get_func(ea)
    func_ea = int(f.start_ea) if f is not None else None
    func_name = ida_funcs.get_func_name(func_ea) if func_ea is not None else None

    ty = None
    tif = ida_typeinf.tinfo_t()
    if ida_nalt.get_tinfo(tif, ea):
        ty = str(tif)

    cmt = ida_bytes.get_cmt(ea, False) or None
    rpt = ida_bytes.get_cmt(ea, True) or None
    raw = ida_bytes.get_bytes(ea, 16) or b""
    anterior_lines = _extra_comments(ea, ida_lines.E_PREV)
    posterior_lines = _extra_comments(ea, ida_lines.E_NEXT)
    anterior = "\n".join(anterior_lines) if anterior_lines else None
    posterior = "\n".join(posterior_lines) if posterior_lines else None
    item_color = _get_item_color_rgb(ea)
    func_flags = _func_flags(f) if f is not None else None

    return {
        "ea": int(ea),
        "file_offset": _file_offset(ea),
        "seg": _seg_name_at(ea),
        "name": name,
        "demangled": dem,
        "func_name": func_name,
        "func_ea": func_ea,
        "ty": ty,
        "comment": cmt,
        "rpt_comment": rpt,
        "raw_bytes": list(raw),
        "anterior": anterior,
        "posterior": posterior,
        "item_color": item_color,
        "func_flags": func_flags,
    }


def _search_bytes(query, limit):
    """Search hex byte pattern with ?? wildcards across mapped segments."""
    tokens = query.replace(",", " ").split()
    if len(tokens) == 1 and len(tokens[0]) > 2 and len(tokens[0]) % 2 == 0:
        s = tokens[0]
        tokens = [s[i : i + 2] for i in range(0, len(s), 2)]
    pattern = []
    mask = []
    ida_pat_parts = []
    for tok in tokens:
        t = tok.strip()
        if not t:
            continue
        if t in ("?", "??"):
            pattern.append(0)
            mask.append(0)
            ida_pat_parts.append("?")
        else:
            b = int(t, 16)
            if not 0 <= b <= 0xFF:
                raise ValueError(f"invalid hex byte: {t}")
            pattern.append(b)
            mask.append(0xFF)
            ida_pat_parts.append(f"{b:02X}")
    if not pattern:
        return []

    hits = []
    ida_pat = " ".join(ida_pat_parts)
    use_find_bytes = hasattr(ida_bytes, "find_bytes")

    for seg_name, start_ea, end_ea, _perm, _sclass, _bitness in _segments_full():
        if len(hits) >= limit:
            break
        if use_find_bytes:
            cur = start_ea
            while cur < end_ea and len(hits) < limit:
                found = ida_bytes.find_bytes(
                    ida_pat,
                    cur,
                    range_end=end_ea,
                    flags=getattr(ida_bytes, "BIN_SEARCH_FORWARD", 0),
                )
                if found == ida_idaapi.BADADDR or found < cur or found >= end_ea:
                    break
                fea = int(found)
                hits.append(
                    {
                        "ea": fea,
                        "context": _func_name(fea) or seg_name,
                        "preview": _ea_preview(fea),
                    }
                )
                cur = fea + 1
            continue

        # Portable fallback: chunked scan over segment bytes
        chunk_size = 1024 * 1024
        pat_len = len(pattern)
        pos = start_ea
        while pos < end_ea and len(hits) < limit:
            read_len = min(end_ea - pos, chunk_size + pat_len - 1)
            data = ida_bytes.get_bytes(pos, read_len)
            if not data or len(data) < pat_len:
                pos += chunk_size
                continue
            limit_i = len(data) - pat_len + 1
            first_b, first_m = pattern[0], mask[0]
            for i in range(limit_i):
                if (data[i] & first_m) != first_b:
                    continue
                matched = True
                for j in range(1, pat_len):
                    if (data[i + j] & mask[j]) != pattern[j]:
                        matched = False
                        break
                if matched:
                    fea = pos + i
                    hits.append(
                        {
                            "ea": int(fea),
                            "context": _func_name(fea) or seg_name,
                            "preview": _ea_preview(fea),
                        }
                    )
                    if len(hits) >= limit:
                        break
            pos += chunk_size
    return hits


def _search_immediate(query, limit):
    db = _db()
    s = query.strip()
    val = int(s, 16) if s[:2].lower() == "0x" else int(s, 0)
    hits = []
    cur = int(db.minimum_ea)
    max_ea = int(db.maximum_ea)
    flags = ida_search.SEARCH_DOWN | ida_search.SEARCH_NEXT
    first = True
    while cur < max_ea and len(hits) < limit:
        res = ida_search.find_imm(cur, ida_search.SEARCH_DOWN if first else flags, val)
        first = False
        fea = res[0] if isinstance(res, tuple) else res
        if fea == ida_idaapi.BADADDR or fea >= max_ea:
            break
        fea = int(fea)
        hits.append(
            {
                "ea": fea,
                "context": _func_name(fea) or _seg_name_at(fea),
                "preview": _ea_preview(fea),
            }
        )
        cur = fea
    return hits


def _search_text(query, limit):
    db = _db()
    rx = _regex(query)
    if rx is None:
        return []
    hits = []
    seen = set()

    # 1. Names
    for ea, name in idautils.Names():
        if len(hits) >= limit:
            return hits
        dem = _demangle(name)
        if rx.search(name) or (dem and rx.search(dem)):
            iea = int(ea)
            if iea not in seen:
                seen.add(iea)
                hits.append(
                    {
                        "ea": iea,
                        "context": _func_name(iea) or _seg_name_at(iea),
                        "preview": dem or name,
                    }
                )

    # 2. Strings
    for item in db.strings.get_all():
        if len(hits) >= limit:
            return hits
        iea = int(item.address)
        if iea in seen:
            continue
        raw = ida_bytes.get_strlit_contents(iea, item.length, item.internal_type) or b""
        text = raw.decode("utf-8", "replace")
        if rx.search(text):
            seen.add(iea)
            hits.append(
                {
                    "ea": iea,
                    "context": _seg_name_at(iea),
                    "preview": json.dumps(text[:160], ensure_ascii=False),
                }
            )

    # 3. Disassembly lines (bounded scan across code items)
    checked = 0
    max_scan = 200_000
    for seg_name, start_ea, end_ea, _perm, _sclass, _bitness in _segments_full():
        if len(hits) >= limit or checked >= max_scan:
            break
        ea = start_ea
        while ea < end_ea and len(hits) < limit and checked < max_scan:
            flags = ida_bytes.get_flags(ea)
            if ida_bytes.is_code(flags):
                checked += 1
                if ea not in seen:
                    plain = ida_lines.tag_remove(ida_lines.generate_disasm_line(ea, 0) or "")
                    if rx.search(plain):
                        seen.add(ea)
                        hits.append(
                            {
                                "ea": int(ea),
                                "context": _func_name(ea) or seg_name,
                                "preview": " ".join(plain.split()),
                            }
                        )
                ea += max(1, int(ida_bytes.get_item_size(ea)))
            elif ida_bytes.is_data(flags):
                ea += max(1, int(ida_bytes.get_item_size(ea)))
            else:
                ea = _next_defined(ea, end_ea)
    return hits


def _rpc_search(params):
    _db()
    kind = (params.get("kind") or "text").lower()
    query = (params.get("query") or "").strip()
    limit = max(1, min(1000, int(params.get("limit") or 100)))
    if not query:
        return []
    if kind == "bytes":
        return _search_bytes(query, limit)
    if kind == "immediate":
        return _search_immediate(query, limit)
    if kind == "text":
        return _search_text(query, limit)
    raise ValueError(f"unknown search kind: {kind}")


def _rpc_patched_bytes(params):
    db = _db()
    out = []

    def _visit(ea, fpos, org_val, patch_val):
        out.append(
            {
                "ea": int(ea),
                "original": int(org_val) & 0xFF,
                "patched": int(patch_val) & 0xFF,
            }
        )
        return 0

    ida_bytes.visit_patched_bytes(db.minimum_ea, db.maximum_ea, _visit)
    return out


# ---------------------------------------------------------------------------
# Mutation RPCs (returning MutationResult)
# ---------------------------------------------------------------------------


def _rpc_rename(params):
    ea = resolve(params["target"])
    new_name = params["name"]
    if not ida_name.set_name(ea, new_name, ida_name.SN_CHECK | ida_name.SN_NOWARN):
        raise ValueError(f"rename failed at 0x{ea:x}")
    _mark_cfunc_dirty_if_needed(ea)
    _invalidate_linear_cache()
    actual = ida_name.get_name(ea) or new_name
    return {
        "ea": int(ea),
        "summary": f"Renamed 0x{ea:x} to {actual}",
        "invalidated": ["disasm", "cfg", "pseudo", "functions", "tables"],
    }


def _rpc_rename_lvar(params):
    _db()
    ea = _parse_ea(params["func_ea"])
    old_name = params["old_name"]
    new_name = params["new_name"]
    f = _get_func(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    func_ea = int(f.start_ea)
    if not _HAS_HEXRAYS:
        raise RuntimeError("Hex-Rays decompiler is not available")
    ok = ida_hexrays.rename_lvar(func_ea, old_name, new_name)
    if not ok:
        # Ensure cfunc is initialized and retry
        ida_hexrays.decompile(func_ea)
        _arm_sigint()
        ok = ida_hexrays.rename_lvar(func_ea, old_name, new_name)
    if not ok:
        raise ValueError(f"failed to rename local variable {old_name!r} to {new_name!r} at 0x{func_ea:x}")
    _mark_dirty()
    ida_hexrays.mark_cfunc_dirty(func_ea)
    return {
        "ea": func_ea,
        "summary": f"Renamed {old_name} to {new_name}",
        "invalidated": ["pseudo"],
    }


def _rpc_comment(params):
    _db()
    target = params.get("ea") if "ea" in params else params.get("target")
    ea = _parse_ea(target)
    text = params.get("text") or ""
    repeatable = bool(params.get("repeatable", False))
    kind = (params.get("kind") or ("repeatable" if repeatable else "regular")).lower()

    if kind == "anterior":
        if text:
            ida_lines.update_extra_cmt(ea, ida_lines.E_PREV, text)
        else:
            ida_lines.del_extra_cmt(ea, ida_lines.E_PREV)
        _invalidate_linear_cache()
        return {
            "ea": int(ea),
            "summary": f"Updated anterior comment at 0x{ea:x}",
            "invalidated": ["disasm", "cfg"],
        }
    if kind == "posterior":
        if text:
            ida_lines.update_extra_cmt(ea, ida_lines.E_NEXT, text)
        else:
            ida_lines.del_extra_cmt(ea, ida_lines.E_NEXT)
        _invalidate_linear_cache()
        return {
            "ea": int(ea),
            "summary": f"Updated posterior comment at 0x{ea:x}",
            "invalidated": ["disasm", "cfg"],
        }
    if kind == "pseudo":
        if not _HAS_HEXRAYS:
            raise RuntimeError("Hex-Rays decompiler is not available")
        f = _get_func(ea)
        if f is None:
            raise LookupError(f"no function at 0x{ea:x}")
        cfunc = ida_hexrays.decompile(int(f.start_ea))
        _arm_sigint()
        if cfunc is None:
            raise RuntimeError(f"decompile failed at 0x{f.start_ea:x}")
        tl = ida_hexrays.treeloc_t()
        tl.ea = ea
        tl.itp = ida_hexrays.ITP_SEMI
        cfunc.set_user_cmt(tl, text)
        cfunc.save_user_cmts()
        _mark_dirty()
        return {
            "ea": int(ea),
            "summary": f"Updated pseudocode comment at 0x{ea:x}",
            "invalidated": ["pseudo"],
        }

    rpt = kind == "repeatable" or repeatable
    if not ida_bytes.set_cmt(ea, text, rpt):
        raise ValueError(f"comment failed at 0x{ea:x}")
    f = _get_func(ea)
    if f is not None and int(f.start_ea) == ea:
        _set_func_cmt(ea, text, rpt)
    return {
        "ea": int(ea),
        "summary": f"Updated comment at 0x{ea:x}",
        "invalidated": ["disasm", "cfg", "pseudo"],
    }


def _rpc_set_type(params):
    res = set_type(params["target"], params["decl"])
    ea = int(res["ea"], 16)
    return {
        "ea": ea,
        "summary": f"Applied type {res['type']} at 0x{ea:x}",
        "invalidated": ["disasm", "cfg", "pseudo", "types"],
    }


def _rpc_upsert_type(params):
    _db()
    decl = (params.get("decl") or "").strip()
    if not decl:
        raise ValueError("upsert_type requires a C declaration")
    if not decl.endswith(";"):
        decl += ";"
    til = ida_typeinf.get_idati()
    if til is None:
        raise RuntimeError("no local type library available")
    errors = ida_typeinf.parse_decls(til, decl, None, ida_typeinf.HTI_DCL)
    if errors:
        raise ValueError(f"failed to parse type declaration ({errors} error(s))")
    _mark_dirty()
    return {
        "ea": None,
        "summary": "Updated local type",
        "invalidated": ["types", "disasm", "pseudo"],
    }


def _rpc_delete_type(params):
    _db()
    name = (params.get("name") or "").strip()
    if not name:
        raise ValueError("delete_type requires a type name")
    til = ida_typeinf.get_idati()
    if til is None:
        raise RuntimeError("no local type library available")
    ok = False
    if hasattr(ida_typeinf, "del_named_type"):
        ok = bool(ida_typeinf.del_named_type(til, name, ida_typeinf.NTF_TYPE))
    if not ok:
        ordinal = ida_typeinf.get_type_ordinal(til, name)
        if ordinal > 0 and hasattr(ida_typeinf, "del_numbered_type"):
            ok = bool(ida_typeinf.del_numbered_type(til, ordinal))
    if not ok:
        raise LookupError(f"could not delete type: {name}")
    _mark_dirty()
    return {
        "ea": None,
        "summary": f"Deleted type {name}",
        "invalidated": ["types", "disasm", "pseudo"],
    }


def _rpc_make_code(params):
    _db()
    ea = _parse_ea(params["ea"])
    length = ida_ua.create_insn(ea)
    if not length:
        raise ValueError(f"cannot create instruction at 0x{ea:x}")
    ida_auto.auto_wait()
    _arm_sigint()
    _invalidate_linear_cache()
    return {
        "ea": int(ea),
        "summary": f"Defined code at 0x{ea:x} ({length} bytes)",
        "invalidated": ["disasm", "cfg", "nav_band"],
    }


def _rpc_make_data(params):
    _db()
    ea = _parse_ea(params["ea"])
    size = int(params.get("size") or 1)
    creators = {
        1: ida_bytes.create_byte,
        2: ida_bytes.create_word,
        4: ida_bytes.create_dword,
        8: ida_bytes.create_qword,
    }
    creator = creators.get(size)
    if creator is None:
        raise ValueError(f"unsupported data size: {size} (expected 1, 2, 4, or 8)")
    if not creator(ea, size, True):
        ida_bytes.del_items(ea, ida_bytes.DELIT_SIMPLE, size)
        if not creator(ea, size, True):
            raise ValueError(f"cannot define {size}-byte data at 0x{ea:x}")
    _invalidate_linear_cache()
    return {
        "ea": int(ea),
        "summary": f"Defined {size}-byte data at 0x{ea:x}",
        "invalidated": ["disasm", "nav_band"],
    }


def _rpc_make_string(params):
    _db()
    ea = _parse_ea(params["ea"])
    if not ida_bytes.create_strlit(ea, 0, ida_nalt.STRTYPE_C):
        raise ValueError(f"cannot define string at 0x{ea:x}")
    _invalidate_linear_cache()
    return {
        "ea": int(ea),
        "summary": f"Defined string at 0x{ea:x}",
        "invalidated": ["disasm", "strings", "nav_band"],
    }


def _rpc_make_array(params):
    _db()
    ea = _parse_ea(params["ea"])
    count = int(params.get("count") or 0)
    if count < 1:
        raise ValueError("array count must be >= 1")
    flags = ida_bytes.get_flags(ea)
    if not ida_bytes.is_data(flags):
        ida_bytes.create_byte(ea, 1, True)
        flags = ida_bytes.get_flags(ea)
    elem_size = max(1, int(ida_bytes.get_item_size(ea)))
    data_flag = flags & ida_bytes.DT_TYPE
    if not data_flag:
        data_flag = ida_bytes.FF_BYTE
    if not ida_bytes.create_data(ea, data_flag, elem_size * count, ida_idaapi.BADADDR):
        raise ValueError(f"cannot create array of {count} items at 0x{ea:x}")
    _invalidate_linear_cache()
    return {
        "ea": int(ea),
        "summary": f"Defined array[{count}] at 0x{ea:x}",
        "invalidated": ["disasm", "nav_band"],
    }


def _rpc_undefine(params):
    _db()
    ea = _parse_ea(params["ea"])
    if not ida_bytes.del_items(ea, ida_bytes.DELIT_SIMPLE, 1):
        raise ValueError(f"cannot undefine item at 0x{ea:x}")
    _invalidate_linear_cache()
    return {
        "ea": int(ea),
        "summary": f"Undefined item at 0x{ea:x}",
        "invalidated": ["disasm", "cfg", "functions", "strings", "nav_band"],
    }


def _rpc_make_function(params):
    target = params.get("ea") if "ea" in params else params.get("target")
    res = make_function(target)
    ea = int(res["ea"], 16)
    return {
        "ea": ea,
        "summary": f"Created function {res['name']} at 0x{ea:x}",
        "invalidated": ["disasm", "cfg", "functions", "nav_band"],
    }


def _set_operand_repr_impl(ea, op_index, rep, target=None, delta=None):
    """Shared implementation for set_operand_repr and set_operand_repr_ex."""
    rep = (rep or "hex").lower()
    if rep == "hex":
        ok = ida_bytes.op_hex(ea, op_index)
    elif rep == "decimal":
        ok = ida_bytes.op_dec(ea, op_index)
    elif rep == "octal":
        ok = ida_bytes.op_oct(ea, op_index)
    elif rep == "binary":
        ok = ida_bytes.op_bin(ea, op_index)
    elif rep == "float":
        ok = ida_bytes.op_flt(ea, op_index)
    elif rep == "char":
        ok = ida_bytes.op_chr(ea, op_index)
    elif rep == "offset":
        ok = ida_offset.op_plain_offset(ea, op_index, int(delta or 0))
    elif rep == "leading_zeroes":
        ok = ida_bytes.toggle_lzero(ea, op_index)
    elif rep == "stack_var":
        ok = ida_bytes.op_stkvar(ea, op_index)
    elif rep == "struct_offset":
        tname = (target or "").strip()
        if not tname:
            raise ValueError("struct_offset requires a target structure name")
        parts = [p.strip() for p in tname.split(".") if p.strip()]
        path = []
        for part in parts:
            tid = _resolve_type_tid(part)
            if tid == ida_idaapi.BADADDR:
                raise LookupError(f"structure not found: {part}")
            path.append(tid)
        insn = ida_ua.insn_t()
        if not ida_ua.decode_insn(insn, ea):
            raise ValueError(f"cannot decode instruction at 0x{ea:x}")
        d = int(delta or 0)
        try:
            ok = ida_bytes.op_stroff(insn, op_index, path, d)
        except TypeError:
            arr = ida_pro.tid_array(len(path))
            for idx, tid in enumerate(path):
                arr[idx] = tid
            ok = ida_bytes.op_stroff(insn, op_index, arr.cast(), len(path), d)
    elif rep == "enum":
        tname = (target or "").strip()
        if not tname:
            raise ValueError("enum operand repr requires a target enum name")
        eid = _resolve_type_tid(tname)
        if eid == ida_idaapi.BADADDR:
            raise LookupError(f"enum not found: {tname}")
        ok = ida_bytes.op_enum(ea, op_index, eid, 0)
    elif rep == "negate":
        ok = ida_bytes.toggle_sign(ea, op_index)
    elif rep == "invert":
        ok = ida_bytes.toggle_bnot(ea, op_index)
    elif rep == "manual":
        ok = ida_bytes.set_forced_operand(ea, op_index, target or "")
    elif rep == "clear":
        ok1 = bool(ida_bytes.clr_op_type(ea, op_index))
        ok2 = False
        if hasattr(ida_bytes, "is_forced_operand") and ida_bytes.is_forced_operand(ea, op_index):
            ok2 = bool(ida_bytes.set_forced_operand(ea, op_index, ""))
        ok = ok1 or ok2
    else:
        raise ValueError(f"unknown operand representation: {rep}")
    if not ok:
        raise ValueError(f"failed to change operand {op_index} to {rep} at 0x{ea:x}")
    _mark_dirty()
    return {
        "ea": int(ea),
        "summary": f"Changed operand {op_index} at 0x{ea:x} to {rep}",
        "invalidated": ["disasm", "cfg"],
    }


def _rpc_set_operand_repr(params):
    _db()
    ea = _parse_ea(params["ea"])
    op_index = int(params.get("op_index") or 0)
    return _set_operand_repr_impl(ea, op_index, params.get("repr") or "hex")


def _rpc_set_operand_repr_ex(params):
    _db()
    ea = _parse_ea(params["ea"])
    op_index = int(params.get("op_index") or 0)
    return _set_operand_repr_impl(
        ea,
        op_index,
        params.get("repr") or "hex",
        target=params.get("target"),
        delta=params.get("delta"),
    )


def _rpc_make_string_ex(params):
    _db()
    ea = _parse_ea(params["ea"])
    enc = (params.get("encoding") or "c").lower()
    length = params.get("length")
    str_len = int(length) if length is not None and int(length) > 0 else 0

    strtype_map = {
        "c": ida_nalt.STRTYPE_C,
        "utf16_le": getattr(ida_nalt, "STRTYPE_C_16", ida_nalt.STRTYPE_C),
        "utf16_be": getattr(ida_nalt, "STRTYPE_C_16", ida_nalt.STRTYPE_C),
        "utf32_le": getattr(ida_nalt, "STRTYPE_C_32", ida_nalt.STRTYPE_C),
        "utf32_be": getattr(ida_nalt, "STRTYPE_C_32", ida_nalt.STRTYPE_C),
        "pascal1": getattr(ida_nalt, "STRTYPE_PASCAL", ida_nalt.STRTYPE_C),
        "pascal2": getattr(ida_nalt, "STRTYPE_LEN2", ida_nalt.STRTYPE_PASCAL),
        "pascal4": getattr(ida_nalt, "STRTYPE_LEN4", ida_nalt.STRTYPE_PASCAL),
        "delphi": getattr(ida_nalt, "STRTYPE_PASCAL", ida_nalt.STRTYPE_C),
    }
    if enc not in strtype_map:
        raise ValueError(f"unknown string encoding: {enc}")
    strtype = strtype_map[enc]

    if not ida_bytes.create_strlit(ea, str_len, strtype):
        if str_len > 0:
            ida_bytes.del_items(ea, ida_bytes.DELIT_SIMPLE, str_len)
        else:
            ida_bytes.del_items(ea, ida_bytes.DELIT_SIMPLE, 1)
        if not ida_bytes.create_strlit(ea, str_len, strtype):
            raise ValueError(f"cannot define {enc} string at 0x{ea:x}")
    _invalidate_linear_cache()
    _mark_dirty()
    return {
        "ea": int(ea),
        "summary": f"Defined {enc} string at 0x{ea:x}",
        "invalidated": ["disasm", "strings", "nav_band"],
    }


def _rpc_make_data_ex(params):
    _db()
    ea = _parse_ea(params["ea"])
    kind = (params.get("kind") or "byte").lower()
    struct_name = (params.get("struct_name") or "").strip() or None
    raw_count = params.get("count")
    count = max(1, int(raw_count)) if raw_count is not None else 1

    if kind == "align":
        align_len = int(raw_count) if (raw_count is not None and int(raw_count) > 0) else 0
        alignment = 0 if align_len > 0 else 4
        if not ida_bytes.create_align(ea, align_len, alignment):
            raise ValueError(f"cannot define alignment at 0x{ea:x}")
        _invalidate_linear_cache()
        _mark_dirty()
        return {
            "ea": int(ea),
            "summary": f"Defined alignment at 0x{ea:x}",
            "invalidated": ["disasm", "nav_band"],
        }

    if kind == "struct":
        if not struct_name:
            raise ValueError("make_data_ex with kind='struct' requires struct_name")
        tid = _resolve_type_tid(struct_name)
        if tid == ida_idaapi.BADADDR:
            raise LookupError(f"structure not found: {struct_name}")
        elem_size = 0
        til = ida_typeinf.get_idati()
        if til is not None:
            tif = ida_typeinf.tinfo_t()
            if tif.get_named_type(til, struct_name):
                elem_size = _tif_size(tif)
        if elem_size <= 0 and ida_struct is not None and hasattr(ida_struct, "get_struc_size"):
            try:
                elem_size = int(ida_struct.get_struc_size(tid))
            except Exception:
                elem_size = 0
        total_size = elem_size * count if elem_size > 0 else 0
        if not ida_bytes.create_struct(ea, total_size, tid):
            if total_size > 0:
                ida_bytes.del_items(ea, ida_bytes.DELIT_SIMPLE, total_size)
            if not ida_bytes.create_struct(ea, total_size, tid):
                raise ValueError(f"cannot create struct {struct_name} at 0x{ea:x}")
        _invalidate_linear_cache()
        _mark_dirty()
        suffix = f"[{count}]" if count > 1 else ""
        return {
            "ea": int(ea),
            "summary": f"Defined {struct_name}{suffix} at 0x{ea:x}",
            "invalidated": ["disasm", "nav_band"],
        }

    scalar_map = {
        "byte": (ida_bytes.create_byte, 1),
        "word": (ida_bytes.create_word, 2),
        "dword": (ida_bytes.create_dword, 4),
        "qword": (ida_bytes.create_qword, 8),
        "oword": (getattr(ida_bytes, "create_oword", None), 16),
        "float": (getattr(ida_bytes, "create_float", None), 4),
        "double": (getattr(ida_bytes, "create_double", None), 8),
    }
    entry = scalar_map.get(kind)
    if entry is None or entry[0] is None:
        raise ValueError(f"unsupported data kind: {kind}")
    creator, elem_size = entry
    total_size = elem_size * count
    if not creator(ea, total_size, True):
        ida_bytes.del_items(ea, ida_bytes.DELIT_SIMPLE, total_size)
        if not creator(ea, total_size, True):
            raise ValueError(f"cannot define {kind} at 0x{ea:x}")
    _invalidate_linear_cache()
    _mark_dirty()
    suffix = f"[{count}]" if count > 1 else ""
    return {
        "ea": int(ea),
        "summary": f"Defined {kind}{suffix} at 0x{ea:x}",
        "invalidated": ["disasm", "nav_band"],
    }


def _rpc_delete_function(params):
    _db()
    ea = _parse_ea(params["ea"])
    f = _get_func(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    func_ea = int(f.start_ea)
    if not ida_funcs.del_func(func_ea):
        raise ValueError(f"cannot delete function at 0x{func_ea:x}")
    _invalidate_linear_cache()
    _mark_dirty()
    return {
        "ea": func_ea,
        "summary": f"Deleted function at 0x{func_ea:x}",
        "invalidated": ["disasm", "cfg", "functions", "nav_band"],
    }


def _rpc_set_func_end(params):
    _db()
    ea = _parse_ea(params["ea"])
    end_ea = _parse_ea(params["end_ea"])
    f = _get_func(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    func_ea = int(f.start_ea)
    if not ida_funcs.set_func_end(func_ea, end_ea):
        raise ValueError(f"cannot set function end of 0x{func_ea:x} to 0x{end_ea:x}")
    _invalidate_linear_cache()
    _mark_cfunc_dirty_if_needed(func_ea)
    _mark_dirty()
    return {
        "ea": func_ea,
        "summary": f"Set end of function 0x{func_ea:x} to 0x{end_ea:x}",
        "invalidated": ["disasm", "cfg", "functions", "pseudo", "nav_band"],
    }


def _rpc_edit_function(params):
    _db()
    ea = _parse_ea(params["ea"])
    f = _get_func(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    cur_ea = int(f.start_ea)

    start_ea = params.get("start_ea")
    if start_ea is not None:
        new_start = _parse_ea(start_ea)
        if new_start != cur_ea:
            res = ida_funcs.set_func_start(cur_ea, new_start)
            ok_code = getattr(ida_funcs, "MOVE_FUNC_OK", 0)
            if res != ok_code:
                raise ValueError(f"set_func_start failed (code {res}) for 0x{cur_ea:x} -> 0x{new_start:x}")
            cur_ea = new_start

    end_ea = params.get("end_ea")
    if end_ea is not None:
        new_end = _parse_ea(end_ea)
        if not ida_funcs.set_func_end(cur_ea, new_end):
            raise ValueError(f"set_func_end failed for 0x{cur_ea:x} -> 0x{new_end:x}")

    noreturn = params.get("noreturn")
    library = params.get("library")
    thunk = params.get("thunk")
    color = params.get("color")

    if any(v is not None for v in (noreturn, library, thunk, color)):
        updated = False
        if ida_pro.IDA_SDK_VERSION >= 950 and hasattr(ida_funcs, "set_func_entry_info"):
            info = _get_func(cur_ea)
            if info is not None:
                flags = _func_flags(info)
                if noreturn is not None:
                    flags = (flags | ida_funcs.FUNC_NORET) if noreturn else (flags & ~ida_funcs.FUNC_NORET)
                if library is not None:
                    flags = (flags | ida_funcs.FUNC_LIB) if library else (flags & ~ida_funcs.FUNC_LIB)
                if thunk is not None:
                    flags = (flags | ida_funcs.FUNC_THUNK) if thunk else (flags & ~ida_funcs.FUNC_THUNK)
                info.set_flags(flags)
                if color is not None:
                    info.set_color(_rgb_to_bgr(color))
                try:
                    updated = bool(ida_funcs.set_func_entry_info(info))
                except Exception:
                    updated = False
        if not updated:
            with warnings.catch_warnings():
                warnings.simplefilter("ignore")
                raw_f = ida_funcs.get_func(cur_ea)
            if raw_f is None:
                raise LookupError(f"function disappeared at 0x{cur_ea:x}")
            flags = int(raw_f.flags)
            if noreturn is not None:
                flags = (flags | ida_funcs.FUNC_NORET) if noreturn else (flags & ~ida_funcs.FUNC_NORET)
            if library is not None:
                flags = (flags | ida_funcs.FUNC_LIB) if library else (flags & ~ida_funcs.FUNC_LIB)
            if thunk is not None:
                flags = (flags | ida_funcs.FUNC_THUNK) if thunk else (flags & ~ida_funcs.FUNC_THUNK)
            raw_f.flags = flags
            if color is not None:
                raw_f.color = _rgb_to_bgr(color)
            if not ida_funcs.update_func(raw_f):
                raise ValueError(f"update_func failed at 0x{cur_ea:x}")

    _invalidate_linear_cache()
    _mark_cfunc_dirty_if_needed(cur_ea)
    _mark_dirty()
    return {
        "ea": cur_ea,
        "summary": f"Updated function at 0x{cur_ea:x}",
        "invalidated": ["disasm", "cfg", "functions", "pseudo", "nav_band"],
    }


# ---------------------------------------------------------------------------
# Stack Frame & Register Variables (ida_frame)
# ---------------------------------------------------------------------------


def _get_frame_tinfo(func_ea):
    """Fetch function frame tinfo_t on IDA 9.x (returns None if unavailable)."""
    if ida_frame is None:
        return None
    tif = ida_typeinf.tinfo_t()
    if hasattr(ida_frame, "get_func_frame_ea"):
        if ida_frame.get_func_frame_ea(tif, func_ea):
            return tif
        return None
    if hasattr(ida_frame, "get_func_frame"):
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            raw_f = ida_funcs.get_func(func_ea)
        if raw_f is not None and ida_frame.get_func_frame(tif, raw_f):
            return tif
    return None


def _frame_offsets(func_ea, f):
    """Return (frame_size, lvars_size, saved_regs_size, args_size, off_lvars, off_savregs, off_args)."""
    bad = ida_idaapi.BADADDR
    if ida_frame is not None and hasattr(ida_frame, "get_frame_size_ea"):
        frame_size = int(ida_frame.get_frame_size_ea(func_ea) or 0)
        off_lvars = int(ida_frame.frame_off_lvars_ea(func_ea))
        off_savregs = int(ida_frame.frame_off_savregs_ea(func_ea))
        off_args = int(ida_frame.frame_off_args_ea(func_ea))
    elif ida_frame is not None:
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            raw_f = ida_funcs.get_func(func_ea)
        if raw_f is not None:
            frame_size = int(ida_frame.get_frame_size(raw_f) or 0)
            off_lvars = int(ida_frame.frame_off_lvars(raw_f))
            off_savregs = int(ida_frame.frame_off_savregs(raw_f))
            off_args = int(ida_frame.frame_off_args(raw_f))
        else:
            frame_size, off_lvars, off_savregs, off_args = 0, bad, bad, bad
    else:
        frame_size, off_lvars, off_savregs, off_args = 0, bad, bad, bad

    def _fattr(fn_name, attr_name):
        fn = getattr(f, fn_name, None)
        if callable(fn):
            try:
                return int(fn())
            except Exception:
                pass
        return int(getattr(f, attr_name, 0) or 0)

    lvars_size = max(0, _fattr("get_frsize", "frsize"))
    saved_regs_size = max(0, _fattr("get_frregs", "frregs"))
    args_size = max(0, _fattr("get_argsize", "argsize"))
    if args_size == 0 and off_args != bad and frame_size > off_args:
        args_size = frame_size - off_args
    return frame_size, lvars_size, saved_regs_size, args_size, off_lvars, off_savregs, off_args


def _frame_soff_to_signed(func_ea, raw_off, off_savregs):
    if ida_frame is not None and hasattr(ida_frame, "soff_to_fpoff_ea"):
        try:
            return int(ida_frame.soff_to_fpoff_ea(func_ea, raw_off))
        except Exception:
            pass
    if off_savregs != ida_idaapi.BADADDR:
        return int(raw_off) - int(off_savregs)
    return int(raw_off)


def _rpc_get_stack_frame(params):
    _db()
    if ida_frame is None:
        raise RuntimeError("ida_frame module is not available")
    ea = _parse_ea(params["func_ea"])
    f = _get_func(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    func_ea = int(f.start_ea)
    func_name = ida_funcs.get_func_name(func_ea) or f"sub_{func_ea:x}"

    frame_size, lvars_size, saved_regs_size, args_size, _off_lvars, off_savregs, off_args = _frame_offsets(func_ea, f)
    vars_list = []

    frame_tif = _get_frame_tinfo(func_ea)
    if frame_tif is not None:
        udt = ida_typeinf.udt_type_data_t()
        if frame_tif.get_udt_details(udt):
            for idx, udm in enumerate(udt):
                raw_off = int(udm.offset) // 8
                signed_off = _frame_soff_to_signed(func_ea, raw_off, off_savregs)
                sz = max(0, int(udm.size) // 8)
                mname = udm.name or ""
                mty = str(udm.type)
                tid = ida_idaapi.BADADDR
                if hasattr(frame_tif, "get_udm_tid"):
                    try:
                        tid = frame_tif.get_udm_tid(idx)
                    except Exception:
                        tid = ida_idaapi.BADADDR
                is_special = mname in ("__saved_registers", "__return_address", " s", " r")
                if not is_special and tid != ida_idaapi.BADADDR and hasattr(ida_frame, "is_special_frame_member"):
                    try:
                        is_special = bool(ida_frame.is_special_frame_member(tid))
                    except Exception:
                        pass
                if hasattr(ida_frame, "is_funcarg_off_ea"):
                    try:
                        is_arg = bool(ida_frame.is_funcarg_off_ea(func_ea, raw_off))
                    except Exception:
                        is_arg = off_args != ida_idaapi.BADADDR and raw_off >= off_args
                else:
                    is_arg = off_args != ida_idaapi.BADADDR and raw_off >= off_args
                cmt = (getattr(udm, "cmt", None) or "").strip() or None
                vars_list.append(
                    {
                        "offset": signed_off,
                        "size": sz,
                        "name": mname,
                        "ty": mty,
                        "is_arg": is_arg,
                        "is_special": is_special,
                        "comment": cmt,
                    }
                )

    return {
        "func_ea": func_ea,
        "func_name": func_name,
        "frame_size": max(0, frame_size),
        "lvars_size": max(0, lvars_size),
        "saved_regs_size": max(0, saved_regs_size),
        "args_size": max(0, args_size),
        "vars": vars_list,
    }


def _find_frame_udm(func_ea, frame_tif, target_offset, off_savregs):
    """Find (udm_idx, raw_off) in frame_tif matching signed fp offset or raw frame offset."""
    if frame_tif is None:
        return None, None
    udt = ida_typeinf.udt_type_data_t()
    if not frame_tif.get_udt_details(udt):
        return None, None
    for idx, udm in enumerate(udt):
        raw_off = int(udm.offset) // 8
        signed_off = _frame_soff_to_signed(func_ea, raw_off, off_savregs)
        if signed_off == target_offset:
            return idx, raw_off
    for idx, udm in enumerate(udt):
        raw_off = int(udm.offset) // 8
        if raw_off == target_offset:
            return idx, raw_off
    return None, None


def _rpc_rename_stack_var(params):
    _db()
    if ida_frame is None:
        raise RuntimeError("ida_frame module is not available")
    ea = _parse_ea(params["func_ea"])
    offset = int(params["offset"])
    name = (params.get("name") or "").strip()
    if not name:
        raise ValueError("rename_stack_var requires a non-empty name")
    f = _get_func(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    func_ea = int(f.start_ea)
    _, _, _, _, _, off_savregs, _ = _frame_offsets(func_ea, f)

    ok = False
    frame_tif = _get_frame_tinfo(func_ea)
    idx, _raw_off = _find_frame_udm(func_ea, frame_tif, offset, off_savregs)
    if frame_tif is not None and idx is not None and hasattr(frame_tif, "rename_udm"):
        res = frame_tif.rename_udm(idx, name)
        # rename_udm returns TERR_OK (0) on success in IDA 9.x
        ok = (res == 0) or (res is True)
    if not ok and hasattr(ida_frame, "define_stkvar_ea"):
        tif = ida_typeinf.tinfo_t()
        ptr_sz = int(_db().bitness or 64) // 8
        bt = ida_typeinf.BTF_UINT64 if ptr_sz == 8 else ida_typeinf.BTF_UINT32
        tif.create_simple_type(bt)
        ok = bool(ida_frame.define_stkvar_ea(func_ea, name, offset, tif, None))
    if not ok:
        raise ValueError(f"failed to rename stack variable at offset {offset} in 0x{func_ea:x}")

    _invalidate_linear_cache()
    _mark_cfunc_dirty_if_needed(func_ea)
    _mark_dirty()
    return {
        "ea": func_ea,
        "summary": f"Renamed stack variable at {offset:+#x} to {name}",
        "invalidated": ["disasm", "cfg", "pseudo"],
    }


def _rpc_set_stack_var_type(params):
    _db()
    if ida_frame is None:
        raise RuntimeError("ida_frame module is not available")
    ea = _parse_ea(params["func_ea"])
    offset = int(params["offset"])
    decl = params.get("decl") or ""
    f = _get_func(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    func_ea = int(f.start_ea)
    tif = _parse_type_decl(decl)
    _, _, _, _, _, off_savregs, _ = _frame_offsets(func_ea, f)

    ok = False
    frame_tif = _get_frame_tinfo(func_ea)
    idx, raw_off = _find_frame_udm(func_ea, frame_tif, offset, off_savregs)
    if raw_off is not None and hasattr(ida_frame, "set_frame_member_type_ea"):
        ok = bool(ida_frame.set_frame_member_type_ea(func_ea, raw_off, tif, None))
    if not ok and frame_tif is not None and idx is not None and hasattr(frame_tif, "set_udm_type"):
        res = frame_tif.set_udm_type(idx, tif)
        ok = (res == 0) or (res is True)
    if not ok and hasattr(ida_frame, "define_stkvar_ea"):
        ok = bool(ida_frame.define_stkvar_ea(func_ea, None, offset, tif, None))
    if not ok:
        raise ValueError(f"failed to set stack variable type at offset {offset} in 0x{func_ea:x}")

    _invalidate_linear_cache()
    _mark_cfunc_dirty_if_needed(func_ea)
    _mark_dirty()
    return {
        "ea": func_ea,
        "summary": f"Set stack variable type at {offset:+#x} to {tif}",
        "invalidated": ["disasm", "cfg", "pseudo"],
    }


def _rpc_set_sp_delta(params):
    _db()
    if ida_frame is None:
        raise RuntimeError("ida_frame module is not available")
    func_ea = _parse_ea(params["func_ea"])
    ea = _parse_ea(params["ea"])
    delta = int(params["delta"])
    if not ida_frame.add_user_stkpnt(ea, delta):
        raise ValueError(f"failed to set SP delta {delta} at 0x{ea:x}")
    if hasattr(ida_frame, "recalc_spd"):
        try:
            ida_frame.recalc_spd(ea)
        except Exception:
            pass
    _invalidate_linear_cache()
    _mark_cfunc_dirty_if_needed(func_ea)
    _mark_dirty()
    return {
        "ea": int(ea),
        "summary": f"Set SP delta to {delta:+#x} at 0x{ea:x}",
        "invalidated": ["disasm", "cfg", "pseudo"],
    }


def _rpc_rename_register(params):
    _db()
    if ida_frame is None:
        raise RuntimeError("ida_frame module is not available")
    ea = _parse_ea(params["func_ea"])
    reg = (params.get("reg") or "").strip()
    name = (params.get("name") or "").strip()
    cmt = params.get("comment") or ""
    if not reg or not name:
        raise ValueError("rename_register requires both reg and name")
    f = _get_func(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    func_ea = int(f.start_ea)
    end_ea = int(f.end_ea)
    ok_code = getattr(ida_frame, "REGVAR_ERROR_OK", 0)
    if hasattr(ida_frame, "add_func_regvar"):
        res = ida_frame.add_func_regvar(func_ea, func_ea, end_ea, reg, name, cmt)
    else:
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            raw_f = ida_funcs.get_func(func_ea)
        if raw_f is None:
            raise LookupError(f"no function at 0x{func_ea:x}")
        res = ida_frame.add_regvar(raw_f, func_ea, end_ea, reg, name, cmt)
    if res != ok_code:
        raise ValueError(f"rename_register failed (code {res}) for {reg} -> {name}")
    _invalidate_linear_cache()
    _mark_dirty()
    return {
        "ea": func_ea,
        "summary": f"Renamed register {reg} to {name} in 0x{func_ea:x}",
        "invalidated": ["disasm", "cfg"],
    }


# ---------------------------------------------------------------------------
# Hex-Rays Local Variable / Call Type / Reset / Comment Copy RPCs
# ---------------------------------------------------------------------------


def _require_cfunc(ea):
    if not _HAS_HEXRAYS:
        raise RuntimeError("Hex-Rays decompiler is not available")
    f = _get_func(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    func_ea = int(f.start_ea)
    cfunc = ida_hexrays.decompile(func_ea)
    _arm_sigint()
    if cfunc is None:
        raise RuntimeError(f"decompile failed at 0x{func_ea:x}")
    return func_ea, cfunc


def _find_lvar_by_name(cfunc, name):
    for lv in cfunc.get_lvars():
        if lv.name == name:
            return lv
    raise LookupError(f"local variable not found: {name}")


def _rpc_set_lvar_type(params):
    _db()
    ea = _parse_ea(params["func_ea"])
    name = (params.get("name") or "").strip()
    decl = params.get("decl") or ""
    if not name:
        raise ValueError("set_lvar_type requires a variable name")
    tif = _parse_type_decl(decl)
    func_ea, cfunc = _require_cfunc(ea)
    lv = _find_lvar_by_name(cfunc, name)

    lsi = ida_hexrays.lvar_saved_info_t()
    lsi.ll = lv
    lsi.type = tif
    if not ida_hexrays.modify_user_lvar_info(func_ea, ida_hexrays.MLI_TYPE, lsi):
        raise ValueError(f"failed to set type of {name} to {tif} at 0x{func_ea:x}")
    ida_hexrays.mark_cfunc_dirty(func_ea)
    _mark_dirty()
    return {
        "ea": func_ea,
        "summary": f"Set type of {name} to {tif}",
        "invalidated": ["pseudo"],
    }


def _rpc_set_lvar_comment(params):
    _db()
    ea = _parse_ea(params["func_ea"])
    name = (params.get("name") or "").strip()
    text = params.get("text") or ""
    if not name:
        raise ValueError("set_lvar_comment requires a variable name")
    func_ea, cfunc = _require_cfunc(ea)
    lv = _find_lvar_by_name(cfunc, name)

    lsi = ida_hexrays.lvar_saved_info_t()
    lsi.ll = lv
    lsi.cmt = text
    if not ida_hexrays.modify_user_lvar_info(func_ea, ida_hexrays.MLI_CMT, lsi):
        raise ValueError(f"failed to set comment on {name} at 0x{func_ea:x}")
    ida_hexrays.mark_cfunc_dirty(func_ea)
    _mark_dirty()
    return {
        "ea": func_ea,
        "summary": f"Updated comment on {name}",
        "invalidated": ["pseudo"],
    }


def _rpc_map_lvar(params):
    _db()
    ea = _parse_ea(params["func_ea"])
    src_name = (params.get("src_name") or "").strip()
    dst_name = (params.get("dst_name") or "").strip()
    if not src_name or not dst_name:
        raise ValueError("map_lvar requires src_name and dst_name")
    if src_name == dst_name:
        raise ValueError("cannot map a variable to itself")
    func_ea, cfunc = _require_cfunc(ea)
    src_lv = _find_lvar_by_name(cfunc, src_name)
    dst_lv = _find_lvar_by_name(cfunc, dst_name)

    lvinf = ida_hexrays.lvar_uservec_t()
    ida_hexrays.restore_user_lvar_settings(lvinf, func_ea)
    try:
        lvinf.stkoff_delta = cfunc.get_stkoff_delta()
    except Exception:
        pass
    src_ll = ida_hexrays.lvar_locator_t(src_lv.location, src_lv.defea)
    dst_ll = ida_hexrays.lvar_locator_t(dst_lv.location, dst_lv.defea)
    if hasattr(lvinf.lmaps, "insert"):
        try:
            lvinf.lmaps[src_ll] = dst_ll
        except Exception:
            ida_hexrays.lvar_mapping_insert(lvinf.lmaps, src_ll, dst_ll)
    else:
        ida_hexrays.lvar_mapping_insert(lvinf.lmaps, src_ll, dst_ll)
    ida_hexrays.save_user_lvar_settings(func_ea, lvinf)
    ida_hexrays.mark_cfunc_dirty(func_ea)
    _mark_dirty()
    return {
        "ea": func_ea,
        "summary": f"Mapped {src_name} to {dst_name}",
        "invalidated": ["pseudo"],
    }


def _rpc_unmap_lvar(params):
    _db()
    ea = _parse_ea(params["func_ea"])
    name = (params.get("name") or "").strip()
    if not name:
        raise ValueError("unmap_lvar requires a variable name")
    func_ea, cfunc = _require_cfunc(ea)
    lvinf = ida_hexrays.lvar_uservec_t()
    if not ida_hexrays.restore_user_lvar_settings(lvinf, func_ea):
        return {
            "ea": func_ea,
            "summary": f"No variable mappings to clear for {name}",
            "invalidated": ["pseudo"],
        }

    # Build locator keys matching `name` from both current lvars and saved lvar info.
    match_keys = set()
    for lv in cfunc.get_lvars():
        if lv.name == name:
            match_keys.add(_lvar_loc_key(lv))
    for sv in getattr(lvinf, "lvvec", ()):
        if getattr(sv, "name", "") == name:
            match_keys.add(_lvar_loc_key(sv.ll))

    to_erase = []
    for src_ll, dst_ll in list(lvinf.lmaps.items()):
        if _lvar_loc_key(src_ll) in match_keys or _lvar_loc_key(dst_ll) in match_keys:
            to_erase.append(src_ll)
    for k in to_erase:
        try:
            lvinf.lmaps.erase(k)
        except Exception:
            try:
                del lvinf.lmaps[k]
            except Exception:
                pass

    ida_hexrays.save_user_lvar_settings(func_ea, lvinf)
    ida_hexrays.mark_cfunc_dirty(func_ea)
    _mark_dirty()
    return {
        "ea": func_ea,
        "summary": f"Unmapped {len(to_erase)} mapping(s) for {name}",
        "invalidated": ["pseudo"],
    }


def _rpc_force_call_type(params):
    _db()
    func_ea_raw = _parse_ea(params["func_ea"])
    call_ea = _parse_ea(params["call_ea"])
    decl = (params.get("decl") or "").strip() or None
    f = _get_func(func_ea_raw)
    func_ea = int(f.start_ea) if f is not None else int(func_ea_raw)

    if decl is None:
        # Clear user-defined call type at call_ea
        if _HAS_HEXRAYS and hasattr(ida_hexrays, "udcall_map_t"):
            try:
                udcalls = ida_hexrays.udcall_map_t()
                if ida_hexrays.restore_user_defined_calls(udcalls, func_ea):
                    if udcalls.has_key(call_ea):
                        udcalls.erase(call_ea)
                        ida_hexrays.save_user_defined_calls(func_ea, udcalls)
            except Exception:
                pass
        if hasattr(ida_nalt, "del_tinfo"):
            try:
                ida_nalt.del_tinfo(call_ea)
            except Exception:
                pass
        _mark_cfunc_dirty_if_needed(func_ea)
        _mark_dirty()
        return {
            "ea": int(call_ea),
            "summary": f"Cleared forced call type at 0x{call_ea:x}",
            "invalidated": ["pseudo", "disasm"],
        }

    tif = _parse_type_decl(decl)
    applied = False
    if _HAS_HEXRAYS and hasattr(ida_hexrays, "udcall_map_t") and hasattr(ida_hexrays, "udcall_t"):
        try:
            udcalls = ida_hexrays.udcall_map_t()
            ida_hexrays.restore_user_defined_calls(udcalls, func_ea)
            udc = ida_hexrays.udcall_t()
            udc.tif = tif
            udcalls[call_ea] = udc
            ida_hexrays.save_user_defined_calls(func_ea, udcalls)
            applied = True
        except Exception:
            pass
    try:
        if ida_typeinf.apply_tinfo(call_ea, tif, ida_typeinf.TINFO_DEFINITE):
            applied = True
    except Exception:
        pass
    if not applied:
        raise ValueError(f"failed to force call type at 0x{call_ea:x}")
    _mark_cfunc_dirty_if_needed(func_ea)
    _mark_dirty()
    return {
        "ea": int(call_ea),
        "summary": f"Forced call type {tif} at 0x{call_ea:x}",
        "invalidated": ["pseudo", "disasm"],
    }


def _rpc_reset_decompiler(params):
    _db()
    ea = _parse_ea(params["func_ea"])
    f = _get_func(ea)
    if f is None:
        raise LookupError(f"no function at 0x{ea:x}")
    func_ea = int(f.start_ea)
    if not _HAS_HEXRAYS:
        raise RuntimeError("Hex-Rays decompiler is not available")

    for save_name, empty_cls_name in (
        ("save_user_lvar_settings", "lvar_uservec_t"),
        ("save_user_cmts", "user_cmts_t"),
        ("save_user_numforms", "user_numforms_t"),
        ("save_user_iflags", "user_iflags_t"),
        ("save_user_defined_calls", "udcall_map_t"),
        ("save_user_labels", "user_labels_t"),
        ("save_user_unions", "user_unions_t"),
    ):
        save_fn = getattr(ida_hexrays, save_name, None)
        empty_cls = getattr(ida_hexrays, empty_cls_name, None)
        if save_fn is not None and empty_cls is not None:
            try:
                save_fn(func_ea, empty_cls())
            except Exception:
                pass

    ida_hexrays.mark_cfunc_dirty(func_ea)
    _mark_dirty()
    return {
        "ea": func_ea,
        "summary": f"Reset decompiler state for 0x{func_ea:x}",
        "invalidated": ["pseudo"],
    }


def _rpc_copy_pseudo_comments(params):
    _db()
    ea = _parse_ea(params["func_ea"])
    func_ea, cfunc = _require_cfunc(ea)
    copied = 0
    cmts = getattr(cfunc, "user_cmts", None)
    if cmts is not None:
        try:
            items = list(cmts.items())
        except Exception:
            items = []
        for tl, cmt in items:
            cea = getattr(tl, "ea", ida_idaapi.BADADDR)
            text = str(cmt).strip() if cmt is not None else ""
            if cea != ida_idaapi.BADADDR and text:
                if ida_bytes.set_cmt(int(cea), text, False):
                    copied += 1
    _invalidate_linear_cache()
    _mark_dirty()
    return {
        "ea": func_ea,
        "summary": f"Copied {copied} pseudocode comment(s) to disassembly",
        "invalidated": ["disasm", "cfg"],
    }


# ---------------------------------------------------------------------------
# Names, Problems, Type Libraries, FLIRT Signatures
# ---------------------------------------------------------------------------


def _classify_name_kind(ea, import_eas, export_eas):
    if ea in import_eas:
        return "import"
    if ea in export_eas:
        return "export"
    f = _get_func(ea)
    if f is not None and int(f.start_ea) == ea:
        if _func_flags(f) & ida_funcs.FUNC_THUNK:
            return "import"
        return "func"
    flags = ida_bytes.get_flags(ea)
    if ida_bytes.is_code(flags):
        return "label"
    if ida_bytes.is_data(flags) or ida_bytes.is_strlit(flags):
        return "data"
    return "label"


def _rpc_list_names(params):
    db = _db()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    rx = _regex(params.get("filter"))
    sort = (params.get("sort") or "address").lower()
    need_xrefs_all = sort == "xrefs_desc"

    try:
        import_eas = {int(imp.address) for imp in db.imports.get_all_imports()}
    except Exception:
        import_eas = set()
    try:
        export_eas = {int(e.address) for e in db.entries.get_all()}
    except Exception:
        export_eas = set()

    entries = []
    for raw_ea, name in idautils.Names():
        ea = int(raw_ea)
        if not name:
            continue
        dem = _demangle(name)
        if rx is not None and not (rx.search(name) or (dem and rx.search(dem)) or rx.search(f"0x{ea:x}")):
            continue
        xrefs = _count_xrefs_to(ea) if need_xrefs_all else 0
        size = int(ida_bytes.get_item_size(ea)) if sort == "size_desc" else 0
        entries.append((ea, name, dem, size, xrefs))

    if sort == "name":
        entries.sort(key=lambda e: (e[2] or e[1]).lower())
    elif sort == "size_desc":
        entries.sort(key=lambda e: (-e[3], e[0]))
    elif sort == "xrefs_desc":
        entries.sort(key=lambda e: (-e[4], e[0]))
    else:
        entries.sort(key=lambda e: e[0])

    total = len(entries)
    page = entries[offset : offset + limit]
    items = []
    for ea, name, dem, _size, _xrefs in page:
        flags = ida_bytes.get_flags(ea)
        is_user = bool(ida_bytes.has_user_name(flags))
        is_public = bool(ida_name.is_public_name(ea)) if hasattr(ida_name, "is_public_name") else (ea in export_eas)
        items.append(
            {
                "ea": ea,
                "name": name,
                "demangled": dem,
                "seg": _seg_name_at(ea),
                "kind": _classify_name_kind(ea, import_eas, export_eas),
                "is_user": is_user,
                "is_public": is_public,
            }
        )
    return {"total": total, "offset": offset, "items": items}


def _rpc_list_problems(params):
    _db()
    offset = max(0, int(params.get("offset") or 0))
    limit = max(1, min(_MAX_PAGE, int(params.get("limit") or 200)))
    entries = list(_iter_problems())
    entries.sort(key=lambda e: (e[0], e[1]))
    total = len(entries)
    page = entries[offset : offset + limit]
    items = [
        {
            "ea": ea,
            "kind": kind,
            "description": desc,
            "seg": _seg_name_at(ea),
        }
        for ea, kind, desc in page
    ]
    return {"total": total, "offset": offset, "items": items}


def _til_types_count(til):
    cnt = _ordinal_limit(til)
    if 0 < cnt < 0xFFFFFF00:
        return max(0, cnt - 1)
    try:
        nt = getattr(til, "named_types", None)
        if callable(nt):
            return sum(1 for _ in nt())
    except Exception:
        pass
    return 0


def _rpc_list_type_libs(params):
    _db()
    items = []
    loaded_names = set()
    idati = ida_typeinf.get_idati()
    if idati is not None:
        nbases = int(getattr(idati, "nbases", 0) or 0)
        for i in range(nbases):
            try:
                btil = idati.base(i) if callable(idati.base) else idati.base[i]
            except Exception:
                continue
            if btil is None:
                continue
            name = (getattr(btil, "name", "") or "").strip()
            desc = (getattr(btil, "desc", "") or "").strip()
            if not name:
                continue
            loaded_names.add(name.lower())
            items.append(
                {
                    "name": name,
                    "description": desc,
                    "loaded": True,
                    "types_count": _til_types_count(btil),
                }
            )

    # Also list available .til files shipped in $IDADIR/til (unloaded)
    idadir = os.environ.get("IDADIR") or ""
    if idadir:
        til_root = os.path.join(idadir, "til")
        if os.path.isdir(til_root):
            avail = []
            for root, _dirs, files in os.walk(til_root):
                for fn in files:
                    if not fn.lower().endswith(".til"):
                        continue
                    stem = fn[:-4]
                    if stem.lower() in loaded_names:
                        continue
                    loaded_names.add(stem.lower())
                    rel_dir = os.path.relpath(root, til_root)
                    desc = f"{rel_dir}/{fn}" if rel_dir != "." else fn
                    avail.append(
                        {
                            "name": stem,
                            "description": desc,
                            "loaded": False,
                            "types_count": 0,
                        }
                    )
                    if len(avail) >= 400:
                        break
                if len(avail) >= 400:
                    break
            avail.sort(key=lambda x: x["name"].lower())
            items.extend(avail)
    return items


def _rpc_load_type_lib(params):
    _db()
    name = (params.get("name") or "").strip()
    if not name:
        raise ValueError("load_type_lib requires a type library name")
    flags = getattr(ida_typeinf, "ADDTIL_DEFAULT", 0)
    res = ida_typeinf.add_til(name, flags)
    failed = getattr(ida_typeinf, "ADDTIL_FAILED", 0)
    aborted = getattr(ida_typeinf, "ADDTIL_ABORTED", -1)
    if res == failed or res == aborted:
        raise ValueError(f"failed to load type library: {name}")
    _mark_dirty()
    return {
        "ea": None,
        "summary": f"Loaded type library {name}",
        "invalidated": ["types", "disasm", "pseudo"],
    }


def _rpc_list_signatures(params):
    _db()
    items = []
    seen = set()
    qty = int(ida_funcs.get_idasgn_qty()) if hasattr(ida_funcs, "get_idasgn_qty") else 0
    state_applied = getattr(ida_funcs, "IDASGN_APPLIED", 2)
    state_planned = getattr(ida_funcs, "IDASGN_PLANNED", 1)
    state_current = getattr(ida_funcs, "IDASGN_CURRENT", 3)

    for i in range(qty):
        signame = ""
        optlibs = ""
        matches = 0
        if hasattr(ida_funcs, "get_idasgn_desc_with_matches"):
            try:
                res = ida_funcs.get_idasgn_desc_with_matches(i)
                if res is not None:
                    signame = res[0] or ""
                    optlibs = res[1] or ""
                    matches = max(0, int(res[2] or 0))
            except Exception:
                res = None
        if not signame and hasattr(ida_funcs, "get_idasgn_desc"):
            try:
                res = ida_funcs.get_idasgn_desc(i)
                if res is not None:
                    signame = res[0] or ""
                    optlibs = res[1] or ""
            except Exception:
                pass
        if not signame:
            continue
        st_code = ida_funcs.calc_idasgn_state(i) if hasattr(ida_funcs, "calc_idasgn_state") else state_applied
        if st_code == state_applied:
            state = "applied"
        elif st_code == state_planned:
            state = "planned"
        elif st_code == state_current:
            state = "current"
        else:
            state = "applied"
        seen.add(signame.lower())
        items.append(
            {
                "name": signame,
                "library": optlibs or signame,
                "matches": matches,
                "state": state,
            }
        )

    idadir = os.environ.get("IDADIR") or ""
    if idadir:
        sig_root = os.path.join(idadir, "sig")
        if os.path.isdir(sig_root):
            avail = []
            for root, _dirs, files in os.walk(sig_root):
                for fn in files:
                    if not fn.lower().endswith(".sig"):
                        continue
                    stem = fn[:-4]
                    if stem.lower() in seen:
                        continue
                    seen.add(stem.lower())
                    rel = os.path.relpath(root, sig_root)
                    lib = f"{rel}/{stem}" if rel != "." else stem
                    avail.append(
                        {
                            "name": stem,
                            "library": lib,
                            "matches": 0,
                            "state": "available",
                        }
                    )
                    if len(avail) >= 400:
                        break
                if len(avail) >= 400:
                    break
            avail.sort(key=lambda x: x["name"].lower())
            items.extend(avail)
    return items


def _rpc_apply_signature(params):
    _db()
    name = (params.get("name") or "").strip()
    if not name:
        raise ValueError("apply_signature requires a signature name")
    res = ida_funcs.plan_to_apply_idasgn(name)
    if not res:
        raise ValueError(f"failed to apply signature: {name}")
    ida_auto.auto_wait()
    _arm_sigint()
    _invalidate_caches()
    _mark_dirty()
    return {
        "ea": None,
        "summary": f"Applied FLIRT signature {name}",
        "invalidated": ["functions", "disasm", "cfg", "pseudo", "nav_band"],
    }


# ---------------------------------------------------------------------------
# Xref Tree, Navigation Searches, Expression Evaluator, Assembler
# ---------------------------------------------------------------------------


def _rpc_xref_tree(params):
    _db()
    raw_ea = _parse_ea(params["ea"])
    direction = (params.get("dir") or "to").lower()
    if direction not in ("to", "from"):
        direction = "to"
    max_depth = max(1, min(6, int(params.get("depth") or 2)))
    max_children = 40
    max_nodes = 300
    node_count = [0]

    def _build(ea, kind, depth, ancestors):
        node_count[0] += 1
        node = {
            "ea": int(ea),
            "name": name_of(ea),
            "kind": kind,
            "depth": depth,
            "children": [],
            "truncated": False,
        }
        if depth >= max_depth or node_count[0] >= max_nodes:
            return node

        neighbors = []
        seen_edge = set()
        if direction == "to":
            xb = ida_xref.xrefblk_t()
            ok = xb.first_to(ea, ida_xref.XREF_NOFLOW)
            while ok:
                if xb.type != ida_xref.fl_F:
                    src = int(xb.frm)
                    sf = _get_func(src)
                    target_ea = int(sf.start_ea) if sf is not None else src
                    ekind = _xref_kind_label(xb.type, bool(xb.iscode))
                    key = (target_ea, ekind)
                    if target_ea != ea and key not in seen_edge:
                        seen_edge.add(key)
                        neighbors.append((target_ea, ekind))
                        if len(neighbors) > max_children:
                            node["truncated"] = True
                            break
                ok = xb.next_to()
        else:
            f = _get_func(ea)
            sources = list(idautils.FuncItems(f.start_ea)) if f is not None and int(f.start_ea) == ea else [ea]
            for src in sources:
                xb = ida_xref.xrefblk_t()
                ok = xb.first_from(src, ida_xref.XREF_NOFLOW)
                while ok:
                    if xb.type != ida_xref.fl_F and xb.to != ida_idaapi.BADADDR:
                        dst = int(xb.to)
                        ekind = _xref_kind_label(xb.type, bool(xb.iscode))
                        if xb.iscode:
                            tf = _get_func(dst)
                            if tf is not None and int(tf.start_ea) == ea:
                                ok = xb.next_from()
                                continue
                            if tf is not None:
                                dst = int(tf.start_ea)
                        key = (dst, ekind)
                        if dst != ea and key not in seen_edge:
                            seen_edge.add(key)
                            neighbors.append((dst, ekind))
                            if len(neighbors) > max_children:
                                node["truncated"] = True
                                break
                    ok = xb.next_from()
                if len(neighbors) > max_children:
                    break

        for child_ea, ekind in neighbors[:max_children]:
            if node_count[0] >= max_nodes:
                node["truncated"] = True
                break
            if child_ea in ancestors:
                node["children"].append(
                    {
                        "ea": int(child_ea),
                        "name": name_of(child_ea),
                        "kind": ekind,
                        "depth": depth + 1,
                        "children": [],
                        "truncated": True,
                    }
                )
                continue
            node["children"].append(_build(child_ea, ekind, depth + 1, ancestors | {child_ea}))
        return node

    f0 = _get_func(raw_ea)
    root_ea = int(f0.start_ea) if (f0 is not None and direction == "from" and int(f0.start_ea) == raw_ea) else int(raw_ea)
    return _build(root_ea, "root", 0, {root_ea})


def _rpc_find_next(params):
    _db()
    ea = _parse_ea(params["ea"])
    kind = (params.get("kind") or "code").lower()
    backward = bool(params.get("backward", False))
    sflag = (ida_search.SEARCH_UP if backward else ida_search.SEARCH_DOWN) | ida_search.SEARCH_NEXT

    if kind == "code":
        res = ida_search.find_code(ea, sflag)
    elif kind == "data":
        res = ida_search.find_data(ea, sflag)
    elif kind == "explored":
        res = ida_search.find_defined(ea, sflag)
    elif kind == "unexplored":
        res = ida_search.find_unknown(ea, sflag)
    elif kind == "not_function":
        res = ida_search.find_not_func(ea, sflag)
    elif kind == "error":
        res = ida_search.find_error(ea, sflag)
    elif kind == "suspicious":
        res = ida_search.find_suspop(ea, sflag)
    else:
        raise ValueError(f"unknown find_next kind: {kind}")

    found = res[0] if isinstance(res, tuple) else res
    if found is None or found == ida_idaapi.BADADDR:
        return {"ea": None}
    return {"ea": int(found)}


def _rpc_find_reg_access(params):
    db = _db()
    ea = _parse_ea(params["ea"])
    reg = (params.get("reg") or "").strip()
    if not reg:
        raise ValueError("find_reg_access requires a register name")
    find_def = bool(params.get("find_def", False))
    backward = bool(params.get("backward", False))

    f = _get_func(ea)
    range_start = int(f.start_ea) if f is not None else int(db.minimum_ea)
    range_end = int(f.end_ea) if f is not None else int(db.maximum_ea)

    # 1. Native ida_search.find_reg_access if available
    if hasattr(ida_search, "find_reg_access") and hasattr(ida_idp, "reg_access_t"):
        try:
            ra = ida_idp.reg_access_t()
            sflag = ida_search.SEARCH_UP if backward else ida_search.SEARCH_DOWN
            if find_def and hasattr(ida_search, "SEARCH_DEF"):
                sflag |= ida_search.SEARCH_DEF
            elif not find_def and hasattr(ida_search, "SEARCH_USE"):
                sflag |= ida_search.SEARCH_USE
            if backward:
                start_ea = max(range_start, ea - 1)
                end_ea = range_start
            else:
                step = max(1, int(ida_bytes.get_item_size(ea)))
                start_ea = ea + step
                end_ea = range_end
            if (backward and start_ea >= end_ea) or (not backward and start_ea < end_ea):
                found = ida_search.find_reg_access(ra, start_ea, end_ea, reg, sflag)
                if found != ida_idaapi.BADADDR:
                    return {"ea": int(found)}
        except Exception:
            pass

    # 2. Fallback: scan instructions in function/segment matching register operand
    reg_low = reg.lower()
    reg_re = re.compile(rf"\b{re.escape(reg_low)}\b", re.IGNORECASE)
    if f is not None:
        items = list(idautils.FuncItems(f.start_ea))
    else:
        items = []
        cur = range_start
        while cur < range_end and len(items) < 5000:
            if ida_bytes.is_code(ida_bytes.get_flags(cur)):
                items.append(cur)
                cur += max(1, int(ida_bytes.get_item_size(cur)))
            else:
                cur = _next_defined(cur, range_end)

    if backward:
        candidates = [x for x in reversed(items) if x < ea]
    else:
        candidates = [x for x in items if x > ea]

    cf_chg_bits = (
        getattr(ida_idp, "CF_CHG1", 0),
        getattr(ida_idp, "CF_CHG2", 0),
        getattr(ida_idp, "CF_CHG3", 0),
        getattr(ida_idp, "CF_CHG4", 0),
        getattr(ida_idp, "CF_CHG5", 0),
        getattr(ida_idp, "CF_CHG6", 0),
    )
    cf_use_bits = (
        getattr(ida_idp, "CF_USE1", 0),
        getattr(ida_idp, "CF_USE2", 0),
        getattr(ida_idp, "CF_USE3", 0),
        getattr(ida_idp, "CF_USE4", 0),
        getattr(ida_idp, "CF_USE5", 0),
        getattr(ida_idp, "CF_USE6", 0),
    )

    for item_ea in candidates:
        tagged = ida_lines.generate_disasm_line(item_ea, 0) or ""
        plain = ida_lines.tag_remove(tagged)
        if not reg_re.search(plain):
            continue
        insn = ida_ua.insn_t()
        if ida_ua.decode_insn(insn, item_ea):
            feat = insn.get_canon_feature()
            tokens, _ = _tokenize_disasm_tagged(tagged)
            matched_ops = {t["op_index"] for t in tokens if t.get("kind") == "register" and t["text"].strip().lower() == reg_low and "op_index" in t}
            if matched_ops:
                bits = cf_chg_bits if find_def else cf_use_bits
                if any(op < len(bits) and (feat & bits[op]) for op in matched_ops):
                    return {"ea": int(item_ea)}
                continue
        return {"ea": int(item_ea)}

    return {"ea": None}


def _safe_eval_ast(node, here_ea):
    """Safe arithmetic AST evaluator resolving IDA symbols and `here`/`ea`."""
    if isinstance(node, ast.Expression):
        return _safe_eval_ast(node.body, here_ea)
    if isinstance(node, ast.Constant):
        if isinstance(node.value, bool):
            return int(node.value)
        if isinstance(node.value, (int, float)):
            return int(node.value)
        if isinstance(node.value, str) and len(node.value) == 1:
            return ord(node.value)
        raise ValueError(f"unsupported literal: {node.value!r}")
    if isinstance(node, ast.Name):
        ident = node.id
        if ident in ("here", "ea", "EA", "HERE"):
            return int(here_ea)
        sym_ea = ida_name.get_name_ea(ida_idaapi.BADADDR, ident)
        if sym_ea == ida_idaapi.BADADDR:
            sym_ea = ida_name.get_name_ea(ida_idaapi.BADADDR, "_" + ident)
        if sym_ea == ida_idaapi.BADADDR:
            raise LookupError(f"unknown symbol: {ident}")
        return int(sym_ea)
    if isinstance(node, ast.UnaryOp):
        v = _safe_eval_ast(node.operand, here_ea)
        if isinstance(node.op, ast.UAdd):
            return +v
        if isinstance(node.op, ast.USub):
            return -v
        if isinstance(node.op, ast.Invert):
            return ~v
        raise ValueError(f"unsupported unary op: {type(node.op).__name__}")
    if isinstance(node, ast.BinOp):
        a = _safe_eval_ast(node.left, here_ea)
        b = _safe_eval_ast(node.right, here_ea)
        if isinstance(node.op, ast.Add):
            return a + b
        if isinstance(node.op, ast.Sub):
            return a - b
        if isinstance(node.op, ast.Mult):
            return a * b
        if isinstance(node.op, (ast.Div, ast.FloorDiv)):
            if b == 0:
                raise ZeroDivisionError("division by zero")
            return a // b
        if isinstance(node.op, ast.Mod):
            if b == 0:
                raise ZeroDivisionError("modulo by zero")
            return a % b
        if isinstance(node.op, ast.LShift):
            return a << min(b, 64)
        if isinstance(node.op, ast.RShift):
            return a >> min(b, 64)
        if isinstance(node.op, ast.BitAnd):
            return a & b
        if isinstance(node.op, ast.BitOr):
            return a | b
        if isinstance(node.op, ast.BitXor):
            return a ^ b
        if isinstance(node.op, ast.Pow):
            if b < 0 or b > 64:
                raise ValueError("exponent out of range")
            return a ** b
        raise ValueError(f"unsupported operator: {type(node.op).__name__}")
    raise ValueError(f"unsupported expression syntax: {type(node).__name__}")


def _format_eval_ascii(uval):
    raw = int(uval).to_bytes(8, "little", signed=False)
    # Trim trailing zero bytes (keep at least 1 byte)
    end = 8
    while end > 1 and raw[end - 1] == 0:
        end -= 1
    return "".join(chr(b) if 32 <= b < 127 else "." for b in raw[:end])


def _resolve_ea_symbol_str(uval):
    if not _in_range(uval):
        return None
    exact = ida_name.get_name(uval)
    if exact:
        return exact
    f = _get_func(uval)
    if f is not None:
        fname = ida_funcs.get_func_name(int(f.start_ea)) or f"sub_{int(f.start_ea):x}"
        off = uval - int(f.start_ea)
        return fname if off == 0 else f"{fname}+0x{off:x}"
    return None


def _rpc_eval_expr(params):
    db = _db()
    expr = (params.get("expr") or "").strip()
    ea_param = params.get("ea")
    where = _parse_ea(ea_param) if ea_param is not None else int(db.minimum_ea)

    if not expr:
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
            "error": "empty expression",
        }

    val = None
    idc_err = None
    # In headless idalib, IDC's built-in `here` evaluates to BADADDR (-1); substitute caller's EA.
    idc_expr = re.sub(r"\b(?:here|HERE|ea|EA)\b", f"0x{where:x}", expr)

    if ida_expr is not None and hasattr(ida_expr, "eval_idc_expr"):
        try:
            rv = ida_expr.idc_value_t()
            err = ida_expr.eval_idc_expr(rv, where, idc_expr)
            if not err:
                vt_long = getattr(ida_expr, "VT_LONG", 2)
                vt_int64 = getattr(ida_expr, "VT_INT64", 11)
                if rv.vtype == vt_int64:
                    val = int(rv.i64)
                elif rv.vtype == vt_long:
                    val = int(rv.num)
                elif hasattr(rv, "is_integral") and rv.is_integral():
                    val = int(rv.i64)
            else:
                idc_err = str(err)
        except Exception as e:
            idc_err = str(e)

    if val is None:
        try:
            # Support IDA suffix hex like 10h inside fallback AST evaluator
            py_expr = re.sub(r"\b([0-9][0-9a-fA-F]*)[hH]\b", r"0x\1", expr)
            tree = ast.parse(py_expr, mode="eval")
            val = int(_safe_eval_ast(tree, where))
        except Exception as e:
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
                "error": str(e) if not idc_err else f"{idc_err} / {e}",
            }

    uval = val & 0xFFFFFFFFFFFFFFFF
    sval = uval - (1 << 64) if uval >= (1 << 63) else uval
    return {
        "expr": expr,
        "ok": True,
        "value": uval,
        "signed": sval,
        "hex": f"0x{uval:x}",
        "dec": str(uval),
        "bin": bin(uval),
        "oct": oct(uval),
        "ascii": _format_eval_ascii(uval),
        "symbol": _resolve_ea_symbol_str(uval),
        "error": None,
    }


def _seg_asm_context(ea):
    """Return (cs, ip, use32) for ida_idp.AssembleLine / assemble at `ea`."""
    cs = 0
    base = 0
    bitness = int(_db().bitness or 64)
    if ida_pro.IDA_SDK_VERSION >= 950 and hasattr(ida_segment, "get_segment_info"):
        si = ida_segment.segment_info_t()
        if ida_segment.get_segment_info(si, ea):
            cs = int(si.get_sel())
            bitness = _seg_bitness_val(si)
        if hasattr(ida_segment, "get_segment_base"):
            try:
                base = int(ida_segment.get_segment_base(ea))
            except Exception:
                base = 0
    else:
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            s = ida_segment.getseg(ea)
        if s is not None:
            cs = int(s.sel)
            bitness = _seg_bitness_val(s)
            try:
                base = int(ida_segment.get_segm_base(s))
            except Exception:
                base = 0
    ip = max(0, int(ea) - base)
    return cs, ip, bitness >= 32


def _rpc_assemble(params):
    _db()
    ea = _parse_ea(params["ea"])
    text = (params.get("text") or "").strip()
    patch = bool(params.get("patch", False))
    if not text:
        return {"ok": False, "ea": int(ea), "bytes": [], "hex": "", "error": "empty assembly instruction"}

    cs, ip, use32 = _seg_asm_context(ea)
    raw = None
    err = None

    if hasattr(ida_idp, "AssembleLine"):
        try:
            res = ida_idp.AssembleLine(ea, cs, ip, use32, text)
            if isinstance(res, (bytes, bytearray)) and len(res) > 0:
                raw = bytes(res)
            elif isinstance(res, str) and len(res) > 0:
                raw = res.encode("latin-1")
            else:
                err = f"IDA assembler rejected instruction: {text}"
        except Exception as e:
            err = str(e)
    elif patch and hasattr(ida_idp, "assemble"):
        try:
            if ida_idp.assemble(ea, cs, ip, use32, text):
                sz = max(1, int(ida_bytes.get_item_size(ea)))
                raw = ida_bytes.get_bytes(ea, sz) or b""
                _invalidate_caches()
                _mark_cfunc_dirty_if_needed(ea)
                _mark_dirty()
                return {
                    "ok": True,
                    "ea": int(ea),
                    "bytes": list(raw),
                    "hex": " ".join(f"{b:02x}" for b in raw),
                    "error": None,
                }
            err = f"IDA assemble failed for: {text}"
        except Exception as e:
            err = str(e)
    else:
        err = "IDA inline assembler is not available for this processor"

    if raw is None:
        return {"ok": False, "ea": int(ea), "bytes": [], "hex": "", "error": err or "assembly failed"}

    if patch:
        ida_bytes.patch_bytes(ea, raw)
        _invalidate_caches()
        _mark_cfunc_dirty_if_needed(ea)
        _mark_dirty()

    return {
        "ok": True,
        "ea": int(ea),
        "bytes": list(raw),
        "hex": " ".join(f"{b:02x}" for b in raw),
        "error": None,
    }


# ---------------------------------------------------------------------------
# Patch Revert, Colors, Segments, Rebase, Reanalyze, Headers, Export, Scripts
# ---------------------------------------------------------------------------


def _rpc_revert_patch(params):
    _db()
    ea = _parse_ea(params["ea"])
    size = max(1, int(params.get("size") or 1))
    reverted = 0
    for i in range(size):
        if ida_bytes.revert_byte(ea + i):
            reverted += 1
    _invalidate_caches()
    _mark_cfunc_dirty_if_needed(ea)
    _mark_dirty()
    return {
        "ea": int(ea),
        "summary": f"Reverted {reverted} patched byte(s) at 0x{ea:x}",
        "invalidated": ["disasm", "cfg", "pseudo", "bytes"],
    }


def _rpc_set_item_color(params):
    _db()
    ea = _parse_ea(params["ea"])
    color = params.get("color")
    if color is None:
        if hasattr(ida_nalt, "del_item_color"):
            ida_nalt.del_item_color(ea)
        else:
            ida_nalt.set_item_color(ea, _DEFCOLOR)
        summary = f"Cleared color at 0x{ea:x}"
    else:
        ida_nalt.set_item_color(ea, _rgb_to_bgr(color))
        summary = f"Set item color at 0x{ea:x} to #{int(color) & 0xFFFFFF:06x}"
    _mark_dirty()
    return {
        "ea": int(ea),
        "summary": summary,
        "invalidated": ["disasm", "cfg"],
    }


def _parse_perms_str(perms):
    p = (perms or "").lower()
    mask = 0
    if "r" in p:
        mask |= getattr(ida_segment, "SEGPERM_READ", 4)
    if "w" in p:
        mask |= getattr(ida_segment, "SEGPERM_WRITE", 2)
    if "x" in p:
        mask |= getattr(ida_segment, "SEGPERM_EXEC", 1)
    return mask


def _rpc_edit_segment(params):
    _db()
    ea = _parse_ea(params["ea"])
    name = params.get("name")
    sclass = params.get("class")
    perms = params.get("perms")

    if ida_pro.IDA_SDK_VERSION >= 950 and hasattr(ida_segment, "get_segment_info"):
        si = ida_segment.segment_info_t()
        if not ida_segment.get_segment_info(si, ea):
            raise LookupError(f"no segment at 0x{ea:x}")
        seg_start = int(si.start_ea)
        if name is not None:
            if not ida_segment.set_segment_name(seg_start, name, 0):
                raise ValueError(f"cannot rename segment at 0x{seg_start:x} to {name!r}")
        if sclass is not None:
            if not ida_segment.set_segment_class(seg_start, sclass, 0):
                raise ValueError(f"cannot set segment class at 0x{seg_start:x} to {sclass!r}")
        if perms is not None:
            ida_segment.get_segment_info(si, seg_start)
            si.set_perm(_parse_perms_str(perms))
            if not ida_segment.set_segment_info(si, 0):
                raise ValueError(f"cannot update segment permissions at 0x{seg_start:x}")
    else:
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            seg = ida_segment.getseg(ea)
        if seg is None:
            raise LookupError(f"no segment at 0x{ea:x}")
        seg_start = int(seg.start_ea)
        if name is not None:
            if not ida_segment.set_segm_name(seg, name, 0):
                raise ValueError(f"cannot rename segment at 0x{seg_start:x} to {name!r}")
        if sclass is not None:
            if not ida_segment.set_segm_class(seg, sclass, 0):
                raise ValueError(f"cannot set segment class at 0x{seg_start:x} to {sclass!r}")
        if perms is not None:
            seg.perm = _parse_perms_str(perms)
            ida_segment.update_segm(seg)

    _invalidate_caches()
    _mark_dirty()
    return {
        "ea": seg_start,
        "summary": f"Updated segment at 0x{seg_start:x}",
        "invalidated": ["disasm", "tables", "nav_band"],
    }


def _rpc_rebase_program(params):
    _db()
    delta = int(params["delta"])
    flags = getattr(ida_segment, "MSF_FIXONCE", 0)
    res = ida_segment.rebase_program(delta, flags)
    _arm_sigint()
    if res != 0:
        raise ValueError(f"rebase_program failed (code {res})")
    _invalidate_caches()
    _mark_dirty()
    return {
        "ea": None,
        "summary": f"Rebased program by {delta:+#x}",
        "invalidated": ["all"],
    }


def _rpc_reanalyze(params):
    db = _db()
    start_ea = _parse_ea(params["start_ea"]) if params.get("start_ea") is not None else int(db.minimum_ea)
    end_ea = _parse_ea(params["end_ea"]) if params.get("end_ea") is not None else int(db.maximum_ea)
    ida_auto.plan_range(start_ea, end_ea)
    ida_auto.auto_wait()
    _arm_sigint()
    _invalidate_caches()
    _mark_dirty()
    return {
        "ea": start_ea,
        "summary": f"Reanalyzed 0x{start_ea:x}..0x{end_ea:x}",
        "invalidated": ["all"],
    }


def _rpc_load_header(params):
    _db()
    path = (params.get("path") or "").strip()
    if not path:
        raise ValueError("load_header requires a file path")
    if not os.path.isfile(path):
        raise FileNotFoundError(f"header file not found: {path}")
    til = ida_typeinf.get_idati()
    hti_fil = getattr(ida_typeinf, "HTI_FIL", 1)
    errs = ida_typeinf.parse_decls(til, path, None, hti_fil)
    if errs:
        raise ValueError(f"failed to parse header {path} ({errs} error(s))")
    _mark_dirty()
    return {
        "ea": None,
        "summary": f"Loaded C header {os.path.basename(path)}",
        "invalidated": ["types", "disasm", "pseudo"],
    }


def _rpc_export_file(params):
    db = _db()
    kind = (params.get("kind") or "asm").lower()
    path = (params.get("path") or "").strip()
    func_ea_raw = params.get("func_ea")
    if not path:
        raise ValueError("export_file requires a destination path")

    abs_path = os.path.abspath(path)
    parent = os.path.dirname(abs_path)
    if parent:
        os.makedirs(parent, exist_ok=True)

    start_ea = int(db.minimum_ea)
    end_ea = int(db.maximum_ea)
    if func_ea_raw is not None:
        f = _get_func(_parse_ea(func_ea_raw))
        if f is not None:
            start_ea = int(f.start_ea)
            end_ea = int(f.end_ea)

    if kind in ("asm", "lst", "map"):
        otype_map = {
            "asm": ida_loader.OFILE_ASM,
            "lst": ida_loader.OFILE_LST,
            "map": ida_loader.OFILE_MAP,
        }
        if ida_fpro is None or not hasattr(ida_loader, "gen_file"):
            raise RuntimeError("ida_fpro/gen_file is not available")
        qf = ida_fpro.qfile_t()
        if not qf.open(abs_path, "wb"):
            raise OSError(f"cannot open output file: {abs_path}")
        try:
            nlines = ida_loader.gen_file(otype_map[kind], qf.get_fp(), start_ea, end_ea, 0)
        finally:
            qf.close()
        written = os.path.getsize(abs_path) if os.path.exists(abs_path) else 0
        return {
            "ok": nlines >= 0,
            "path": abs_path,
            "bytes_written": int(written),
            "message": f"Exported {kind.upper()} ({nlines} line(s))" if nlines >= 0 else f"gen_file failed ({nlines})",
        }

    if kind == "header":
        til = ida_typeinf.get_idati()
        pr_flags = (
            getattr(ida_typeinf, "PRTYPE_MULTI", 0)
            | getattr(ida_typeinf, "PRTYPE_TYPE", 0)
            | getattr(ida_typeinf, "PRTYPE_SEMI", 0)
            | getattr(ida_typeinf, "PRTYPE_DEF", 0)
        )
        chunks = [f"/* Local types exported from {db.module or 'database'} */\n"]
        count = 0
        if til is not None:
            limit_ord = _ordinal_limit(til)
            for ordinal in range(1, limit_ord):
                tif = ida_typeinf.tinfo_t()
                if not tif.get_numbered_type(til, ordinal):
                    continue
                name = tif.get_type_name() or ""
                if not name:
                    continue
                try:
                    decl = tif._print(name, pr_flags) or str(tif)
                except Exception:
                    decl = str(tif)
                if not decl.rstrip().endswith(";"):
                    decl = decl.rstrip() + ";"
                chunks.append(decl + "\n\n")
                count += 1
        data = "".join(chunks).encode("utf-8")
        with open(abs_path, "wb") as out_f:
            out_f.write(data)
        return {
            "ok": True,
            "path": abs_path,
            "bytes_written": len(data),
            "message": f"Exported {count} local type(s)",
        }

    if kind == "c":
        if not _HAS_HEXRAYS:
            raise RuntimeError("Hex-Rays decompiler is not available for C export")
        if func_ea_raw is not None:
            f = _get_func(_parse_ea(func_ea_raw))
            if f is None:
                raise LookupError(f"no function at 0x{_parse_ea(func_ea_raw):x}")
            targets = [f]
        else:
            targets = list(_funcs())
        chunks = [f"/* Decompiled from {db.module or 'database'} */\n\n"]
        ok_count = 0
        for f in targets:
            fea = int(f.start_ea)
            fname = ida_funcs.get_func_name(fea) or f"sub_{fea:x}"
            try:
                cf = ida_hexrays.decompile(fea)
                _arm_sigint()
                if cf is not None:
                    chunks.append(f"// {fname} @ 0x{fea:x}\n")
                    chunks.append(str(cf) + "\n\n")
                    ok_count += 1
            except Exception:
                _arm_sigint()
                continue
        data = "".join(chunks).encode("utf-8")
        with open(abs_path, "wb") as out_f:
            out_f.write(data)
        return {
            "ok": True,
            "path": abs_path,
            "bytes_written": len(data),
            "message": f"Decompiled {ok_count}/{len(targets)} function(s)",
        }

    if kind == "patched_exe":
        # Try native gen_exe_file first if supported by loader
        if ida_fpro is not None and hasattr(ida_loader, "gen_exe_file"):
            try:
                if ida_loader.gen_exe_file(None) == 1:
                    qf = ida_fpro.qfile_t()
                    if qf.open(abs_path, "wb"):
                        try:
                            ok = ida_loader.gen_exe_file(qf.get_fp()) == 1
                        finally:
                            qf.close()
                        if ok and os.path.exists(abs_path):
                            return {
                                "ok": True,
                                "path": abs_path,
                                "bytes_written": int(os.path.getsize(abs_path)),
                                "message": "Generated executable via IDA loader",
                            }
            except Exception:
                pass
        # Fallback: copy original input file and apply all database patches at their file offsets
        input_path = ida_loader.get_path(ida_loader.PATH_TYPE_INPUT) or ""
        if not input_path or not os.path.isfile(input_path):
            raise FileNotFoundError(f"original input binary not found for patching: {input_path!r}")
        with open(input_path, "rb") as in_f:
            buf = bytearray(in_f.read())
        applied = 0

        def _apply(ea, fpos, org_val, patch_val):
            nonlocal applied
            off = fpos if (fpos is not None and fpos >= 0) else _file_offset(ea)
            if off is not None and 0 <= off < len(buf):
                buf[off] = int(patch_val) & 0xFF
                applied += 1
            return 0

        ida_bytes.visit_patched_bytes(db.minimum_ea, db.maximum_ea, _apply)
        with open(abs_path, "wb") as out_f:
            out_f.write(buf)
        return {
            "ok": True,
            "path": abs_path,
            "bytes_written": len(buf),
            "message": f"Wrote patched binary ({applied} patched byte(s) applied)",
        }

    raise ValueError(f"unknown export kind: {kind}")


def _rpc_run_script_file(params):
    _db()
    path = (params.get("path") or "").strip()
    if not path:
        raise ValueError("run_script_file requires a file path")
    if not os.path.isfile(path):
        raise FileNotFoundError(f"script file not found: {path}")
    with open(path, "r", encoding="utf-8") as f:
        code = f.read()

    buf = io.StringIO()
    error = None
    had_file = "__file__" in NS
    prev_file = NS.get("__file__")
    NS["__file__"] = os.path.abspath(path)
    try:
        _arm_sigint()
        with redirect_stdout(buf), redirect_stderr(buf):
            exec(compile(code, path, "exec"), NS)
    except KeyboardInterrupt:
        error = "KeyboardInterrupt: interrupted (timeout or cancel)"
    except BaseException:
        error = traceback.format_exc()
    finally:
        if had_file:
            NS["__file__"] = prev_file
        else:
            NS.pop("__file__", None)
    _invalidate_caches()
    return {"output": buf.getvalue(), "value": None, "error": error, "invalidated": ["all"]}


def _rpc_patch_bytes(params):
    _db()
    ea = _parse_ea(params["ea"])
    raw = bytes(int(b) & 0xFF for b in (params.get("bytes") or ()))
    if not raw:
        raise ValueError("patch_bytes requires at least one byte")
    ida_bytes.patch_bytes(ea, raw)
    _invalidate_caches()
    _mark_cfunc_dirty_if_needed(ea)
    return {
        "ea": int(ea),
        "summary": f"Patched {len(raw)} byte(s) at 0x{ea:x}",
        "invalidated": ["disasm", "cfg", "pseudo", "bytes"],
    }


def _rpc_undo(params):
    _db()
    if ida_undo is None or not hasattr(ida_undo, "perform_undo"):
        raise RuntimeError("undo is not supported by this IDA version")
    if not ida_undo.perform_undo():
        raise RuntimeError("nothing to undo")
    _invalidate_caches()
    return {
        "ea": None,
        "summary": "Undid last database action",
        "invalidated": ["all"],
    }


def _rpc_redo(params):
    _db()
    if ida_undo is None or not hasattr(ida_undo, "perform_redo"):
        raise RuntimeError("redo is not supported by this IDA version")
    if not ida_undo.perform_redo():
        raise RuntimeError("nothing to redo")
    _invalidate_caches()
    return {
        "ea": None,
        "summary": "Redid database action",
        "invalidated": ["all"],
    }


def _rpc_exec(params):
    code = params.get("code") or ""
    buf = io.StringIO()
    value = None
    error = None
    try:
        tree = ast.parse(code, _EXEC_FILE, "exec")
        last = None
        if tree.body and isinstance(tree.body[-1], ast.Expr):
            last = ast.Expression(tree.body.pop().value)
        _arm_sigint()
        with redirect_stdout(buf), redirect_stderr(buf):
            if tree.body:
                exec(compile(tree, _EXEC_FILE, "exec"), NS)
            if last is not None:
                v = eval(compile(last, _EXEC_FILE, "eval"), NS)
                if v is not None:
                    value = repr(v)
    except KeyboardInterrupt:
        error = "KeyboardInterrupt: interrupted (timeout or cancel)"
    except BaseException:
        error = traceback.format_exc()
    _invalidate_caches()
    return {"output": buf.getvalue(), "value": value, "error": error, "invalidated": ["all"]}


def _rpc_save(params):
    global _DIRTY
    _db()
    p = _idb_path()
    if not p or not ida_loader.save_database(p, 0):
        raise RuntimeError("save failed")
    _DIRTY = False
    return {"path": p}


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
    "list_function_folders": _rpc_list_function_folders,
    "create_function_folder": _rpc_create_function_folder,
    "rename_function_folder": _rpc_rename_function_folder,
    "delete_function_folder": _rpc_delete_function_folder,
    "move_functions": _rpc_move_functions,
    "list_strings": _rpc_list_strings,
    "list_imports": _rpc_list_imports,
    "list_exports": _rpc_list_exports,
    "list_segments": _rpc_list_segments,
    "list_types": _rpc_list_types,
    "type_detail": _rpc_type_detail,
    "list_names": _rpc_list_names,
    "list_problems": _rpc_list_problems,
    "list_type_libs": _rpc_list_type_libs,
    "load_type_lib": _rpc_load_type_lib,
    "list_signatures": _rpc_list_signatures,
    "apply_signature": _rpc_apply_signature,
    "xrefs": _rpc_xrefs,
    "xref_tree": _rpc_xref_tree,
    "find_next": _rpc_find_next,
    "find_reg_access": _rpc_find_reg_access,
    "eval_expr": _rpc_eval_expr,
    "assemble": _rpc_assemble,
    "read_bytes": _rpc_read_bytes,
    "ea_info": _rpc_ea_info,
    "search": _rpc_search,
    "patched_bytes": _rpc_patched_bytes,
    "rename": _rpc_rename,
    "rename_lvar": _rpc_rename_lvar,
    "set_lvar_type": _rpc_set_lvar_type,
    "set_lvar_comment": _rpc_set_lvar_comment,
    "map_lvar": _rpc_map_lvar,
    "unmap_lvar": _rpc_unmap_lvar,
    "force_call_type": _rpc_force_call_type,
    "reset_decompiler": _rpc_reset_decompiler,
    "copy_pseudo_comments": _rpc_copy_pseudo_comments,
    "comment": _rpc_comment,
    "set_type": _rpc_set_type,
    "upsert_type": _rpc_upsert_type,
    "delete_type": _rpc_delete_type,
    "make_code": _rpc_make_code,
    "make_data": _rpc_make_data,
    "make_data_ex": _rpc_make_data_ex,
    "make_string": _rpc_make_string,
    "make_string_ex": _rpc_make_string_ex,
    "make_array": _rpc_make_array,
    "undefine": _rpc_undefine,
    "make_function": _rpc_make_function,
    "delete_function": _rpc_delete_function,
    "edit_function": _rpc_edit_function,
    "set_func_end": _rpc_set_func_end,
    "get_stack_frame": _rpc_get_stack_frame,
    "rename_stack_var": _rpc_rename_stack_var,
    "set_stack_var_type": _rpc_set_stack_var_type,
    "set_sp_delta": _rpc_set_sp_delta,
    "rename_register": _rpc_rename_register,
    "set_operand_repr": _rpc_set_operand_repr,
    "set_operand_repr_ex": _rpc_set_operand_repr_ex,
    "patch_bytes": _rpc_patch_bytes,
    "revert_patch": _rpc_revert_patch,
    "set_item_color": _rpc_set_item_color,
    "edit_segment": _rpc_edit_segment,
    "rebase_program": _rpc_rebase_program,
    "reanalyze": _rpc_reanalyze,
    "load_header": _rpc_load_header,
    "export_file": _rpc_export_file,
    "run_script_file": _rpc_run_script_file,
    "undo": _rpc_undo,
    "redo": _rpc_redo,
    "exec": _rpc_exec,
    "save": _rpc_save,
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
        # Defer SIGINT while writing so a late interrupt cannot truncate a frame; it is
        # delivered after unblocking and swallowed by the idle loop.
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


# Windows cannot deliver SIGINT to one child process (kill terminates it), so the supervisor writes
# `{"interrupt": <id>}` to the socket instead. The connection's reader thread schedules
# KeyboardInterrupt in the main thread (at most once) while that request runs. Scheduling is
# asynchronous, so `_run` absorbs a pending interrupt before the response is written: it can
# never truncate a frame or hit the next request.
_WINDOWS = sys.platform == "win32"
# How long `_run` spins for a scheduled interrupt the request's own code already swallowed.
_INTERRUPT_ABSORB_S = 0.5
# How long the worker keeps its database open with no supervisor connected before it saves and exits.
_ORPHAN_S = 600.0
_requests = queue.Queue()
_running_lock = threading.Lock()
_running_id = None
_interrupt_pending = False
_conn_lock = threading.Lock()
_conn = None
_disconnected_at = time.monotonic()


def _accept_connections():
    """Serve one supervisor connection at a time; a new connection replaces the previous one."""
    while True:
        try:
            conn, _ = _listener.accept()
        except OSError:
            traceback.print_exc()
            return
        threading.Thread(target=_read_requests, args=(conn,), name="omp-ida-conn", daemon=True).start()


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
    """Run `handler` as request `req_id`; returns (ok, result or exception) with no interrupt left pending.

    A KeyboardInterrupt can surface at any bytecode boundary from the moment `req_id` is
    running until the pending interrupt is absorbed, so every step sits inside one retry loop.
    """
    global _running_id, _interrupt_pending
    ok, value, started, finished, delivered = False, None, False, False, False
    while True:
        try:
            if not started:
                started = True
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
            # A scheduled interrupt fires at the next bytecode boundary; let it fire here.
            deadline = time.monotonic() + _INTERRUPT_ABSORB_S if pending else 0
            while time.monotonic() < deadline:
                pass
            return ok, value
        except KeyboardInterrupt as e:
            delivered = True
            if not ok:
                value = e


def _close_and_exit(save):
    global DB
    code = 0
    if DB is not None:
        try:
            DB.close(save=save)
        except Exception:
            traceback.print_exc()
            code = 1
        DB = None
    sys.exit(code)


def _handle(line):
    _arm_sigint()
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
                if DB is not None:
                    DB.close(save=save)
            except Exception as e:
                _send({"id": req_id, "ok": False, "error": _error(e)})
                traceback.print_exc()
                sys.exit(1)
            _send({"id": req_id, "ok": True, "result": {"closed": True, "saved": save}})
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
        _send({"id": req_id, "ok": True, "result": result, "dirty": _DIRTY})
    else:
        _send({"id": req_id, "ok": False, "error": _error(result), "dirty": _DIRTY})


def main():
    threading.Thread(target=_accept_connections, name="omp-ida-accept", daemon=True).start()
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
