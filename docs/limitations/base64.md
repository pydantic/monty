---
description: "Which functions of Python's base64 module Monty implements, from base64 and base32 to base85 and ascii85, what is missing and which inputs they accept."
---

# `base64` module

The base64, base32, base16, base85 and ascii85 codecs plus the MIME helpers
`encodebytes`/`decodebytes` are implemented: `b64encode`, `b64decode`,
`standard_b64encode`, `standard_b64decode`, `urlsafe_b64encode`,
`urlsafe_b64decode`, `b32encode`, `b32decode`, `b32hexencode`, `b32hexdecode`,
`b16encode`, `b16decode`, `b85encode`, `b85decode`, `z85encode`, `z85decode`,
`a85encode`, `a85decode`, `encodebytes`, `decodebytes`.

## Not implemented

- `base64.encode(input, output)` and `base64.decode(input, output)`, which read and write binary file objects.
    Accessing them raises `AttributeError`.
- The `python -m base64` command line interface.

## Codec options

- `padded` is supported on the URL-safe Base64 helpers, but not on `b64encode`, `b64decode`, `b32encode`, `b32decode`, `b32hexencode` or `b32hexdecode`.
- `ignorechars` is supported on `a85decode`, but not on the Base64, Base32, Base16, Base85 or Z85 decoders.
- The `canonical` decoder option is not supported.
- `wrapcol` is supported on `a85encode`, but not on the other encoders.
- `z85encode` does not accept `pad`.

## Input types

For binary input, encoders and decoders accept only `bytes` and `bytearray`.
CPython also accepts other buffer objects, including `memoryview` and `array.array`.

## Module attributes

The attributes CPython leaks as a side effect of how `base64` is written —
`bytes_types`, and the `binascii` and `re` modules it imports — are absent and
raise `AttributeError`. They are not documented API.

## `binascii`

The Base32, Ascii85 and Base85 functions and the alphabet constants added to `binascii` in CPython 3.15 are not exposed directly.
The supported `binascii` functions do not accept the new `alphabet`, `padded`, `wrapcol`, `ignorechars` or `canonical` options.
Passing `ignorechars=` to `unhexlify()` or `a2b_hex()` raises `NotImplementedError`.

`repr()` of a `binascii.Error` or `binascii.Incomplete` uses the qualified name:
`binascii.Error('Non-hexadecimal digit found')` where CPython gives
`Error('Non-hexadecimal digit found')`. `type(exc).__name__` and
`str(type(exc))` both match CPython — see [exceptions.md](exceptions.md).
