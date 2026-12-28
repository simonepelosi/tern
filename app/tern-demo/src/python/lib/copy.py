def copy(x):
    if isinstance(x, list):
        return x[:] if type(x) is list else type(x)(x)
    if isinstance(x, (dict, set)):
        return x.copy()
    hook = getattr(x, "__copy__", None)
    if hook is not None:
        return hook()
    if _plain(x):
        return x
    made = object.__new__(type(x))
    for name, value in vars(x).items():
        object.__setattr__(made, name, value)
    return made


def _plain(x):
    return (
        x is None
        or isinstance(x, (int, float, str, bytes, tuple, range, frozenset, type))
        or not hasattr(x, "__dict__")
    )


def deepcopy(x, memo=None):
    memo = {} if memo is None else memo
    if id(x) in memo:
        return memo[id(x)]
    if type(x) is list:
        made = memo[id(x)] = []
        made.extend(deepcopy(item, memo) for item in x)
        return made
    if type(x) is dict:
        made = memo[id(x)] = {}
        for key, value in x.items():
            made[deepcopy(key, memo)] = deepcopy(value, memo)
        return made
    if type(x) is set:
        return {deepcopy(item, memo) for item in x}
    if type(x) is tuple:
        return tuple(deepcopy(item, memo) for item in x)
    hook = getattr(x, "__deepcopy__", None)
    if hook is not None:
        return hook(memo)
    if isinstance(x, (dict, list, set)):
        made = memo[id(x)] = copy(x)
        if isinstance(x, dict):
            for key in made:
                made[key] = deepcopy(made[key], memo)
        return made
    if _plain(x):
        return x
    made = memo[id(x)] = object.__new__(type(x))
    for name, value in vars(x).items():
        object.__setattr__(made, name, deepcopy(value, memo))
    return made
