"""Small charts for notebooks: line, bar, scatter, hist and pie.

Each function returns a Figure, which a notebook shows as a picture. Figures
of the same axes add up: plot.line(x, y) + plot.scatter(x, z).
"""

import math

_COLORS = ["#4f7cff", "#f2994a", "#27ae60", "#eb5757", "#9b51e0", "#2d9cdb", "#d9a400", "#8a8f98"]
_WIDTH, _HEIGHT = 560, 320
_LEFT, _RIGHT, _TOP, _BOTTOM = 54, 16, 18, 40


def _escape(value):
    return str(value).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def _number(value):
    if value == 0:
        return "0"
    if abs(value) >= 1000000:
        return f"{value / 1000000:g}M"
    if abs(value) >= 10000:
        return f"{value / 1000:g}k"
    return f"{value:.6g}"


def _ticks(low, high, most=6):
    span = (high - low) or 1
    step = 10 ** math.floor(math.log10(span / most))
    for scale in (1, 2, 5, 10):
        if span / (step * scale) <= most:
            step *= scale
            break
    first = math.ceil(low / step - 1e-9)
    last = math.floor(high / step + 1e-9)
    return [round(at * step, 10) for at in range(first, last + 1)]


class Figure:
    def __init__(self, kind, layers, title="", xlabel="", ylabel="", names=None):
        self.kind = kind
        self.layers = layers
        self.title = title
        self.xlabel = xlabel
        self.ylabel = ylabel
        self.names = names

    def __add__(self, other):
        if "pie" in (self.kind, other.kind):
            raise ValueError("a pie cannot be added to another chart")
        return Figure(
            self.kind, self.layers + other.layers, self.title or other.title,
            self.xlabel or other.xlabel, self.ylabel or other.ylabel, self.names or other.names,
        )

    def __repr__(self):
        points = sum(len(layer["y"]) for layer in self.layers)
        return f"<plot.Figure: {self.kind}, {points} points>"

    def _text(self, x, y, value, anchor="middle", size=11, color="#80858f", extra=""):
        return (
            f'<text x="{x:.1f}" y="{y:.1f}" text-anchor="{anchor}" font-size="{size}" '
            f'fill="{color}"{extra}>{_escape(value)}</text>'
        )

    def _repr_svg_(self):
        top = _TOP + (22 if self.title else 0)
        legend = [layer["label"] for layer in self.layers if layer["label"]]
        if legend and self.kind != "pie":
            top += 18
        body = self._pie(top) if self.kind == "pie" else self._axes(top)
        if self.title:
            body.append(self._text(_WIDTH / 2, 22, self.title, size=14, color="#5b606b", extra=' font-weight="600"'))
        if legend and self.kind != "pie":
            x = _LEFT
            for at, layer in enumerate(self.layers):
                if layer["label"]:
                    color = _COLORS[at % len(_COLORS)]
                    body.append(f'<rect x="{x}" y="{top - 17}" width="9" height="9" rx="2" fill="{color}"/>')
                    body.append(self._text(x + 14, top - 9, layer["label"], "start"))
                    x += 26 + 7 * len(str(layer["label"]))
        return (
            f'<svg xmlns="http://www.w3.org/2000/svg" width="{_WIDTH}" height="{_HEIGHT}" '
            f'viewBox="0 0 {_WIDTH} {_HEIGHT}" font-family="system-ui, sans-serif">' + "".join(body) + "</svg>"
        )

    def save(self, path):
        with open(path, "w") as file:
            file.write(self._repr_svg_())

    def _axes(self, top):
        bars = [layer for layer in self.layers if layer["kind"] == "bar"]
        xs = [x for layer in self.layers for x in layer["x"]]
        ys = [y for layer in self.layers for y in layer["y"]]
        if not ys:
            return [self._text(_WIDTH / 2, _HEIGHT / 2, "No data")]
        low, high = min(ys), max(ys)
        if bars:
            low, high = min(low, 0), max(high, 0)
        if low == high:
            low, high = low - 1, high + 1
        margin = (high - low) * 0.06
        high += margin
        if not (bars and low == 0):
            low -= margin
        left, right = min(xs), max(xs)
        if bars:
            left, right = left - 0.5, right + 0.5
        elif left == right:
            left, right = left - 1, right + 1
        bottom = _HEIGHT - _BOTTOM

        def px(x):
            return _LEFT + (x - left) / (right - left) * (_WIDTH - _LEFT - _RIGHT)

        def py(y):
            return bottom - (y - low) / (high - low) * (bottom - top)

        out = []
        for tick in _ticks(low, high):
            y = py(tick)
            out.append(
                f'<line x1="{_LEFT}" x2="{_WIDTH - _RIGHT}" y1="{y:.1f}" y2="{y:.1f}" '
                'stroke="#80858f" stroke-opacity="0.22"/>'
            )
            out.append(self._text(_LEFT - 8, y + 4, _number(tick), "end"))
        if self.names:
            room = max(1, math.ceil(len(self.names) * 7 * max(len(str(n)) for n in self.names) / (_WIDTH - _LEFT)))
            for at in range(0, len(self.names), room):
                out.append(self._text(px(at), bottom + 17, self.names[at]))
        else:
            for tick in _ticks(left, right, 8):
                out.append(self._text(px(tick), bottom + 17, _number(tick)))
        if self.xlabel:
            out.append(self._text((_LEFT + _WIDTH - _RIGHT) / 2, _HEIGHT - 6, self.xlabel))
        if self.ylabel:
            middle = (top + bottom) / 2
            out.append(self._text(13, middle, self.ylabel, extra=f' transform="rotate(-90 13 {middle:.1f})"'))
        for at, layer in enumerate(self.layers):
            color = _COLORS[at % len(_COLORS)]
            points = [(px(x), py(y)) for x, y in zip(layer["x"], layer["y"])]
            if layer["kind"] == "bar":
                place = bars.index(layer)
                slot = (px(1) - px(0)) * layer["width"]
                width = slot / len(bars)
                for x, y in points:
                    zero = py(0)
                    out.append(
                        f'<rect x="{x - slot / 2 + place * width:.1f}" y="{min(y, zero):.1f}" '
                        f'width="{max(width - 1, 1):.1f}" height="{abs(zero - y):.1f}" rx="2" fill="{color}"/>'
                    )
            elif layer["kind"] == "line":
                path = " ".join(f"{x:.1f},{y:.1f}" for x, y in points)
                out.append(
                    f'<polyline points="{path}" fill="none" stroke="{color}" stroke-width="2" '
                    'stroke-linejoin="round" stroke-linecap="round"/>'
                )
            else:
                for x, y in points:
                    out.append(f'<circle cx="{x:.1f}" cy="{y:.1f}" r="3.5" fill="{color}" fill-opacity="0.8"/>')
        return out

    def _pie(self, top):
        values = self.layers[0]["y"]
        total = sum(values)
        if total <= 0 or min(values) < 0:
            raise ValueError("a pie needs values of zero or more")
        radius = (_HEIGHT - top - 16) / 2
        cx, cy = _WIDTH * 0.34, top + radius
        out, angle = [], -math.pi / 2
        for at, value in enumerate(values):
            color = _COLORS[at % len(_COLORS)]
            part = value / total
            after = angle + part * math.tau
            if part > 0.9999:
                out.append(f'<circle cx="{cx:.1f}" cy="{cy:.1f}" r="{radius:.1f}" fill="{color}"/>')
            elif part:
                x1, y1 = cx + radius * math.cos(angle), cy + radius * math.sin(angle)
                x2, y2 = cx + radius * math.cos(after), cy + radius * math.sin(after)
                out.append(
                    f'<path d="M{cx:.1f} {cy:.1f}L{x1:.1f} {y1:.1f}A{radius:.1f} {radius:.1f} 0 '
                    f'{int(part > 0.5)} 1 {x2:.1f} {y2:.1f}Z" fill="{color}"/>'
                )
            angle = after
            y = top + 14 + at * 20
            out.append(f'<rect x="{_WIDTH * 0.62:.1f}" y="{y - 9}" width="10" height="10" rx="2" fill="{color}"/>')
            name = self.names[at] if self.names else _number(value)
            out.append(self._text(_WIDTH * 0.62 + 16, y, f"{name}  {part:.0%}", "start", 12))
        return out


