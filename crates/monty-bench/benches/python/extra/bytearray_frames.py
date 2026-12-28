# Reassemble length-prefixed messages from 1 KiB reads. The first read ends
# between the two length bytes of a message that spans several more reads.


def read_frames(chunks):
    pending = bytearray()
    frames = []
    for chunk in chunks:
        pending.extend(chunk)
        pos = 0
        while len(pending) - pos >= 2:
            size = int.from_bytes(pending[pos : pos + 2], 'big')
            end = pos + 2 + size
            if end > len(pending):
                break
            frames.append(pending[pos + 2 : end])
            pos = end
        if pos:
            pending[:pos] = b''
    assert not pending
    return frames


messages = [b'ping', b'x' * 1015, bytes(range(256)) * 16, b'']
wire = b''.join(len(msg).to_bytes(2, 'big') + msg for msg in messages)
reads = [wire[i : i + 1024] for i in range(0, len(wire), 1024)]
frames = read_frames(reads * 64)
assert frames == messages * 64
