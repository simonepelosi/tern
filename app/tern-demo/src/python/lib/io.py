class UnsupportedOperation(ValueError):
    pass


class _Reader:
    """What files and in-memory text share: a buffer and a place in it."""

    def _fill(self, data):
        self._data = data
        self._at = 0
        self.closed = False

    def _check(self):
        if self.closed:
            raise ValueError("I/O operation on closed file.")

    def read(self, size=-1):
        self._check()
        end = len(self._data) if size is None or size < 0 else self._at + size
        part = self._data[self._at : end]
        self._at = min(end, len(self._data))
        return part

    def readline(self):
        self._check()
        line = b"\n" if isinstance(self._data, bytes) else "\n"
        if isinstance(line, bytes):
            end = self._at
            while end < len(self._data) and self._data[end] != 10:
                end += 1
            end += 1
        else:
            end = self._data.find(line, self._at) + 1 or len(self._data)
        part = self._data[self._at : end]
        self._at = min(end, len(self._data))
        return part

    def readlines(self):
        return list(self)

    def __iter__(self):
        while line := self.readline():
            yield line

    def __next__(self):
        line = self.readline()
        if not line:
            raise StopIteration
        return line

    def seek(self, at, whence=0):
        self._check()
        self._at = max(0, at + (0 if whence == 0 else self._at if whence == 1 else len(self._data)))
        return self._at

    def tell(self):
        return self._at

    def flush(self):
        pass

    def close(self):
        self.closed = True

    def readable(self):
        return True

    def __enter__(self):
        self._check()
        return self

    def __exit__(self, kind, value, traceback):
        self.close()


class StringIO(_Reader):
    def __init__(self, initial_value=""):
        self._fill(initial_value)

    def write(self, text):
        self._check()
        if not isinstance(text, str):
            raise TypeError(f"string argument expected, got {type(text).__name__!r}")
        self._data = self._data[: self._at] + text + self._data[self._at + len(text) :]
        self._at += len(text)
        return len(text)

    def getvalue(self):
        return self._data


class BytesIO(_Reader):
    def __init__(self, initial_bytes=b""):
        self._fill(initial_bytes)

    def write(self, data):
        self._check()
        self._data = self._data[: self._at] + data + self._data[self._at + len(data) :]
        self._at += len(data)
        return len(data)

    def getvalue(self):
        return self._data


class _File(_Reader):
    def __init__(self, path, mode):
        self.name = _path(path)
        self.mode = mode
        self._binary = "b" in mode
        self._reads = "r" in mode or "+" in mode
        self._writes = "r" not in mode or "+" in mode
        data = b""
        if "x" in mode:
            try:
                _read(self.name)
            except FileNotFoundError:
                pass
            else:
                raise FileExistsError(17, "File exists", self.name)
        if "r" in mode or "a" in mode and "+" in mode:
            data = _read(self.name)
        elif "a" not in mode:
            _write(self.name, b"", True)
        self._fill(data if self._binary else data.decode())
        if "a" in mode:
            self._at = len(self._data)

    def read(self, size=-1):
        if not self._reads:
            raise UnsupportedOperation("not readable")
        return super().read(size)

    def readline(self):
        if not self._reads:
            raise UnsupportedOperation("not readable")
        return super().readline()

    def write(self, data):
        self._check()
        if not self._writes:
            raise UnsupportedOperation("not writable")
        if self._binary == isinstance(data, str):
            wanted = "a bytes-like object is required, not" if self._binary else "write() argument must be str, not"
            raise TypeError(f"{wanted} {type(data).__name__}")
        if "+" in self.mode and "a" not in self.mode:
            self._data = self._data[: self._at] + data + self._data[self._at + len(data) :]
            self._at += len(data)
            _write(self.name, self._data, True)
        else:
            _write(self.name, data, False)
        return len(data)

    def writelines(self, lines):
        for line in lines:
            self.write(line)

    def truncate(self, size=None):
        self._data = self._data[: self._at if size is None else size]
        _write(self.name, self._data, True)

    def writable(self):
        return self._writes

    def __repr__(self):
        return f"<_io.TextIOWrapper name={self.name!r} mode={self.mode!r} encoding='UTF-8'>"


def open(file, mode="r", buffering=-1, encoding=None, errors=None, newline=None):
    if not mode or any(c not in "rwaxbt+" for c in mode) or sum(c in "rwax" for c in mode) != 1:
        raise ValueError(f"invalid mode: {mode!r}")
    return _File(file, mode)
