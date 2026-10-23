"""Writes picture.png: a large red circle and a small blue square on white, 800x600.

Synthetic on purpose (no real photo), deterministic, standard library only:
`python3 usecases/read-screen/fixtures/make-picture.py`.
"""

import struct
import zlib
from pathlib import Path

W, H = 800, 600


def pixel(x: int, y: int) -> bytes:
    if (x - 330) ** 2 + (y - 300) ** 2 <= 190**2:
        return b"\xd6\x1f\x26"  # red circle
    if 580 <= x <= 720 and 360 <= y <= 500:
        return b"\x1f\x4e\xd6"  # blue square
    return b"\xff\xff\xff"


def chunk(kind: bytes, data: bytes) -> bytes:
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))


rows = b"".join(b"\x00" + b"".join(pixel(x, y) for x in range(W)) for y in range(H))
png = (
    b"\x89PNG\r\n\x1a\n"
    + chunk(b"IHDR", struct.pack(">IIBBBBB", W, H, 8, 2, 0, 0, 0))
    + chunk(b"IDAT", zlib.compress(rows, 9))
    + chunk(b"IEND", b"")
)
Path(__file__).with_name("picture.png").write_bytes(png)
