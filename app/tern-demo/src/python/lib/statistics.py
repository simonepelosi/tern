import math


class StatisticsError(ValueError):
    pass


def _data(data, least, what):
    data = list(data)
    if len(data) < least:
        points = "one data point" if least == 1 else "two data points"
        raise StatisticsError(f"{what} requires at least {points}")
    return data


def _exact(value):
    return int(value) if isinstance(value, float) and value.is_integer() else value


def mean(data):
    data = _data(data, 1, "mean")
    total = math.fsum(data) if any(isinstance(x, float) for x in data) else sum(data)
    out = total / len(data)
    if all(isinstance(x, int) for x in data):
        return _exact(out)
    return out


def fmean(data, weights=None):
    data = _data(data, 1, "fmean")
    if weights is None:
        return math.fsum(data) / len(data)
    weights = list(weights)
    return math.fsum(x * w for x, w in zip(data, weights)) / math.fsum(weights)


def geometric_mean(data):
    data = _data(data, 1, "geometric mean")
    return math.exp(math.fsum(math.log(x) for x in data) / len(data))


def harmonic_mean(data):
    data = _data(data, 1, "harmonic_mean")
    return len(data) / math.fsum(1 / x for x in data)


def median(data):
    data = sorted(data)
    n = len(data)
    if n == 0:
        raise StatisticsError("no median for empty data")
    if n % 2:
        return data[n // 2]
    return (data[n // 2 - 1] + data[n // 2]) / 2


def median_low(data):
    data = sorted(_data(data, 1, "median"))
    return data[(len(data) - 1) // 2]


def median_high(data):
    data = sorted(_data(data, 1, "median"))
    return data[len(data) // 2]


def multimode(data):
    counts = {}
    for item in data:
        counts[item] = counts.get(item, 0) + 1
    most = max(counts.values(), default=0)
    return [item for item, count in counts.items() if count == most]


def mode(data):
    found = multimode(data)
    if not found:
        raise StatisticsError("no mode for empty data")
    return found[0]


def _squares(data, center=None):
    center = math.fsum(data) / len(data) if center is None else center
    return math.fsum((x - center) ** 2 for x in data)


def variance(data, xbar=None):
    data = _data(data, 2, "variance")
    out = _squares(data, xbar) / (len(data) - 1)
    return _exact(out) if all(isinstance(x, int) for x in data) else out


def pvariance(data, mu=None):
    data = _data(data, 1, "pvariance")
    out = _squares(data, mu) / len(data)
    return _exact(out) if all(isinstance(x, int) for x in data) else out


def stdev(data, xbar=None):
    return math.sqrt(variance(_data(data, 2, "stdev"), xbar))


def pstdev(data, mu=None):
    return math.sqrt(pvariance(_data(data, 1, "pstdev"), mu))


def quantiles(data, *, n=4, method="exclusive"):
    data = sorted(_data(data, 2, "quantiles"))
    size = len(data)
    out = []
    for i in range(1, n):
        if method == "inclusive":
            j, delta = divmod(i * (size - 1), n)
            out.append((data[j] * (n - delta) + data[j + 1] * delta) / n)
        else:
            j = min(max(i * (size + 1) // n, 1), size - 1)
            delta = i * (size + 1) - j * n
            out.append((data[j - 1] * (n - delta) + data[j] * delta) / n)
    return out


def covariance(x, y):
    x, y = list(x), list(y)
    if len(x) != len(y) or len(x) < 2:
        raise StatisticsError("covariance requires two inputs of the same length, two points at least")
    mx, my = fmean(x), fmean(y)
    return math.fsum((a - mx) * (b - my) for a, b in zip(x, y)) / (len(x) - 1)


def correlation(x, y):
    x, y = list(x), list(y)
    try:
        return covariance(x, y) / (stdev(x) * stdev(y))
    except ZeroDivisionError:
        raise StatisticsError("at least one of the inputs is constant") from None


class LinearRegression(tuple):
    slope = property(lambda self: self[0])
    intercept = property(lambda self: self[1])

    def __repr__(self):
        return f"LinearRegression(slope={self[0]!r}, intercept={self[1]!r})"


def linear_regression(x, y):
    x, y = list(x), list(y)
    slope = covariance(x, y) / variance(x)
    return LinearRegression((slope, fmean(y) - slope * fmean(x)))


class NormalDist:
    def __init__(self, mu=0.0, sigma=1.0):
        if sigma < 0:
            raise StatisticsError("sigma must be non-negative")
        self.mean = float(mu)
        self.stdev = float(sigma)

    @classmethod
    def from_samples(cls, data):
        data = list(data)
        return cls(fmean(data), stdev(data))

    def pdf(self, x):
        z = (x - self.mean) / self.stdev
        return math.exp(z * z / -2.0) / (self.stdev * math.sqrt(math.tau))

    def __repr__(self):
        return f"NormalDist(mu={self.mean!r}, sigma={self.stdev!r})"
