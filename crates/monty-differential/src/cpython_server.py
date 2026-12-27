"""Runs programs on CPython for the differential fuzzer, each in a fork of this process.

A request on stdin is a 4-byte little-endian length and that many bytes of source; the reply on
stdout has the same framing and holds what the program printed, then a line starting with `END`
that says how it ended. Forking keeps the programs apart and saves each one the cost of starting
an interpreter and importing NumPy.
"""

import os
import select
import signal
import struct
import sys
import time
import warnings

TIMEOUT = float(sys.argv[1])
MAX_OUTPUT = 1 << 20

try:
    import numpy  # noqa: F401  loaded here so that every fork has it already
except ImportError:
    pass


def run(source: str) -> None:
    """Runs one program in the forked child, whose stdout is the pipe to the server."""
    warnings.simplefilter('ignore')
    try:
        exec(compile(source, 'main.py', 'exec'), {'__name__': '__main__'})
        end = 'OK'
    except BaseException as exc:
        end = f'EXC {type(exc).__name__}: {exc}' if str(exc) else f'EXC {type(exc).__name__}'
    try:
        sys.stdout.flush()
    except Exception:
        pass
    os.write(1, f'END {end}\n'.encode('utf-8', 'replace'))


def serve(source: str) -> bytes:
    """Forks a child to run `source` and collects its output, killing it when it takes too long."""
    reader, writer = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(reader)
        null = os.open(os.devnull, os.O_RDWR)
        os.dup2(null, 0)
        os.dup2(writer, 1)
        os.dup2(null, 2)
        try:
            run(source)
        finally:
            os._exit(0)
    os.close(writer)
    deadline = time.monotonic() + TIMEOUT
    output = b''
    while len(output) < MAX_OUTPUT and (left := deadline - time.monotonic()) > 0:
        if select.select([reader], [], [], left)[0]:
            chunk = os.read(reader, 65536)
            if not chunk:
                break
            output += chunk
    else:
        os.kill(pid, signal.SIGKILL)
        output += b'\nEND TIMEOUT\n'
    os.close(reader)
    _, status = os.waitpid(pid, 0)
    if os.WIFSIGNALED(status) and not output.endswith(b'END TIMEOUT\n'):
        output += f'\nEND CRASH signal {os.WTERMSIG(status)}\n'.encode()
    return output


def main() -> None:
    stdin, stdout = sys.stdin.buffer, sys.stdout.buffer
    while header := stdin.read(4):
        source = stdin.read(struct.unpack('<I', header)[0]).decode('utf-8')
        output = serve(source)
        stdout.write(struct.pack('<I', len(output)) + output)
        stdout.flush()


if __name__ == '__main__':
    main()
