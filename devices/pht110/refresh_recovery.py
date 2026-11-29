"""Rebuild a PHT110 vendor_boot recovery image with the recovery WLAN module and current Skyward binary."""

import argparse
import hashlib
import json
import struct
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

import lz4.block

from check_lk_ramdisk import check


CONFIG = "skyward/device.toml"
RECOVERY = "system/bin/recovery"
LOAD_RECOVERY = "lib/modules/modules.load.recovery"
MODULE = "lib/modules/pht110_recovery_mt6639.ko"
MAGIC = bytes.fromhex("02214c18")
BLOCK = 8 << 20


def require(ok, message):
    if not ok:
        raise ValueError(message)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def align(value, unit):
    return (value + unit - 1) // unit * unit


def unpack(frame):
    require(frame.startswith(MAGIC), "expected legacy LZ4")
    archive = bytearray()
    pos = len(MAGIC)
    while pos < len(frame):
        size, = struct.unpack_from("<I", frame, pos)
        pos += 4
        require(0 < size <= BLOCK and pos + size <= len(frame), "invalid LZ4 block")
        archive.extend(lz4.block.decompress(frame[pos:pos+size], uncompressed_size=BLOCK))
        pos += size
    return archive


def cpio_entry(ino, mode, name, data):
    raw_name = name.encode("utf-8") + b"\x00"
    hdr = (
        f"070701{ino:08x}{mode:08x}{0:08x}{0:08x}{1:08x}{0:08x}"
        f"{len(data):08x}{0:08x}{0:08x}{0:08x}{0:08x}{len(raw_name):08x}{0:08x}"
    ).encode("ascii")
    out = bytearray(hdr) + raw_name
    out.extend(bytes(-len(out) % 4))
    out.extend(data)
    out.extend(bytes(-len(out) % 4))
    return out


def patch_board_config(board):
    source = tomllib.loads(board)
    stock_modules = source["wlan"]["modules"]
    require(
        stock_modules[-1] in ("wlan_drv_gen4m_6985_6639", Path(MODULE).stem),
        "unexpected WLAN module list in pht110.toml",
    )
    target_modules = [*stock_modules[:-1], Path(MODULE).stem]
    line = "modules = " + json.dumps(stock_modules)
    require(board.splitlines().count(line) == 1, "expected one WLAN module list")
    patched = board.replace(line, "modules = " + json.dumps(target_modules))
    source["wlan"]["modules"] = target_modules
    require(tomllib.loads(patched) == source, "embedded device configuration diverged")
    require(
        source["wlan"]["wait_connv3_precal"]
        and source["display"]["blocking_power_modeset"]
        and source["display"]["crtc_off"]
        and not source["device"]["suspend"],
        "missing PHT110 power settings",
    )
    return patched.encode("utf-8")


def rebuild_cpio(archive, binary, board, wlan_module):
    out = bytearray()
    found = set()
    pos = 0
    next_ino = 310_000
    config_bytes = patch_board_config(board)
    while pos < len(archive):
        header = bytearray(archive[pos:pos+110])
        require(header[:6] == b"070701", "expected newc entry")
        ino = int(header[6:14], 16)
        next_ino = max(next_ino, ino + 1)
        size = int(header[54:62], 16)
        name_end = pos + 110 + int(header[94:102], 16)
        name = archive[pos+110:name_end-1].decode()
        start = align(name_end, 4)
        end = align(start + size, 4)
        require(end <= len(archive) and name not in found, f"invalid entry {name}")
        if name == "TRAILER!!!":
            if MODULE not in found:
                require(wlan_module is not None, "base image carries no recovery WLAN module; pass --wlan-module")
                out.extend(cpio_entry(next_ino, 0o100644, MODULE, wlan_module))
                found.add(MODULE)
            found.add(name)
            out.extend(archive[pos:])
            break
        found.add(name)
        data = archive[start:start+size]
        if name == MODULE and wlan_module is not None:
            data = wlan_module
        elif name == LOAD_RECOVERY:
            kept = [
                ln for ln in data.decode("utf-8").splitlines()
                if Path(ln.strip()).name != "wlan_page_pool.ko"
            ]
            data = ("\n".join(kept) + "\n").encode("utf-8")
        elif name == CONFIG:
            data = config_bytes
        elif name == RECOVERY:
            data = binary
        header[54:62] = f"{len(data):08x}".encode()
        out.extend(header + archive[pos+110:start])
        out.extend(data)
        out.extend(bytes(-len(out) % 4))
        pos = end
    require({MODULE, CONFIG, RECOVERY, "TRAILER!!!"} <= found, "incomplete ramdisk")
    return out


