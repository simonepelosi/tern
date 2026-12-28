name = "posix"
sep = "/"
linesep = "\n"
environ = {"HOME": "/Users/demo", "USER": "demo", "SHELL": "/bin/zsh", "LANG": "en_US.UTF-8"}


def getenv(key, default=None):
    return environ.get(key, default)


def fspath(path):
    return path if isinstance(path, str) else path.__fspath__()


def listdir(path="."):
    return _list(path)


def mkdir(path, mode=0o777):
    _mkdir(path, False)


def makedirs(name, mode=0o777, exist_ok=False):
    if _stat(name) is not None:
        if exist_ok and _stat(name)[1]:
            return
        raise FileExistsError(17, "File exists", fspath(name))
    _mkdir(name, True)


unlink = remove
replace = rename


def walk(top):
    names = _list(top)
    dirs = [name for name in names if path.isdir(path.join(top, name))]
    files = [name for name in names if name not in dirs]
    yield top, dirs, files
    for name in dirs:
        yield from walk(path.join(top, name))


class _Path:
    sep = "/"

    @staticmethod
    def join(first, *rest):
        out = fspath(first)
        for part in map(fspath, rest):
            if part.startswith("/"):
                out = part
            elif not out or out.endswith("/"):
                out += part
            else:
                out += "/" + part
        return out

    @staticmethod
    def split(path):
        head, _, tail = fspath(path).rpartition("/")
        return (head or ("/" if fspath(path).startswith("/") else "")), tail

    @staticmethod
    def basename(path):
        return _Path.split(path)[1]

    @staticmethod
    def dirname(path):
        return _Path.split(path)[0]

    @staticmethod
    def splitext(path):
        path = fspath(path)
        base = path.rpartition("/")[2]
        at = base.rfind(".")
        if at <= 0:
            return path, ""
        cut = len(path) - len(base) + at
        return path[:cut], path[cut:]

    @staticmethod
    def exists(path):
        return _stat(path) is not None

    @staticmethod
    def isfile(path):
        found = _stat(path)
        return found is not None and found[0]

    @staticmethod
    def isdir(path):
        found = _stat(path)
        return found is not None and found[1]

    @staticmethod
    def getsize(path):
        found = _stat(path)
        if found is None:
            raise FileNotFoundError(2, "No such file or directory", fspath(path))
        return found[2]

    @staticmethod
    def getmtime(path):
        found = _stat(path)
        if found is None:
            raise FileNotFoundError(2, "No such file or directory", fspath(path))
        return found[3]

    @staticmethod
    def isabs(path):
        return fspath(path).startswith("/")

    @staticmethod
    def expanduser(path):
        path = fspath(path)
        return environ["HOME"] + path[1:] if path == "~" or path.startswith("~/") else path

    @staticmethod
    def normpath(path):
        path = fspath(path)
        out = []
        for part in path.split("/"):
            if part == ".." and out and out[-1] != "..":
                out.pop()
            elif part == ".." and path.startswith("/"):
                pass
            elif part not in ("", "."):
                out.append(part)
        return ("/" if path.startswith("/") else "") + "/".join(out) or "."

    @staticmethod
    def abspath(path):
        return _Path.normpath(_Path.join(getcwd(), path))

    realpath = abspath

    @staticmethod
    def relpath(path, start="."):
        path = _Path.abspath(path).split("/")
        start = _Path.abspath(start).split("/")
        same = 0
        while same < min(len(path), len(start)) and path[same] == start[same]:
            same += 1
        return "/".join([".."] * (len(start) - same) + path[same:]) or "."


path = _Path()
