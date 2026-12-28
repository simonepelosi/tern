ascii_lowercase = "abcdefghijklmnopqrstuvwxyz"
ascii_uppercase = "ABCDEFGHIJKLMNOPQRSTUVWXYZ"
ascii_letters = ascii_lowercase + ascii_uppercase
digits = "0123456789"
hexdigits = "0123456789abcdefABCDEF"
octdigits = "01234567"
punctuation = "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~"
whitespace = " \t\n\r\v\f"
printable = digits + ascii_letters + punctuation + whitespace


def capwords(s, sep=None):
    return (sep or " ").join(word.capitalize() for word in s.split(sep))


class Template:
    def __init__(self, template):
        self.template = template

    def _fill(self, names, strict):
        text, out, at = self.template, "", 0
        while at < len(text):
            if text[at] != "$":
                out += text[at]
                at += 1
                continue
            if text[at + 1 : at + 2] == "$":
                out += "$"
                at += 2
                continue
            braced = text[at + 1 : at + 2] == "{"
            start = end = at + 1 + braced
            while end < len(text) and (text[end].isalnum() or text[end] == "_"):
                end += 1
            name = text[start:end]
            stop = end + braced
            if name in names:
                out += str(names[name])
            elif strict:
                if name:
                    raise KeyError(name)
                raise ValueError("Invalid placeholder in string")
            else:
                out += text[at:stop]
            at = stop
        return out

    def substitute(self, mapping=None, /, **names):
        return self._fill({**(mapping or {}), **names}, True)

    def safe_substitute(self, mapping=None, /, **names):
        return self._fill({**(mapping or {}), **names}, False)
