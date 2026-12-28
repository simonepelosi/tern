def pformat(object, indent=1, width=80, depth=None, *, compact=False, sort_dicts=True):
    return _lines(object, 0, width, sort_dicts, 0)


def pprint(object, stream=None, indent=1, width=80, depth=None, *, compact=False, sort_dicts=True):
    print(pformat(object, indent, width, sort_dicts=sort_dicts), file=stream)


pp = pprint


def _lines(value, column, width, sort, after):
    whole = repr(value)
    if type(value) is dict and sort and value:
        try:
            value = dict(sorted(value.items()))
            whole = repr(value)
        except TypeError:
            pass
    if len(whole) + column + after <= width or type(value) not in (dict, list, tuple, set) or not value:
        return whole
    pad = " " * (column + 1)
    if type(value) is dict:
        opens, closes = "{", "}"
        parts = []
        for key, item in value.items():
            head = f"{key!r}: "
            parts.append(head + _lines(item, column + 1 + len(head), width, sort, 1))
    else:
        opens, closes = {list: "[]", tuple: "()", set: "{}"}[type(value)]
        parts = [_lines(item, column + 1, width, sort, 1) for item in value]
    return opens + (",\n" + pad).join(parts) + closes