def build(args):
    raw = args.base.read_bytes()
    require(raw[:8] == b"VNDRBOOT", "expected a VNDRBOOT base image")
    require(not args.out.exists(), f"{args.out} already exists")
    binary = args.binary.read_bytes()
    require(binary[:6] == b"\x7fELF\x02\x01" and struct.unpack_from("<H", binary, 18)[0] == 183, "expected AArch64 ELF")
    wlan_module = None
    if args.wlan_module is not None:
        wlan_module = args.wlan_module.read_bytes()
        require(
            wlan_module[:6] == b"\x7fELF\x02\x01" and struct.unpack_from("<HH", wlan_module, 16) == (1, 183),
            "expected AArch64 relocatable kernel module",
        )
    board = Path(__file__).resolve().parent.with_suffix(".toml").read_text(encoding="utf-8")
    page, = struct.unpack_from("<I", raw, 12)
    old_size, = struct.unpack_from("<I", raw, 24)
    dtb_size, = struct.unpack_from("<I", raw, 2100)
    table_size, count, entry_size, bootconfig_size = struct.unpack_from("<IIII", raw, 2112)
    require(count == 1 and entry_size == table_size and bootconfig_size == 0, "unexpected vendor_boot layout")
    end = page + align(old_size, page)
    archive = rebuild_cpio(unpack(raw[page:page+old_size]), binary, board, wlan_module)
    ramdisk = bytearray(MAGIC)
    for i in range(0, len(archive), BLOCK):
        chunk = lz4.block.compress(archive[i:i+BLOCK], mode="high_compression", compression=9, store_size=False)
        ramdisk.extend(struct.pack("<I", len(chunk)) + chunk)
    require(unpack(ramdisk) == archive, "legacy LZ4 round-trip failed")
    table = end + align(dtb_size, page)
    header = bytearray(raw[:page])
    struct.pack_into("<I", header, 24, len(ramdisk))
    directory = bytearray(raw[table:table+align(table_size, page)])
    struct.pack_into("<I", directory, 0, len(ramdisk))
    payload = header + ramdisk + bytes(-len(ramdisk) % page) + raw[end:table] + directory
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.temp_dir) as tmp:
        image = Path(tmp) / "vendor_boot.img"
        image.write_bytes(payload)
        check(image, args.init_boot)
        avb = [sys.executable, str(args.avbtool)]
        subprocess.run(
            avb + [
                "add_hash_footer",
                "--image", str(image),
                "--partition_name", "vendor_boot",
                "--partition_size", str(len(raw)),
                "--algorithm", "NONE",
                "--hash_algorithm", "sha256",
                "--salt", sha(payload),
            ],
            check=True,
        )
        subprocess.run(avb + ["verify_image", "--image", str(image)], check=True)
        result = image.read_bytes()
        require(len(result) == len(raw) and result.startswith(payload), "final payload differs")
        with args.out.open("xb") as target:
            target.write(result)
    print(f"SHA-256 {sha(result)}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("base", "binary", "init-boot", "avbtool", "out"):
        parser.add_argument("--" + option, type=Path, required=True)
    parser.add_argument("--wlan-module", type=Path)
    parser.add_argument("--temp-dir", type=Path)
    build(parser.parse_args())
