MINYEAR = 1
MAXYEAR = 9999

_DAYS = [0, 31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
_MONTHS = ["", "January", "February", "March", "April", "May", "June", "July", "August",
           "September", "October", "November", "December"]
_WEEK = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"]


def _leap(year):
    return year % 4 == 0 and (year % 100 != 0 or year % 400 == 0)


def _in_month(year, month):
    return 29 if month == 2 and _leap(year) else _DAYS[month]


def _ordinal(year, month, day):
    before = year - 1
    days = before * 365 + before // 4 - before // 100 + before // 400
    return days + sum(_in_month(year, m) for m in range(1, month)) + day


def _from_ordinal(n):
    if not 1 <= n <= 3652059:
        raise OverflowError("date value out of range")
    year = (n - 1) * 400 // 146097 + 1
    while _ordinal(year, 1, 1) > n:
        year -= 1
    while year < 9999 and _ordinal(year + 1, 1, 1) <= n:
        year += 1
    day = n - _ordinal(year, 1, 1) + 1
    month = 1
    while day > _in_month(year, month):
        day -= _in_month(year, month)
        month += 1
    return year, month, day


class timedelta:
    def __init__(self, days=0, seconds=0, microseconds=0, milliseconds=0, minutes=0, hours=0, weeks=0):
        whole = days + weeks * 7
        rest = seconds + minutes * 60 + hours * 3600
        micro = microseconds + milliseconds * 1000
        total = round(whole * 86400000000) + round(rest * 1000000) + round(micro)
        self._total = total
        self.days, left = divmod(total, 86400000000)
        self.seconds, self.microseconds = divmod(left, 1000000)

    @classmethod
    def _of(cls, total):
        return cls(microseconds=total)

    def total_seconds(self):
        return self._total / 1000000

    def __add__(self, other):
        return self._of(self._total + other._total) if isinstance(other, timedelta) else NotImplemented

    def __sub__(self, other):
        return self._of(self._total - other._total) if isinstance(other, timedelta) else NotImplemented

    def __mul__(self, other):
        return self._of(self._total * other) if isinstance(other, (int, float)) else NotImplemented

    __rmul__ = __mul__

    def __truediv__(self, other):
        if isinstance(other, timedelta):
            return self._total / other._total
        return self._of(self._total / other)

    def __floordiv__(self, other):
        if isinstance(other, timedelta):
            return self._total // other._total
        return self._of(self._total // other)

    def __mod__(self, other):
        return self._of(self._total % other._total)

    def __neg__(self):
        return self._of(-self._total)

    def __abs__(self):
        return self._of(abs(self._total))

    def __bool__(self):
        return self._total != 0

    def __eq__(self, other):
        return isinstance(other, timedelta) and self._total == other._total

    def __hash__(self):
        return hash(self._total)

    def __lt__(self, other):
        return self._total < other._total if isinstance(other, timedelta) else NotImplemented

    def __le__(self, other):
        return self._total <= other._total if isinstance(other, timedelta) else NotImplemented

    def __str__(self):
        minutes, seconds = divmod(self.seconds, 60)
        hours, minutes = divmod(minutes, 60)
        text = f"{hours}:{minutes:02}:{seconds:02}"
        if self.microseconds:
            text += f".{self.microseconds:06}"
        if self.days:
            text = f"{self.days} day{'' if abs(self.days) == 1 else 's'}, {text}"
        return text

    def __repr__(self):
        parts = [
            f"{name}={getattr(self, name)}"
            for name in ("days", "seconds", "microseconds")
            if getattr(self, name)
        ]
        return f"datetime.timedelta({', '.join(parts) or '0'})"


class tzinfo:
    pass


class timezone(tzinfo):
    def __init__(self, offset, name=None):
        self._offset = offset
        self._name = name

    def utcoffset(self, when):
        return self._offset

    def tzname(self, when):
        if self._name is not None:
            return self._name
        return "UTC" + (_offset_text(self._offset) if self._offset else "")

    def __eq__(self, other):
        return isinstance(other, timezone) and self._offset == other._offset

    def __hash__(self):
        return hash(self._offset)

    def __str__(self):
        return self.tzname(None)

    def __repr__(self):
        if not self._offset:
            return "datetime.timezone.utc"
        return f"datetime.timezone({self._offset!r})"


def _offset_text(offset, colon=":"):
    total = offset._total // 60000000
    hours, minutes = divmod(abs(total), 60)
    return f"{'-' if total < 0 else '+'}{hours:02}{colon}{minutes:02}"


timezone.utc = timezone(timedelta(0))
UTC = timezone.utc


class _Formats:
    def strftime(self, format):
        out, at = "", 0
        while at < len(format):
            c = format[at]
            at += 1
            if c != "%" or at >= len(format):
                out += c
                continue
            c = format[at]
            at += 1
            bare = c == "-" and at < len(format)
            if bare:
                c = format[at]
                at += 1
            text = self._code(c)
            out += (text.lstrip("0") or "0") if bare else text
        return out

    def __format__(self, spec):
        return self.strftime(spec) if spec else str(self)

    def _code(self, c):
        hour = getattr(self, "hour", 0)
        minute = getattr(self, "minute", 0)
        second = getattr(self, "second", 0)
        zone = getattr(self, "tzinfo", None)
        if c in "HIpMSfTXRzZ%nt":
            if c == "H": return f"{hour:02}"
            if c == "I": return f"{hour % 12 or 12:02}"
            if c == "p": return "AM" if hour < 12 else "PM"
            if c == "M": return f"{minute:02}"
            if c == "S": return f"{second:02}"
            if c == "f": return f"{getattr(self, 'microsecond', 0):06}"
            if c in "TX": return f"{hour:02}:{minute:02}:{second:02}"
            if c == "R": return f"{hour:02}:{minute:02}"
            if c == "z": return _offset_text(zone.utcoffset(self), "") if zone else ""
            if c == "Z": return zone.tzname(self) if zone else ""
            return {"%": "%", "n": "\n", "t": "\t"}[c]
        year = getattr(self, "year", 1900)
        month = getattr(self, "month", 1)
        day = getattr(self, "day", 1)
        week = (_ordinal(year, month, day) + 6) % 7
        if c == "Y": return f"{year:04}"
        if c == "y": return f"{year % 100:02}"
        if c == "m": return f"{month:02}"
        if c == "d": return f"{day:02}"
        if c == "e": return f"{day:2}"
        if c == "B": return _MONTHS[month]
        if c in "bh": return _MONTHS[month][:3]
        if c == "A": return _WEEK[week]
        if c == "a": return _WEEK[week][:3]
        if c == "w": return str((week + 1) % 7)
        if c == "u": return str(week + 1)
        if c == "j": return f"{_ordinal(year, month, day) - _ordinal(year, 1, 1) + 1:03}"
        if c == "F": return f"{year:04}-{month:02}-{day:02}"
        if c in "Dx": return f"{month:02}/{day:02}/{year % 100:02}"
        if c == "c":
            return self.strftime("%a %b %e %H:%M:%S %Y")
        if c == "V": return f"{date(year, month, day).isocalendar()[1]:02}"
        return "%" + c


class date(_Formats):
    def __init__(self, year, month, day):
        if not 1 <= year <= 9999:
            raise ValueError(f"year must be in 1..9999, not {year}")
        if not 1 <= month <= 12:
            raise ValueError(f"month must be in 1..12, not {month}")
        if not 1 <= day <= _in_month(year, month):
            raise ValueError(f"day {day} must be in range 1..{_in_month(year, month)} for month {month} in year {year}")
        self.year, self.month, self.day = year, month, day

    @classmethod
    def today(cls):
        return cls(*_now()[:3])

    @classmethod
    def fromordinal(cls, n):
        return cls(*_from_ordinal(n))

    @classmethod
    def fromisoformat(cls, text):
        try:
            year, month, day = text.split("-")
            if len(text) != 10:
                raise ValueError
            return cls(int(year), int(month), int(day))
        except ValueError:
            raise ValueError(f"Invalid isoformat string: {text!r}") from None

    @classmethod
    def fromtimestamp(cls, at):
        return datetime.fromtimestamp(at).date()

    def toordinal(self):
        return _ordinal(self.year, self.month, self.day)

    def weekday(self):
        return (self.toordinal() + 6) % 7

    def isoweekday(self):
        return self.weekday() + 1

    def isocalendar(self):
        thursday = date.fromordinal(date.toordinal(self) - self.weekday() + 3)
        week = (thursday.toordinal() - _ordinal(thursday.year, 1, 1)) // 7 + 1
        return thursday.year, week, self.isoweekday()

    def replace(self, year=None, month=None, day=None):
        return date(year or self.year, month or self.month, day or self.day)

    def isoformat(self):
        return f"{self.year:04}-{self.month:02}-{self.day:02}"

    def ctime(self):
        return self.strftime("%a %b %e %H:%M:%S %Y")

    def _key(self):
        return (self.year, self.month, self.day)

    def __add__(self, other):
        if not isinstance(other, timedelta):
            return NotImplemented
        return date.fromordinal(self.toordinal() + other.days)

    __radd__ = __add__

    def __sub__(self, other):
        if isinstance(other, timedelta):
            return date.fromordinal(self.toordinal() - other.days)
        if isinstance(other, date):
            return timedelta(days=self.toordinal() - other.toordinal())
        return NotImplemented

    def __eq__(self, other):
        return type(self) is type(other) and self._key() == other._key()

    def __hash__(self):
        return hash(self._key())

    def __lt__(self, other):
        return self._key() < other._key() if type(self) is type(other) else NotImplemented

    def __le__(self, other):
        return self._key() <= other._key() if type(self) is type(other) else NotImplemented

    def __str__(self):
        return self.isoformat()

    def __repr__(self):
        return f"datetime.date({self.year}, {self.month}, {self.day})"


class time(_Formats):
    def __init__(self, hour=0, minute=0, second=0, microsecond=0, tzinfo=None):
        _check_time(hour, minute, second, microsecond)
        self.hour, self.minute, self.second = hour, minute, second
        self.microsecond, self.tzinfo = microsecond, tzinfo

    @classmethod
    def fromisoformat(cls, text):
        return cls(*_read_time(text, text))

    def isoformat(self):
        text = f"{self.hour:02}:{self.minute:02}:{self.second:02}"
        return text + (f".{self.microsecond:06}" if self.microsecond else "")

    def _key(self):
        return (self.hour, self.minute, self.second, self.microsecond)

    def __eq__(self, other):
        return isinstance(other, time) and self._key() == other._key()

    def __hash__(self):
        return hash(self._key())

    def __lt__(self, other):
        return self._key() < other._key()

    def __le__(self, other):
        return self._key() <= other._key()

    def __str__(self):
        return self.isoformat()

    def __repr__(self):
        parts = [self.hour, self.minute]
        if self.second or self.microsecond:
            parts.append(self.second)
        if self.microsecond:
            parts.append(self.microsecond)
        return f"datetime.time({', '.join(map(str, parts))})"


def _check_time(hour, minute, second, microsecond):
    for name, value, most in (("hour", hour, 23), ("minute", minute, 59), ("second", second, 59),
                              ("microsecond", microsecond, 999999)):
        if not 0 <= value <= most:
            raise ValueError(f"{name} must be in 0..{most}, not {value}")


def _read_time(text, whole):
    try:
        clock, _, part = text.partition(".")
        numbers = [int(number) for number in clock.split(":")]
        if not 1 <= len(numbers) <= 3:
            raise ValueError
        numbers += [0] * (3 - len(numbers))
        return numbers + [int(part[:6].ljust(6, "0")) if part else 0]
    except ValueError:
        raise ValueError(f"Invalid isoformat string: {whole!r}") from None


class datetime(date):
    def __init__(self, year, month, day, hour=0, minute=0, second=0, microsecond=0, tzinfo=None, *, fold=0):
        super().__init__(year, month, day)
        _check_time(hour, minute, second, microsecond)
        self.hour, self.minute, self.second = hour, minute, second
        self.microsecond, self.tzinfo = microsecond, tzinfo

    @classmethod
    def now(cls, tz=None):
        parts = _now()
        here = cls(*parts[:7])
        if tz is None:
            return here
        return (here - timedelta(seconds=parts[7]) + tz.utcoffset(None)).replace(tzinfo=tz)

    @classmethod
    def today(cls):
        return cls.now()

    @classmethod
    def utcnow(cls):
        return cls.now(UTC).replace(tzinfo=None)

    @classmethod
    def fromtimestamp(cls, at, tz=None):
        offset = timedelta(seconds=_offset(at)) if tz is None else tz.utcoffset(None)
        return (cls(1970, 1, 1) + timedelta(seconds=at) + offset).replace(tzinfo=tz)

    @classmethod
    def combine(cls, day, clock, tzinfo=None):
        return cls(day.year, day.month, day.day, *clock._key(), tzinfo or clock.tzinfo)

    @classmethod
    def fromordinal(cls, n):
        return cls(*_from_ordinal(n))

    @classmethod
    def fromisoformat(cls, text):
        day = date.fromisoformat(text[:10])
        rest, zone = text[11:], None
        if rest.endswith("Z"):
            rest, zone = rest[:-1], UTC
        for sign in "+-":
            if sign in rest:
                rest, _, offset = rest.partition(sign)
                hours, _, minutes = offset.partition(":")
                away = timedelta(hours=int(hours), minutes=int(minutes or 0))
                zone = timezone(-away if sign == "-" else away)
        clock = _read_time(rest, text) if rest else (0, 0, 0, 0)
        return cls(day.year, day.month, day.day, *clock, zone)

    @classmethod
    def strptime(cls, text, format):
        return _parse(cls, text, format)

    def date(self):
        return date(self.year, self.month, self.day)

    def time(self):
        return time(self.hour, self.minute, self.second, self.microsecond)

    def _micros(self):
        days = _ordinal(self.year, self.month, self.day)
        seconds = days * 86400 + self.hour * 3600 + self.minute * 60 + self.second
        total = seconds * 1000000 + self.microsecond
        return total - self.tzinfo.utcoffset(self)._total if self.tzinfo else total

    def timestamp(self):
        away = self._micros() - _ordinal(1970, 1, 1) * 86400000000
        if self.tzinfo is None:
            away -= _offset(away / 1000000) * 1000000
        return away / 1000000

    def utcoffset(self):
        return self.tzinfo.utcoffset(self) if self.tzinfo else None

    def astimezone(self, tz=None):
        at = self.timestamp()
        return datetime.fromtimestamp(at, tz or timezone(timedelta(seconds=_offset(at))))

    def replace(self, year=None, month=None, day=None, hour=None, minute=None, second=None,
                microsecond=None, tzinfo=True):
        def pick(value, own):
            return own if value is None else value

        return datetime(
            pick(year, self.year), pick(month, self.month), pick(day, self.day),
            pick(hour, self.hour), pick(minute, self.minute), pick(second, self.second),
            pick(microsecond, self.microsecond), self.tzinfo if tzinfo is True else tzinfo,
        )

    def isoformat(self, sep="T", timespec="auto"):
        clock = f"{self.hour:02}:{self.minute:02}"
        if timespec != "minutes":
            clock += f":{self.second:02}"
            if timespec == "milliseconds":
                clock += f".{self.microsecond // 1000:03}"
            elif timespec == "microseconds" or timespec == "auto" and self.microsecond:
                clock += f".{self.microsecond:06}"
        zone = _offset_text(self.tzinfo.utcoffset(self)) if self.tzinfo else ""
        return f"{self.year:04}-{self.month:02}-{self.day:02}{sep}{clock}{zone}"

    def __add__(self, other):
        if not isinstance(other, timedelta):
            return NotImplemented
        clock = (self.hour * 3600 + self.minute * 60 + self.second) * 1000000 + self.microsecond
        days, left = divmod(clock + other._total, 86400000000)
        seconds, micro = divmod(left, 1000000)
        minutes, second = divmod(seconds, 60)
        hour, minute = divmod(minutes, 60)
        day = _from_ordinal(_ordinal(self.year, self.month, self.day) + days)
        return datetime(*day, hour, minute, second, micro, self.tzinfo)

    __radd__ = __add__

    def __sub__(self, other):
        if isinstance(other, timedelta):
            return self + -other
        if isinstance(other, datetime):
            if (self.tzinfo is None) != (other.tzinfo is None):
                raise TypeError("can't subtract offset-naive and offset-aware datetimes")
            return timedelta(microseconds=self._micros() - other._micros())
        return NotImplemented

    def _key(self):
        return self._micros()

    def __str__(self):
        return self.isoformat(" ")

    def __repr__(self):
        parts = [self.year, self.month, self.day, self.hour, self.minute]
        if self.second or self.microsecond:
            parts.append(self.second)
        if self.microsecond:
            parts.append(self.microsecond)
        zone = f", tzinfo={self.tzinfo!r}" if self.tzinfo else ""
        return f"datetime.datetime({', '.join(map(str, parts))}{zone})"


def _parse(cls, text, format):
    found = {"Y": 1900, "m": 1, "d": 1, "H": 0, "M": 0, "S": 0, "f": 0}
    widths = {"Y": 4, "m": 2, "d": 2, "H": 2, "I": 2, "M": 2, "S": 2, "f": 6, "y": 2, "j": 3}
    whole = {"T": "%H:%M:%S", "R": "%H:%M", "F": "%Y-%m-%d", "D": "%m/%d/%y"}
    for code, longer in whole.items():
        format = format.replace("%" + code, longer)
    wrong = ValueError(f"time data {text!r} does not match format {format!r}")
    after = None
    zone = None
    at = i = 0
    while i < len(format):
        c = format[i]
        i += 1
        if c.isspace():
            while at < len(text) and text[at].isspace():
                at += 1
            continue
        if c != "%":
            if text[at : at + 1] != c:
                raise wrong
            at += 1
            continue
        c = format[i]
        i += 1
        if c in widths:
            end = at
            while end < len(text) and end - at < widths[c] and text[end].isdigit():
                end += 1
            if end == at:
                raise wrong
            digits = text[at:end]
            found[c] = int(digits.ljust(6, "0") if c == "f" else digits)
            at = end
        elif c in "bBh":
            name = next((m for m in _MONTHS[1:] if text[at:].lower().startswith(m.lower())), None)
            if name is None or c != "B":
                name = next((m[:3] for m in _MONTHS[1:] if text[at:].lower().startswith(m[:3].lower())), None)
            if name is None:
                raise wrong
            found["m"] = next(n for n, m in enumerate(_MONTHS) if n and m.startswith(name))
            at += len(name)
        elif c in "aA":
            names = _WEEK if c == "A" else [name[:3] for name in _WEEK]
            name = next((n for n in names if text[at:].lower().startswith(n.lower())), None)
            if name is None:
                raise wrong
            at += len(name)
        elif c == "p":
            after = text[at : at + 2].upper()
            if after not in ("AM", "PM"):
                raise wrong
            at += 2
        elif c == "z":
            if text[at : at + 1] == "Z":
                zone, at = UTC, at + 1
            else:
                sign = -1 if text[at : at + 1] == "-" else 1
                digits = text[at + 1 : at + 6].replace(":", "")[:4]
                if len(digits) != 4 or not digits.isdigit():
                    raise wrong
                zone = timezone(sign * timedelta(hours=int(digits[:2]), minutes=int(digits[2:])))
                at += 6 if ":" in text[at : at + 6] else 5
        elif c == "%":
            at += 1
        else:
            raise ValueError(f"{c!r} is a bad directive in format {format!r}")
    if at != len(text):
        raise ValueError(f"unconverted data remains: {text[at:]}")
    if "I" in found:
        found["H"] = found["I"] % 12 + (12 if after == "PM" else 0)
    if "y" in found:
        found["Y"] = found["y"] + (2000 if found["y"] < 69 else 1900)
    return cls(found["Y"], found["m"], found["d"], found["H"], found["M"], found["S"], found["f"], zone)
