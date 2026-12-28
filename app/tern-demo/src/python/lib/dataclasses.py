class _Missing:
    def __repr__(self):
        return "<dataclasses.MISSING>"


MISSING = _Missing()


class FrozenInstanceError(AttributeError):
    pass


class Field:
    def __init__(self, default, default_factory, init, repr, compare, kw_only=False):
        self.name = None
        self.type = None
        self.default = default
        self.default_factory = default_factory
        self.init = init
        self.repr = repr
        self.compare = compare
        self.kw_only = kw_only


def field(*, default=MISSING, default_factory=MISSING, init=True, repr=True, compare=True,
          hash=None, metadata=None, kw_only=False):
    if default is not MISSING and default_factory is not MISSING:
        raise ValueError("cannot specify both default and default_factory")
    return Field(default, default_factory, init, repr, compare, kw_only)


def fields(thing):
    try:
        return tuple(thing.__dataclass_fields__.values())
    except AttributeError:
        raise TypeError("must be called with a dataclass type or instance") from None


def is_dataclass(thing):
    return hasattr(thing, "__dataclass_fields__")


def asdict(thing):
    if is_dataclass(thing) and not isinstance(thing, type):
        return {f.name: asdict(getattr(thing, f.name)) for f in fields(thing)}
    if isinstance(thing, (list, tuple)):
        return type(thing)([asdict(item) for item in thing])
    if isinstance(thing, dict):
        return {key: asdict(value) for key, value in thing.items()}
    return thing


def astuple(thing):
    if is_dataclass(thing) and not isinstance(thing, type):
        return tuple(astuple(getattr(thing, f.name)) for f in fields(thing))
    if isinstance(thing, (list, tuple)):
        return type(thing)([astuple(item) for item in thing])
    return thing


def replace(thing, **changes):
    values = {f.name: getattr(thing, f.name) for f in fields(thing) if f.init}
    values.update(changes)
    return type(thing)(**values)


def dataclass(cls=None, *, init=True, repr=True, eq=True, order=False, frozen=False,
              unsafe_hash=False, slots=False, kw_only=False, match_args=True):
    def decorate(cls):
        return _build(cls, init, repr, eq, order, frozen, unsafe_hash, kw_only)

    return decorate if cls is None else decorate(cls)


def _build(cls, init, repr_, eq, order, frozen, unsafe_hash, kw_only):
    all_fields = {}
    for base in reversed(cls.__mro__[1:]):
        all_fields.update(getattr(base, "__dataclass_fields__", {}))
    own = cls.__dict__
    for name, kind in own.get("__annotations__", {}).items():
        if "ClassVar" in kind:
            continue
        default = own.get(name, MISSING)
        if isinstance(default, Field):
            each = default
            if each.default is MISSING:
                delattr(cls, name)
            else:
                setattr(cls, name, each.default)
        else:
            each = field(default=default)
        if isinstance(each.default, (list, dict, set)):
            raise ValueError(
                f"mutable default {type(each.default)} for field {name} is not allowed: use default_factory"
            )
        each.name = name
        each.type = kind
        each.kw_only = each.kw_only or kw_only
        all_fields[name] = each
    cls.__dataclass_fields__ = all_fields
    every = list(all_fields.values())
    plain = [f for f in every if f.init and not f.kw_only]
    needed = None
    for f in plain:
        if f.default is MISSING and f.default_factory is MISSING:
            if needed is not None:
                raise TypeError(f"non-default argument {f.name!r} follows default argument {needed!r}")
        else:
            needed = f.name
    title = cls.__name__

    def __init__(self, *args, **kwargs):
        if len(args) > len(plain):
            raise TypeError(
                f"{title}.__init__() takes {len(plain) + 1} positional arguments "
                f"but {len(args) + 1} were given"
            )
        values = dict(zip([f.name for f in plain], args))
        missing = []
        for f in every:
            name = f.name
            if f.init and name in kwargs:
                if name in values:
                    raise TypeError(f"{title}.__init__() got multiple values for argument {name!r}")
                values[name] = kwargs.pop(name)
            elif name not in values:
                if f.default is not MISSING:
                    values[name] = f.default
                elif f.default_factory is not MISSING:
                    values[name] = f.default_factory()
                elif f.init:
                    missing.append(repr(name))
        if kwargs:
            raise TypeError(
                f"{title}.__init__() got an unexpected keyword argument {next(iter(kwargs))!r}"
            )
        if missing:
            count = len(missing)
            listed = " and ".join(missing) if count < 3 else ", ".join(missing[:-1]) + ", and " + missing[-1]
            raise TypeError(
                f"{title}.__init__() missing {count} required positional "
                f"argument{'' if count == 1 else 's'}: {listed}"
            )
        for f in every:
            if f.name in values:
                object.__setattr__(self, f.name, values[f.name])
        hook = getattr(self, "__post_init__", None)
        if hook is not None:
            hook()

    def __repr__(self):
        inner = ", ".join(f"{f.name}={getattr(self, f.name)!r}" for f in every if f.repr)
        return f"{type(self).__qualname__}({inner})"

    compared = [f.name for f in every if f.compare]

    def key(thing):
        return tuple([getattr(thing, name) for name in compared])

    def __eq__(self, other):
        return key(self) == key(other) if type(self) is type(other) else NotImplemented

    def __hash__(self):
        return hash(key(self))

    def refuse(self, name, *value):
        raise FrozenInstanceError(f"cannot {'assign to' if value else 'delete'} field {name!r}")

    def give(name, value):
        if name not in own:
            setattr(cls, name, value)

    if init:
        give("__init__", __init__)
    if repr_:
        give("__repr__", __repr__)
    if eq:
        give("__eq__", __eq__)
        give("__hash__", __hash__ if frozen or unsafe_hash else None)
    if order:
        cls.__lt__ = lambda a, b: key(a) < key(b) if type(a) is type(b) else NotImplemented
        cls.__le__ = lambda a, b: key(a) <= key(b) if type(a) is type(b) else NotImplemented
        cls.__gt__ = lambda a, b: key(a) > key(b) if type(a) is type(b) else NotImplemented
        cls.__ge__ = lambda a, b: key(a) >= key(b) if type(a) is type(b) else NotImplemented
    if frozen:
        cls.__setattr__ = refuse
        cls.__delattr__ = refuse
    give("__match_args__", tuple([f.name for f in plain]))
    return cls
