class _Form:
    def __init__(self, name):
        self._name = name

    def __getitem__(self, item):
        return self

    def __or__(self, other):
        return self

    __ror__ = __or__

    def __repr__(self):
        return f"typing.{self._name}"


Any = _Form("Any")
Annotated = _Form("Annotated")
Callable = _Form("Callable")
ClassVar = _Form("ClassVar")
Final = _Form("Final")
Generator = _Form("Generator")
Iterable = _Form("Iterable")
Iterator = _Form("Iterator")
Literal = _Form("Literal")
Mapping = _Form("Mapping")
NoReturn = _Form("NoReturn")
Optional = _Form("Optional")
Self = _Form("Self")
Sequence = _Form("Sequence")
Union = _Form("Union")

Dict = dict
FrozenSet = frozenset
List = list
Set = set
Text = str
Tuple = tuple
Type = type

TYPE_CHECKING = False


class Generic:
    pass


class Protocol:
    pass


class TypedDict(dict):
    pass


class NamedTuple(tuple):
    def __init_subclass__(cls, **kwargs):
        names = tuple(cls.__dict__.get("__annotations__", {}))
        defaults = {name: cls.__dict__[name] for name in names if name in cls.__dict__}
        cls._fields = cls.__match_args__ = names
        cls._defaults = defaults
        for at, name in enumerate(names):
            setattr(cls, name, property(lambda self, at=at: self[at]))

    def __new__(cls, *args, **kwargs):
        values = list(args)
        for name in cls._fields[len(args) :]:
            if name in kwargs:
                values.append(kwargs.pop(name))
            elif name in cls._defaults:
                values.append(cls._defaults[name])
            else:
                raise TypeError(f"{cls.__name__}() missing required argument: {name!r}")
        if kwargs or len(values) > len(cls._fields):
            raise TypeError(f"{cls.__name__}() got unexpected arguments")
        return tuple.__new__(cls, values)

    def _asdict(self):
        return dict(zip(self._fields, self))

    def _replace(self, **kwargs):
        return type(self)(**{**self._asdict(), **kwargs})

    def __repr__(self):
        inner = ", ".join(f"{name}={value!r}" for name, value in zip(self._fields, self))
        return f"{type(self).__name__}({inner})"


def TypeVar(name, *constraints, **options):
    return _Form(name)


def NewType(name, base):
    return lambda value: value


def cast(kind, value):
    return value


def overload(function):
    return function


def final(thing):
    return thing


def runtime_checkable(cls):
    return cls


def get_type_hints(thing):
    return dict(getattr(thing, "__annotations__", {}))
