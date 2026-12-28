def count(start=0, step=1):
    while True:
        yield start
        start += step


def cycle(iterable):
    kept = []
    for item in iterable:
        yield item
        kept.append(item)
    while kept:
        yield from kept


def repeat(object, times=None):
    if times is None:
        while True:
            yield object
    for _ in range(times):
        yield object


def accumulate(iterable, func=None, *, initial=None):
    total = initial
    begun = initial is not None
    if begun:
        yield total
    for item in iterable:
        if begun:
            total = total + item if func is None else func(total, item)
        else:
            total, begun = item, True
        yield total


class chain:
    def __init__(self, *iterables):
        self._items = self._run(iterables)

    @staticmethod
    def _run(iterables):
        for each in iterables:
            yield from each

    @classmethod
    def from_iterable(cls, iterables):
        made = cls()
        made._items = cls._run(iterables)
        return made

    def __iter__(self):
        return self

    def __next__(self):
        return next(self._items)


def compress(data, selectors):
    return (item for item, keep in zip(data, selectors) if keep)


def dropwhile(predicate, iterable):
    items = iter(iterable)
    for item in items:
        if not predicate(item):
            yield item
            break
    yield from items


def takewhile(predicate, iterable):
    for item in iterable:
        if not predicate(item):
            break
        yield item


def filterfalse(predicate, iterable):
    for item in iterable:
        if not (bool(item) if predicate is None else predicate(item)):
            yield item


def groupby(iterable, key=None):
    group, current, begun = [], None, False
    for item in iterable:
        value = item if key is None else key(item)
        if begun and value == current:
            group.append(item)
        else:
            if begun:
                yield current, iter(group)
            group, current, begun = [item], value, True
    if begun:
        yield current, iter(group)


def islice(iterable, *args):
    parts = slice(*args)
    at, stop, step = parts.start or 0, parts.stop, parts.step or 1
    if at < 0 or (stop is not None and stop < 0) or step < 1:
        raise ValueError("Indices for islice() must be None or an integer: 0 <= x <= sys.maxsize.")
    if stop is not None and at >= stop:
        return
    for index, item in enumerate(iterable):
        if index == at:
            yield item
            at += step
        if stop is not None and index + 1 >= stop:
            return


def pairwise(iterable):
    items = iter(iterable)
    last = next(items, None)
    for item in items:
        yield last, item
        last = item


def batched(iterable, n, *, strict=False):
    if n < 1:
        raise ValueError("n must be at least one")
    items = iter(iterable)
    while batch := tuple(islice(items, n)):
        if strict and len(batch) != n:
            raise ValueError("batched(): incomplete batch")
        yield batch


def starmap(function, iterable):
    for args in iterable:
        yield function(*args)


def tee(iterable, n=2):
    items = iter(iterable)
    queues = [[] for _ in range(n)]

    def each(own):
        while True:
            if not own:
                try:
                    item = next(items)
                except StopIteration:
                    return
                for queue in queues:
                    queue.append(item)
            yield own.pop(0)

    return tuple(each(queue) for queue in queues)


def zip_longest(*iterables, fillvalue=None):
    iterators = [iter(each) for each in iterables]
    left = len(iterators)
    while left:
        row = []
        for at, items in enumerate(iterators):
            if items is None:
                row.append(fillvalue)
                continue
            try:
                row.append(next(items))
            except StopIteration:
                iterators[at] = None
                left -= 1
                row.append(fillvalue)
        if left:
            yield tuple(row)


def product(*iterables, repeat=1):
    pools = [tuple(each) for each in iterables] * repeat

    def walk(at, row):
        if at == len(pools):
            yield row
            return
        for item in pools[at]:
            yield from walk(at + 1, row + (item,))

    return walk(0, ())


def permutations(iterable, r=None):
    pool = tuple(iterable)
    n = len(pool)
    r = n if r is None else r
    if r > n:
        return
    indices = list(range(n))
    cycles = list(range(n, n - r, -1))
    yield tuple(pool[i] for i in indices[:r])
    while n:
        for i in reversed(range(r)):
            cycles[i] -= 1
            if cycles[i] == 0:
                indices[i:] = indices[i + 1 :] + indices[i : i + 1]
                cycles[i] = n - i
            else:
                j = cycles[i]
                indices[i], indices[-j] = indices[-j], indices[i]
                yield tuple(pool[i] for i in indices[:r])
                break
        else:
            return


def combinations(iterable, r):
    pool = tuple(iterable)
    n = len(pool)
    if r > n:
        return
    indices = list(range(r))
    yield tuple(pool[i] for i in indices)
    while True:
        for i in reversed(range(r)):
            if indices[i] != i + n - r:
                break
        else:
            return
        indices[i] += 1
        for j in range(i + 1, r):
            indices[j] = indices[j - 1] + 1
        yield tuple(pool[i] for i in indices)


def combinations_with_replacement(iterable, r):
    pool = tuple(iterable)
    n = len(pool)
    if not n and r:
        return
    indices = [0] * r
    yield tuple(pool[i] for i in indices)
    while True:
        for i in reversed(range(r)):
            if indices[i] != n - 1:
                break
        else:
            return
        indices[i:] = [indices[i] + 1] * (r - i)
        yield tuple(pool[i] for i in indices)
