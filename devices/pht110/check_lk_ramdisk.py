"""Check the PHT110 17.0.0.100 LK mapping using a matching init_boot header."""

import argparse
import struct
from pathlib import Path


def check(vendor_boot, init_boot):
    with vendor_boot.open("rb") as stream:
        vendor = stream.read(2128)
    with init_boot.open("rb") as stream:
        generic = stream.read(1584)
    if len(vendor) != 2128 or vendor[:8] != b"VNDRBOOT" or struct.unpack_from("<I", vendor, 8)[0] != 4:
        raise ValueError("expected a v4 vendor_boot image")
    if len(generic) != 1584 or generic[:8] != b"ANDROID!" or struct.unpack_from("<I", generic, 40)[0] != 4:
        raise ValueError("expected a v4 init_boot header")
    kernel_size, generic_size = struct.unpack_from("<II", generic, 8)
    if kernel_size or not generic_size:
        raise ValueError("init_boot must carry a ramdisk and no kernel")
    vendor_size = struct.unpack_from("<I", vendor, 24)[0]
    if struct.unpack_from("<I", vendor, 2116)[0] != 1 or struct.unpack_from("<I", vendor, 2124)[0]:
        raise ValueError("expected this firmware's single ramdisk and empty vendor bootconfig")
    if not vendor_size or vendor_boot.stat().st_size < struct.unpack_from("<I", vendor, 12)[0] + vendor_size:
        raise ValueError("empty or truncated vendor ramdisk")
    reserve = 64 << 20
    mapped = vendor_size + generic_size + 2048
    print(f"{vendor_boot.name}: {vendor_size} + {generic_size} + 2048 = {mapped} / {reserve} bytes")
    if mapped > reserve:
        raise ValueError(f"LK ramdisk mapping exceeds its reservation by {mapped - reserve} bytes")
    return reserve - mapped


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("vendor_boot", type=Path)
    parser.add_argument("init_boot", type=Path)
    args = parser.parse_args()
    try:
        print(f"LK mapping headroom: {check(args.vendor_boot, args.init_boot)} bytes")
    except (OSError, ValueError) as error:
        parser.exit(1, f"{error}\n")
