IGNORECASE = I = 2
MULTILINE = M = 8
DOTALL = S = 16
VERBOSE = X = 64
ASCII = A = 256
UNICODE = U = 32

error = PatternError = ValueError


class Match:
    def __init__(self, pattern, string, spans):
        self.re = pattern
        self.string = string
        self._spans = spans

    def _place(self, group):
        if isinstance(group, str):
            if group not in self.re.groupindex:
                raise IndexError("no such group")
            return self.re.groupindex[group]
        if not 0 <= group < len(self._spans):
            raise IndexError("no such group")
        return group

    def _text(self, group):
        span = self._spans[self._place(group)]
        return None if span is None else self.string[span[0] : span[1]]

    def group(self, *groups):
        if len(groups) < 2:
            return self._text(groups[0] if groups else 0)
        return tuple(self._text(group) for group in groups)

    __getitem__ = _text

    def groups(self, default=None):
        texts = [self._text(at) for at in range(1, len(self._spans))]
        return tuple(default if text is None else text for text in texts)

    def groupdict(self, default=None):
        out = {}
        for name in self.re.groupindex:
            text = self._text(name)
            out[name] = default if text is None else text
        return out

    def span(self, group=0):
        return self._spans[self._place(group)] or (-1, -1)

    def start(self, group=0):
        return self.span(group)[0]

    def end(self, group=0):
        return self.span(group)[1]

    @property
    def lastindex(self):
        found = [at for at, span in enumerate(self._spans) if at and span is not None]
        return found[-1] if found else None

    def expand(self, template):
        return _expand(template)(self)

    def __bool__(self):
        return True

    def __repr__(self):
        return f"<re.Match object; span={self.span()}, match={self.group()!r}>"


def _expand(template):
    if callable(template):
        return template
    if "\\" not in template:
        return lambda match: template
    parts, at = [], 0
    text = ""
    while at < len(template):
        c = template[at]
        if c != "\\" or at + 1 >= len(template):
            text += c
            at += 1
            continue
        after = template[at + 1]
        at += 2
        if after == "g" and template[at : at + 1] == "<":
            end = template.index(">", at)
            name = template[at + 1 : end]
            parts += [text, int(name) if name.isdigit() else name]
            text, at = "", end + 1
        elif after.isdigit():
            digits = after
            if at < len(template) and template[at].isdigit():
                digits += template[at]
                at += 1
            parts += [text, int(digits)]
            text = ""
        else:
            text += {"n": "\n", "t": "\t", "r": "\r", "\\": "\\"}.get(after, "\\" + after)
    parts.append(text)

    def expand(match):
        out = ""
        for at, part in enumerate(parts):
            out += part if at % 2 == 0 else match.group(part) or ""
        return out

    return expand


class Pattern:
    def __init__(self, pattern, flags):
        self.pattern = pattern
        self.flags = flags
        names = _groups(pattern, flags)
        self.groups = len(names) - 1
        self.groupindex = {name: at for at, name in enumerate(names) if name is not None}

    def _all(self, string, pos=0, one=False):
        if not isinstance(string, str):
            raise TypeError(f"expected string or bytes-like object, got {type(string).__name__!r}")
        return [Match(self, string, spans) for spans in _find(self.pattern, self.flags, string, pos, one)]

    def search(self, string, pos=0):
        found = self._all(string, pos, True)
        return found[0] if found else None

    def match(self, string, pos=0):
        found = _anchored(f"^(?:{self.pattern})", self, string[pos:])
        return found and _moved(found, string, pos)

    def fullmatch(self, string, pos=0):
        found = _anchored(f"^(?:{self.pattern})\\z", self, string[pos:])
        return found and _moved(found, string, pos)

    def finditer(self, string, pos=0):
        return iter(self._all(string, pos))

    def findall(self, string, pos=0):
        if self.groups == 0:
            return [match.group() for match in self._all(string, pos)]
        if self.groups == 1:
            return [match.group(1) or "" for match in self._all(string, pos)]
        return [match.groups("") for match in self._all(string, pos)]

    def split(self, string, maxsplit=0):
        out, at = [], 0
        for match in self._all(string):
            if maxsplit and len(out) >= maxsplit * (1 + self.groups):
                break
            out.append(string[at : match.start()])
            out += match.groups()
            at = match.end()
        return out + [string[at:]]

    def subn(self, repl, string, count=0):
        expand = _expand(repl)
        out, at, made = [], 0, 0
        for match in self._all(string):
            if count and made >= count:
                break
            out += [string[at : match.start()], str(expand(match))]
            at = match.end()
            made += 1
        return "".join(out) + string[at:], made

    def sub(self, repl, string, count=0):
        return self.subn(repl, string, count)[0]

    def __repr__(self):
        return f"re.compile({self.pattern!r})"


def _anchored(source, pattern, string):
    # Without MULTILINE, `^` is the start of the text alone.
    found = _find(source.replace("^", "\\A", 1), pattern.flags, string, 0, True)
    return Match(pattern, string, found[0]) if found else None


def _moved(match, string, pos):
    if pos:
        spans = [span and (span[0] + pos, span[1] + pos) for span in match._spans]
        return Match(match.re, string, spans)
    return match


def compile(pattern, flags=0):
    return pattern if isinstance(pattern, Pattern) else Pattern(pattern, flags)


def search(pattern, string, flags=0): return compile(pattern, flags).search(string)
def match(pattern, string, flags=0): return compile(pattern, flags).match(string)
def fullmatch(pattern, string, flags=0): return compile(pattern, flags).fullmatch(string)
def finditer(pattern, string, flags=0): return compile(pattern, flags).finditer(string)
def findall(pattern, string, flags=0): return compile(pattern, flags).findall(string)
def split(pattern, string, maxsplit=0, flags=0): return compile(pattern, flags).split(string, maxsplit)
def sub(pattern, repl, string, count=0, flags=0): return compile(pattern, flags).sub(repl, string, count)
def subn(pattern, repl, string, count=0, flags=0): return compile(pattern, flags).subn(repl, string, count)
def purge(): pass


def escape(pattern):
    return "".join("\\" + c if c in "()[]{}?*+-|^$\\.&~# \t\n\r\v\f" else c for c in pattern)
