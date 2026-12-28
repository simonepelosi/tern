import math


class Random:
    def __init__(self, x=None, _at=None):
        if _at is None:
            self._at = _new()
            self.seed(x)
        else:
            self._at = _at
        self._gauss = None

    def seed(self, a=None, version=2):
        if isinstance(a, float):
            a = hash(a)
        _seed(self._at, a)
        self._gauss = None

    def random(self):
        return _random(self._at)

    def getrandbits(self, k):
        return _bits(self._at, k)

    def _below(self, n):
        k = n.bit_length()
        r = _bits(self._at, k)
        while r >= n:
            r = _bits(self._at, k)
        return r

    def randrange(self, start, stop=None, step=1):
        numbers = range(start) if stop is None else range(start, stop, step)
        if not numbers:
            raise ValueError(f"empty range in randrange({numbers.start}, {numbers.stop})")
        return numbers[self._below(len(numbers))]

    def randint(self, a, b):
        return self.randrange(a, b + 1)

    def choice(self, seq):
        if not len(seq):
            raise IndexError("Cannot choose from an empty sequence")
        return seq[self._below(len(seq))]

    def choices(self, population, weights=None, *, cum_weights=None, k=1):
        size = len(population)
        if weights is None and cum_weights is None:
            return [population[math.floor(_random(self._at) * (size + 0.0))] for _ in range(k)]
        if cum_weights is None:
            cum_weights, total = [], 0
            for weight in weights:
                total += weight
                cum_weights.append(total)
        if len(cum_weights) != size:
            raise ValueError("The number of weights does not match the population")
        total = cum_weights[-1] + 0.0
        if total <= 0:
            raise ValueError("Total of weights must be greater than zero")
        out = []
        for _ in range(k):
            x = _random(self._at) * total
            low, high = 0, size - 1
            while low < high:
                middle = (low + high) // 2
                if x < cum_weights[middle]:
                    high = middle
                else:
                    low = middle + 1
            out.append(population[low])
        return out

    def shuffle(self, x):
        for i in reversed(range(1, len(x))):
            j = self._below(i + 1)
            x[i], x[j] = x[j], x[i]

    def sample(self, population, k, *, counts=None):
        if counts is not None:
            population = [item for item, count in zip(population, counts) for _ in range(count)]
        if isinstance(population, (set, frozenset, dict)):
            raise TypeError("Population must be a sequence.  For dicts or sets, use sorted(d).")
        n = len(population)
        if not 0 <= k <= n:
            raise ValueError("Sample larger than population or is negative")
        result = [None] * k
        size = 21
        if k > 5:
            size += 4 ** math.ceil(math.log(k * 3) / math.log(4))
        if n <= size:
            pool = list(population)
            for i in range(k):
                j = self._below(n - i)
                result[i] = pool[j]
                pool[j] = pool[n - i - 1]
        else:
            chosen = set()
            for i in range(k):
                j = self._below(n)
                while j in chosen:
                    j = self._below(n)
                chosen.add(j)
                result[i] = population[j]
        return result

    def uniform(self, a, b):
        return a + (b - a) * _random(self._at)

    def triangular(self, low=0.0, high=1.0, mode=None):
        u = _random(self._at)
        c = 0.5 if mode is None else (mode - low) / (high - low)
        if u > c:
            u, c, low, high = 1.0 - u, 1.0 - c, high, low
        return low + (high - low) * math.sqrt(u * c)

    def gauss(self, mu=0.0, sigma=1.0):
        z, self._gauss = self._gauss, None
        if z is None:
            angle = _random(self._at) * math.tau
            radius = math.sqrt(-2.0 * math.log(1.0 - _random(self._at)))
            z = math.cos(angle) * radius
            self._gauss = math.sin(angle) * radius
        return mu + z * sigma

    def normalvariate(self, mu=0.0, sigma=1.0):
        magic = 4 * math.exp(-0.5) / math.sqrt(2.0)
        while True:
            u1 = _random(self._at)
            u2 = 1.0 - _random(self._at)
            z = magic * (u1 - 0.5) / u2
            if z * z / 4.0 <= -math.log(u2):
                return mu + z * sigma

    def lognormvariate(self, mu=0.0, sigma=1.0):
        return math.exp(self.normalvariate(mu, sigma))

    def expovariate(self, lambd=1.0):
        return -math.log(1.0 - _random(self._at)) / lambd


_own = Random(_at=0)
seed = _own.seed
random = _own.random
getrandbits = _own.getrandbits
randrange = _own.randrange
randint = _own.randint
choice = _own.choice
choices = _own.choices
shuffle = _own.shuffle
sample = _own.sample
uniform = _own.uniform
triangular = _own.triangular
gauss = _own.gauss
normalvariate = _own.normalvariate
lognormvariate = _own.lognormvariate
expovariate = _own.expovariate