def _layer(kind, x, y, label, width=0.8):
    x, y = list(x), list(y)
    if len(x) != len(y):
        raise ValueError(f"x and y must have the same length, not {len(x)} and {len(y)}")
    names = None
    if x and not all(isinstance(value, (int, float)) for value in x) or kind == "bar":
        names, x = x, list(range(len(x)))
    return {"kind": kind, "x": x, "y": y, "label": label, "width": width}, names


def _figure(kind, x, y, label, title, xlabel, ylabel, width=0.8):
    if isinstance(x, dict):
        x, y = x.keys(), x.values()
    elif y is None:
        x = list(x)
        x, y = range(len(x)), x
    layer, names = _layer(kind, x, y, label, width)
    return Figure(kind, [layer], title, xlabel, ylabel, names)


def line(x, y=None, label="", title="", xlabel="", ylabel=""):
    return _figure("line", x, y, label, title, xlabel, ylabel)


def scatter(x, y=None, label="", title="", xlabel="", ylabel=""):
    return _figure("scatter", x, y, label, title, xlabel, ylabel)


def bar(x, y=None, label="", title="", xlabel="", ylabel=""):
    return _figure("bar", x, y, label, title, xlabel, ylabel)


def hist(values, bins=10, title="", xlabel="", ylabel="count"):
    values = list(values)
    if not values:
        raise ValueError("hist() needs values")
    low, high = min(values), max(values)
    step = (high - low) / bins or 1
    counts = [0] * bins
    for value in values:
        counts[min(int((value - low) / step), bins - 1)] += 1
    names = [_number(round(low + step * at, 3)) for at in range(bins)]
    return _figure("bar", names, counts, "", title, xlabel, ylabel, 1.0)


def pie(values, labels=None, title=""):
    if isinstance(values, dict):
        labels, values = list(values.keys()), values.values()
    layer, _ = _layer("pie", range(len(list(values))), values, "")
    return Figure("pie", [layer], title, names=list(labels) if labels else None)
