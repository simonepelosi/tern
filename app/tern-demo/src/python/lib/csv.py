QUOTE_MINIMAL = 0
QUOTE_ALL = 1


class Error(Exception):
    pass


def reader(lines, delimiter=",", quotechar='"', **options):
    row, field, quoted, open_, blank = [], "", False, False, True
    for line in lines:
        at, size = 0, len(line)
        while at < size:
            c = line[at]
            if open_:
                if c == quotechar:
                    if at + 1 < size and line[at + 1] == quotechar:
                        field += c
                        at += 1
                    else:
                        open_ = False
                else:
                    field += c
            elif c == quotechar and not field:
                open_ = quoted = True
                blank = False
            elif c == delimiter:
                row.append(field)
                field, quoted, blank = "", False, False
            elif c in "\r\n":
                pass
            else:
                # The rest of a plain field at once.
                ends = [e for e in (line.find(delimiter, at), line.find("\n", at)) if e >= 0]
                end = min(ends, default=size)
                field += line[at:end].rstrip("\r")
                blank = False
                at = end
                continue
            at += 1
        if open_:
            continue
        if not blank:
            row.append(field)
        yield row
        row, field, quoted, blank = [], "", False, True


class DictReader:
    def __init__(self, lines, fieldnames=None, restkey=None, restval=None, **options):
        self._rows = reader(lines, **options)
        self._names = fieldnames
        self.restkey = restkey
        self.restval = restval

    @property
    def fieldnames(self):
        if self._names is None:
            self._names = next(self._rows, [])
        return self._names

    def __iter__(self):
        return self

    def __next__(self):
        names = self.fieldnames
        row = next(self._rows)
        while not row:
            row = next(self._rows)
        out = dict(zip(names, row))
        if len(row) > len(names):
            out[self.restkey] = row[len(names) :]
        for name in names[len(row) :]:
            out[name] = self.restval
        return out


class writer:
    def __init__(self, file, delimiter=",", quotechar='"', lineterminator="\r\n", quoting=0, **options):
        self._file = file
        self._delimiter = delimiter
        self._quote = quotechar
        self._end = lineterminator
        self._all = quoting == QUOTE_ALL

    def _field(self, value):
        text = "" if value is None else str(value)
        special = (self._delimiter, self._quote, "\n", "\r")
        if self._all or any(c in text for c in special):
            text = self._quote + text.replace(self._quote, self._quote * 2) + self._quote
        return text

    def writerow(self, row):
        self._file.write(self._delimiter.join(self._field(value) for value in row) + self._end)

    def writerows(self, rows):
        for row in rows:
            self.writerow(row)


class DictWriter:
    def __init__(self, file, fieldnames, restval="", extrasaction="raise", **options):
        self.fieldnames = list(fieldnames)
        self.restval = restval
        self._strict = extrasaction == "raise"
        self._writer = writer(file, **options)

    def writeheader(self):
        self._writer.writerow(self.fieldnames)

    def writerow(self, row):
        extra = [name for name in row if name not in self.fieldnames]
        if extra and self._strict:
            raise ValueError(f"dict contains fields not in fieldnames: {', '.join(map(repr, extra))}")
        self._writer.writerow([row.get(name, self.restval) for name in self.fieldnames])

    def writerows(self, rows):
        for row in rows:
            self.writerow(row)
