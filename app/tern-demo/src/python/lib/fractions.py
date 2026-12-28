import math


class Fraction:
    def __init__(self, numerator=0, denominator=None):
        if denominator is None:
            if isinstance(numerator, Fraction):
                numerator, denominator = numerator.numerator, numerator.denominator
            elif isinstance(numerator, float):
                numerator, denominator = numerator.as_integer_ratio()
            elif isinstance(numerator, str):
                text = numerator.strip()
                if "/" in text:
                    above, below = text.split("/")
                    numerator, denominator = int(above), int(below)
                elif "." in text:
                    whole, part = text.split(".")
                    numerator, denominator = int(whole + part), 10 ** len(part)
                else:
                    numerator, denominator = int(text), 1
            else:
                denominator = 1
        if denominator == 0:
            raise ZeroDivisionError(f"Fraction({numerator}, 0)")
        shared = math.gcd(numerator, denominator)
        if denominator < 0:
            shared = -shared
        self.numerator = numerator // shared
        self.denominator = denominator // shared

    def _with(self, other, make):
        if isinstance(other, float):
            return NotImplemented
        if not isinstance(other, Fraction):
            if not isinstance(other, int):
                return NotImplemented
            other = Fraction(other)
        return make(self.numerator, self.denominator, other.numerator, other.denominator)

    def __add__(self, other):
        if isinstance(other, float):
            return float(self) + other
        return self._with(other, lambda a, b, c, d: Fraction(a * d + c * b, b * d))

    __radd__ = __add__

    def __sub__(self, other):
        if isinstance(other, float):
            return float(self) - other
        return self._with(other, lambda a, b, c, d: Fraction(a * d - c * b, b * d))

    def __rsub__(self, other):
        return -self + other

    def __mul__(self, other):
        if isinstance(other, float):
            return float(self) * other
        return self._with(other, lambda a, b, c, d: Fraction(a * c, b * d))

    __rmul__ = __mul__

    def __truediv__(self, other):
        if isinstance(other, float):
            return float(self) / other
        return self._with(other, lambda a, b, c, d: Fraction(a * d, b * c))

    def __rtruediv__(self, other):
        if isinstance(other, float):
            return other / float(self)
        return Fraction(other) / self

    def __floordiv__(self, other):
        return self._with(other, lambda a, b, c, d: (a * d) // (b * c))

    def __mod__(self, other):
        return self - other * (self // other)

    def __pow__(self, power):
        if isinstance(power, int):
            if power >= 0:
                return Fraction(self.numerator**power, self.denominator**power)
            return Fraction(self.denominator**-power, self.numerator**-power)
        return float(self) ** float(power)

    def __neg__(self):
        return Fraction(-self.numerator, self.denominator)

    def __abs__(self):
        return Fraction(abs(self.numerator), self.denominator)

    def __float__(self):
        return self.numerator / self.denominator

    def __int__(self):
        return self.__trunc__()

    def __trunc__(self):
        whole = abs(self.numerator) // self.denominator
        return -whole if self.numerator < 0 else whole

    def __floor__(self):
        return self.numerator // self.denominator

    def __ceil__(self):
        return -(-self.numerator // self.denominator)

    def __round__(self, digits=None):
        if digits is None:
            whole, rest = divmod(self.numerator, self.denominator)
            twice = rest * 2
            return whole + (twice > self.denominator or (twice == self.denominator and whole % 2 == 1))
        scale = 10**digits
        return Fraction(round(self * scale), scale)

    def __bool__(self):
        return self.numerator != 0

    def __eq__(self, other):
        if isinstance(other, float):
            return float(self) == other
        return self._with(other, lambda a, b, c, d: a == c and b == d)

    def __hash__(self):
        if self.denominator == 1:
            return hash(self.numerator)
        return hash((self.numerator, self.denominator))

    def __lt__(self, other):
        if isinstance(other, float):
            return float(self) < other
        return self._with(other, lambda a, b, c, d: a * d < c * b)

    def __le__(self, other):
        return self == other or self < other

    def __gt__(self, other):
        return not self <= other

    def __ge__(self, other):
        return not self < other

    def limit_denominator(self, limit=1000000):
        if self.denominator <= limit:
            return Fraction(self)
        p0, q0, p1, q1 = 0, 1, 1, 0
        n, d = self.numerator, self.denominator
        while True:
            a = n // d
            q2 = q0 + a * q1
            if q2 > limit:
                break
            p0, q0, p1, q1 = p1, q1, p0 + a * p1, q2
            n, d = d, n - a * d
        k = (limit - q0) // q1
        near, far = Fraction(p0 + k * p1, q0 + k * q1), Fraction(p1, q1)
        return far if abs(far - self) <= abs(near - self) else near

    def as_integer_ratio(self):
        return self.numerator, self.denominator

    def __str__(self):
        if self.denominator == 1:
            return str(self.numerator)
        return f"{self.numerator}/{self.denominator}"

    def __repr__(self):
        return f"Fraction({self.numerator}, {self.denominator})"
