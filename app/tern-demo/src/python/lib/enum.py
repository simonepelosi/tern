class auto:
    pass


class Enum:
    def __init_subclass__(cls, **kwargs):
        members = {}
        last = 0
        for name, value in list(cls.__dict__.items()):
            if name.startswith("_") or callable(value) or isinstance(value, (property, classmethod, staticmethod)):
                continue
            if isinstance(value, auto):
                value = cls._next(last, name)
            last = value
            for other in members.values():
                if other.value == value:
                    members[name] = other
                    break
            else:
                member = cls._create(value)
                object.__setattr__(member, "name", name)
                object.__setattr__(member, "value", value)
                own = cls.__dict__.get("__init__")
                if own is not None:
                    own(member, *(value if isinstance(value, tuple) else (value,)))
                members[name] = member
            setattr(cls, name, members[name])
        cls._members = members

    @classmethod
    def _create(cls, value):
        return object.__new__(cls)

    @classmethod
    def _next(cls, last, name):
        return last + 1

    def __new__(cls, value):
        for member in cls._members.values():
            if member.value == value:
                return member
        raise ValueError(f"{value!r} is not a valid {cls.__qualname__}")

    def __class_iter__(cls):
        seen = []
        for member in cls._members.values():
            if not any(member is other for other in seen):
                seen.append(member)
        return seen

    def __class_len__(cls):
        return len(cls.__class_iter__(cls))

    def __class_getitem__(cls, name):
        return cls._members[name]

    def __repr__(self):
        return f"<{type(self).__name__}.{self.name}: {self.value!r}>"

    def __str__(self):
        return f"{type(self).__name__}.{self.name}"

    def __hash__(self):
        return hash(self.name)

    def __eq__(self, other):
        return self is other


class IntEnum(int, Enum):
    @classmethod
    def _create(cls, value):
        return int.__new__(cls, value)

    def __str__(self):
        return str(self.value)

    def __eq__(self, other):
        return int(self) == other

    def __hash__(self):
        return hash(int(self))


class StrEnum(str, Enum):
    @classmethod
    def _create(cls, value):
        return str.__new__(cls, value)

    @classmethod
    def _next(cls, last, name):
        return name.lower()

    def __str__(self):
        return self.value

    def __eq__(self, other):
        return self.value == (other.value if isinstance(other, Enum) else other)

    def __hash__(self):
        return hash(self.value)


class Flag(Enum):
    @classmethod
    def _next(cls, last, name):
        return last * 2 or 1

    @classmethod
    def _of(cls, value):
        for member in cls._members.values():
            if member.value == value:
                return member
        made = object.__new__(cls)
        names = [name for name, member in cls._members.items() if member.value & value]
        object.__setattr__(made, "name", "|".join(names))
        object.__setattr__(made, "value", value)
        return made

    def __or__(self, other):
        return self._of(self.value | other.value)

    def __and__(self, other):
        return self._of(self.value & other.value)

    def __xor__(self, other):
        return self._of(self.value ^ other.value)

    def __contains__(self, other):
        return other.value & self.value == other.value

    def __bool__(self):
        return self.value != 0

    def __eq__(self, other):
        return type(self) is type(other) and self.value == other.value

    def __hash__(self):
        return hash(self.value)


IntFlag = Flag


def unique(cls):
    names = [name for name, member in cls._members.items() if member.name != name]
    if names:
        raise ValueError(f"duplicate values found in {cls!r}: {', '.join(names)}")
    return cls
