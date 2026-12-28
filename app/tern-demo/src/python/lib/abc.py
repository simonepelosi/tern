class ABC:
    pass


class ABCMeta:
    pass


def abstractmethod(function):
    function.__isabstractmethod__ = True
    return function
