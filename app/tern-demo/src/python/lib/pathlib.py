import os


class Path:
    def __init__(self, *parts):
        self._path = os.path.join(*parts) if parts else "."
        if len(self._path) > 1:
            while "//" in self._path:
                self._path = self._path.replace("//", "/")
            self._path = self._path.removeprefix("./").rstrip("/") or "."

    def __fspath__(self):
        return self._path

    __str__ = __fspath__

    def __repr__(self):
        return f"PosixPath({self._path!r})"

    def __truediv__(self, other):
        return Path(self._path, other)

    def __rtruediv__(self, other):
        return Path(other, self._path)

    def __eq__(self, other):
        return isinstance(other, Path) and self._path == other._path

    def __hash__(self):
        return hash(self._path)

    def __lt__(self, other):
        return self._path < other._path

    @classmethod
    def cwd(cls):
        return cls(os.getcwd())

    @classmethod
    def home(cls):
        return cls(os.environ["HOME"])

    @property
    def name(self):
        return "" if self._path in (".", "/") else os.path.basename(self._path)

    @property
    def stem(self):
        return os.path.splitext(self.name)[0]

    @property
    def suffix(self):
        return os.path.splitext(self.name)[1]

    @property
    def parent(self):
        return Path(os.path.dirname(self._path) or ".")

    @property
    def parents(self):
        out, path = [], self
        while path.parent != path:
            path = path.parent
            out.append(path)
        return out

    @property
    def parts(self):
        first = ("/",) if self._path.startswith("/") else ()
        return first + tuple(part for part in self._path.split("/") if part)

    def joinpath(self, *parts):
        return Path(self._path, *parts)

    def with_name(self, name):
        return self.parent / name

    def with_suffix(self, suffix):
        return self.parent / (self.stem + suffix)

    def exists(self):
        return os.path.exists(self)

    def is_file(self):
        return os.path.isfile(self)

    def is_dir(self):
        return os.path.isdir(self)

    def is_absolute(self):
        return os.path.isabs(self)

    def absolute(self):
        return Path(os.path.abspath(self))

    resolve = absolute

    def expanduser(self):
        return Path(os.path.expanduser(self))

    def relative_to(self, other):
        base = str(other).rstrip("/") + "/"
        if not self._path.startswith(base):
            raise ValueError(f"{self._path!r} is not in the subpath of {str(other)!r}")
        return Path(self._path.removeprefix(base))

    def open(self, mode="r", **options):
        return open(self, mode, **options)

    def read_text(self, encoding=None):
        with open(self) as file:
            return file.read()

    def read_bytes(self):
        with open(self, "rb") as file:
            return file.read()

    def write_text(self, data, encoding=None):
        with open(self, "w") as file:
            return file.write(data)

    def write_bytes(self, data):
        with open(self, "wb") as file:
            return file.write(data)

    def iterdir(self):
        return iter([self / name for name in os.listdir(self)])

    def _match(self, name, pattern):
        if not pattern:
            return not name
        if pattern[0] == "*":
            return any(self._match(name[at:], pattern[1:]) for at in range(len(name) + 1))
        return bool(name) and pattern[0] in ("?", name[0]) and self._match(name[1:], pattern[1:])

    def glob(self, pattern):
        first, _, rest = pattern.partition("/")
        if first == "**":
            yield from self.glob(rest or "*")
            for child in self.iterdir():
                if child.is_dir():
                    yield from child.glob(pattern)
            return
        for child in self.iterdir():
            if self._match(child.name, first):
                if not rest:
                    yield child
                elif child.is_dir():
                    yield from child.glob(rest)

    def rglob(self, pattern):
        return self.glob("**/" + pattern)

    def mkdir(self, mode=0o777, parents=False, exist_ok=False):
        if self.exists():
            if exist_ok:
                return
            raise FileExistsError(17, "File exists", self._path)
        if parents:
            os.makedirs(self)
        else:
            os.mkdir(self)

    def unlink(self, missing_ok=False):
        if not (missing_ok and not self.exists()):
            os.remove(self)

    def rmdir(self):
        os.rmdir(self)

    def rename(self, target):
        os.rename(self, target)
        return Path(target)


PosixPath = PurePath = Path
