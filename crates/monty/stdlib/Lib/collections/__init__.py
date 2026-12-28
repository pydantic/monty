'''This module implements specialized container datatypes providing
alternatives to Python's general purpose built-in containers, dict,
list, set, and tuple.

* namedtuple   factory function for creating tuple subclasses with named fields
* deque        list-like container with fast appends and pops on either end
* Counter      dict subclass for counting hashable objects
* defaultdict  dict subclass that calls a factory function to supply missing values

'''

__all__ = [
    'Counter',
    'defaultdict',
    'deque',
    'namedtuple',
]

from _collections import Counter, defaultdict, deque, namedtuple
