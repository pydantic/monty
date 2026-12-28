# /// monty
# [bench]
# limits = true
# ///
# Sieve of Eratosthenes with one flag per integer. Clear multiples with strided
# slice assignment and count the surviving flags, also with time limits enabled.

from math import isqrt


def count_primes(limit):
    flags = bytearray(b'\x01') * (limit + 1)
    flags[:2] = b'\x00\x00'
    for p in range(2, isqrt(limit) + 1):
        if flags[p]:
            start = p * p
            flags[start::p] = b'\x00' * ((limit - start) // p + 1)
    return flags.count(1)


prime_count = count_primes(1_000_000)
assert prime_count == 78_498
