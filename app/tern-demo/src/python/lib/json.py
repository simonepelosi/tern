class JSONDecodeError(ValueError):
    pass


def loads(s, **options):
    try:
        return _loads(s)
    except ValueError as error:
        message = str(error)
    raise JSONDecodeError(message)


def load(fp, **options):
    return loads(fp.read())


def dump(obj, fp, **options):
    fp.write(dumps(obj, **options))
