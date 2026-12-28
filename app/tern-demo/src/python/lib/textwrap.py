def wrap(text, width=70, initial_indent="", subsequent_indent="", **options):
    lines, line, room = [], initial_indent, False
    for word in text.split():
        if room and len(line) + 1 + len(word) > width:
            lines.append(line)
            line, room = subsequent_indent, False
        while not room and len(line) + len(word) > width and width > len(line):
            cut = width - len(line)
            lines.append(line + word[:cut])
            line, word = subsequent_indent, word[cut:]
        if word:
            line += (" " if room else "") + word
            room = True
    if room:
        lines.append(line)
    return lines


def fill(text, width=70, **options):
    return "\n".join(wrap(text, width, **options))


def shorten(text, width, placeholder=" [...]", **options):
    words = text.split()
    whole = " ".join(words)
    if len(whole) <= width:
        return whole
    while words and len(" ".join(words)) + len(placeholder) > width:
        words.pop()
    return (" ".join(words) + placeholder).strip()


def dedent(text):
    lines = text.split("\n")
    margins = [line[: len(line) - len(line.lstrip())] for line in lines if line.strip()]
    margin = min(margins, key=len, default="")
    while margin and not all(each.startswith(margin) for each in margins):
        margin = margin[:-1]
    return "\n".join(line[len(margin) :] if line.strip() else "" for line in lines)


def indent(text, prefix, predicate=None):
    keep = predicate or (lambda line: line.strip())
    return "".join(prefix + line if keep(line) else line for line in text.splitlines(True))
