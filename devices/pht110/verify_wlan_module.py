"""Check a PHT110 WLAN module against independently collected device evidence.

Requires pyelftools. DEVICE_DIR contains the stock WLAN ko, providers/*.ko,
provider-origins.json (name, live-build-ID-match, GNU note hex, origin, SHA256),
provider-btf.json (name, SHA256, size), btf-modules/*.btf, vmlinux.btf,
live-kernel-exports.txt, live-export-owners.tsv and firmware/. GKI_DIR contains
AOSP build 14961000's vmlinux.symvers and abi_symbollist. Check the final ko
against its unstripped twin with --debug-elf. This check loads no module.
"""

import argparse
from bisect import bisect_right
from collections import Counter, defaultdict
from hashlib import sha256
from io import BytesIO
import json
from pathlib import Path
import struct

from elftools.elf.relocation import RelocationSection
from elftools.elf.elffile import ELFFile
from wlan_abi_layouts import Btf, compare_debug


STOCK_NAME = "wlan_drv_gen4m_6985_6639"
STOCK_DIGEST = "6754d336a3ddc0607d462aee7326897a1ba44393103feb7dc646f24ba8955103"
BTF_DIGEST = "b28e7208dc023c1bfe5590693efa66107a20cd6ab49144d99c593fc0930eaaf0"
FIRMWARE = {
    "WIFI_RAM_CODE_MT6639_flip_1.bin": "ee8b3279a892b38b1a724fccc3fe9ddba439cedbb3141af8bc14457c1d6b2f4b",
    "WIFI_MT6639_PATCH_MCU_flip_1_hdr.bin": "ede7d72716d224776e31d9d6af5b16dc4724b87a0032acf86fef0aad2a5edd91",
}


def verified_bytes(path, digest):
    data = path.read_bytes()
    if sha256(data).hexdigest() != digest:
        raise ValueError(f"unexpected SHA256 for {path}")
    return data


def required_section(elf, name):
    section = elf.get_section_by_name(name)
    if section is None:
        raise ValueError(f"missing ELF section {name}")
    return section


def modinfo(elf):
    fields = defaultdict(list)
    for item in required_section(elf, ".modinfo").data().rstrip(b"\0").split(b"\0"):
        if item:
            key, value = item.decode().split("=", 1)
            fields[key].append(value)
    return fields


def norm(name):
    return name.replace("-", "_")


def dependencies(info):
    return {norm(name) for line in info["depends"] for name in line.split(",") if name}


def versions(elf):
    result = {}
    for crc, raw_name in struct.iter_unpack("<Q56s", required_section(elf, "__versions").data()):
        name = raw_name.split(b"\0", 1)[0].decode()
        if not name or name in result or crc > 0xFFFFFFFF:
            raise ValueError(f"invalid modversions entry {name!r}")
        result[name] = crc
    return result


def check_production_calls(stock, candidate, providers):
    protection = {name for name in versions(stock)
                  if providers[name][1] in ("emi_mpu", "device_apc_common")}

    def references(elf):
        # Ignore DWARF relocations. A direct call/tail call on AArch64 uses
        # CALL26/JUMP26. For panic also count non-call references in loaded
        # sections, including function addresses stored in callback tables.
        table = required_section(elf, ".symtab")
        names = protection | {"panic"}
        watched = {idx: sym.name for idx, sym in enumerate(table.iter_symbols())
                   if sym["st_shndx"] == "SHN_UNDEF" and sym.name in names}
        counts = Counter()
        for section in elf.iter_sections():
            if not isinstance(section, RelocationSection):
                continue
            target = elf.get_section(section["sh_info"])
            if not target["sh_flags"] & 2:  # SHF_ALLOC
                continue
            if not section.is_RELA() or elf.get_section(section["sh_link"]).name != table.name:
                raise ValueError(f"unsupported relocation table {section.name}")
            for _, info, _ in struct.iter_unpack("<QQq", section.data()):
                name = watched.get(info >> 32)
                kind = info & 0xFFFFFFFF
                if name == "panic" or (name and target["sh_flags"] & 4 and kind in (282, 283)):
                    counts[name] += 1
        return counts

    ref, got = references(stock), references(candidate)
    if not protection or any(ref[name] == 0 for name in protection):
        raise ValueError("could not resolve stock EMI MPU and DEVAPC call sites")
    print(f"direct panic references: stock {ref['panic']}, candidate {got['panic']}; "
          f"EMI MPU and DEVAPC interfaces called: {len(protection & got.keys())}/{len(protection)}")
    failures = []
    if got["panic"] > ref["panic"]:
        failures.append(f"new direct references to panic: {got['panic']} vs stock {ref['panic']}")
    missing = sorted(protection - got.keys())
    if missing:
        failures.append(f"missing stock EMI MPU or DEVAPC call sites: {missing}")
    return failures


def symbols(elf):
    return {s.name: s for s in required_section(elf, ".symtab").iter_symbols() if s.name}


def vendor_exports(device_dir, expected_providers, symvers_output=None):
    exports = {}
    seen = set()
    rows = []
    for name, matched, note_hex, origin, digest in json.loads((device_dir / "provider-origins.json").read_text()):
        if name not in expected_providers or name in seen or matched is not True:
            raise ValueError(f"unexpected or unverified provider {name}, origin {origin}")
        elf = ELFFile(BytesIO(verified_bytes(device_dir / "providers" / (name + ".ko"), digest)))
        if required_section(elf, ".note.gnu.build-id").data().hex() != note_hex:
            raise ValueError(f"{name} differs from captured live build ID")
        if list(map(norm, modinfo(elf)["name"])) != [name]:
            raise ValueError(f"{name} provider ELF identity mismatch")
        table = symbols(elf)
        for sym in table.values():
            if not sym.name.startswith("__ksymtab_"):
                continue
            export_type = elf.get_section(sym["st_shndx"]).name
            if export_type not in ("__ksymtab", "__ksymtab_gpl"):
                continue
            key = sym.name.removeprefix("__ksymtab_")
            crc = table["__crc_" + key]
            ns = table["__kstrtabns_" + key]
            namespace = elf.get_section(ns["st_shndx"]).data()[ns["st_value"]:].split(b"\0", 1)[0].decode()
            if crc["st_shndx"] != "SHN_ABS" or key in exports:
                raise ValueError(f"ambiguous vendor export {key}")
            exports[key] = (crc["st_value"], name, namespace)
            license_class = "EXPORT_SYMBOL_GPL" if export_type == "__ksymtab_gpl" else "EXPORT_SYMBOL"
            rows.append((key, f"0x{crc['st_value']:08x}\t{key}\t{name}\t{license_class}\t{namespace}\n"))
        seen.add(name)
    if seen != expected_providers:
        raise ValueError(f"missing live provider files: {sorted(expected_providers - seen)}")
    if symvers_output:
        # Linux modpost treats a CR before LF as part of the namespace.
        encoded = "".join(row for _, row in sorted(rows)).encode("utf-8")
        if b"\r" in encoded:
            raise ValueError("unexpected carriage return in provider metadata")
        symvers_output.write_bytes(encoded)
        print(f"{sha256(encoded).hexdigest()}  {symvers_output}")
    return exports


def callback_table(elf, name):
    syms = list(required_section(elf, ".symtab").iter_symbols())
    ops = next((s for s in syms if s.name == name), None)
    if ops is None:
        raise ValueError(f"missing {name} operations table")
    functions = {(s["st_shndx"], s["st_value"]): s.name.removesuffix(".cfi_jt")
                 for s in syms if s["st_info"]["type"] == "STT_FUNC" and s.name}
    slots = {}
    for section in elf.iter_sections():
        if not isinstance(section, RelocationSection) or section["sh_info"] != ops["st_shndx"]:
            continue
        for reloc in section.iter_relocations():
            offset = reloc["r_offset"] - ops["st_value"]
            if not 0 <= offset < ops["st_size"]:
                continue
            symbol = syms[reloc["r_info_sym"]]
            address = symbol["st_value"] + reloc["r_addend"]
            target = functions.get((symbol["st_shndx"], address))
            if not target:
                raise ValueError(f"unresolved {name} callback at offset {offset}")
            slots[offset] = target
    return ops["st_size"], slots


def cfi_targets(table):
    # LLVM 14 emits 8-byte AArch64 jump-table slots. st_size of the first
    # slot describes its group. Leave unlabelled groups unresolved.
    labels = defaultdict(set)
    slots = defaultdict(list)
    for name, sym in table.items():
        if name.startswith("__typeid_") and name.endswith("_global_addr"):
            labels[sym["st_shndx"], sym["st_value"]].add(name)
        if name.endswith(".cfi_jt"):
            slots[sym["st_shndx"], sym["st_value"]].append(sym)
    bases = sorted(labels)
    result = {}
    for (section, addr), entries in slots.items():
        i = bisect_right(bases, (section, addr)) - 1
        if i < 0:
            continue
        start = bases[i]
        if start[0] != section or start not in slots:
            continue
        distance = addr - start[1]
        if distance % 8 == 0 and distance < slots[start][0]["st_size"]:
            for entry in entries:
                result[entry.name] = labels[start]
    return result


def check(device_dir, gki_dir, candidate_path, debug_path, symvers_output):
    failures = []
    stock = ELFFile(BytesIO(verified_bytes(device_dir / (STOCK_NAME + ".ko"), STOCK_DIGEST)))
    candidate = ELFFile(BytesIO(candidate_path.read_bytes()))
    if candidate.elfclass != 64 or not candidate.little_endian or candidate["e_machine"] != "EM_AARCH64" or candidate["e_type"] != "ET_REL":
        raise ValueError("candidate is not an AArch64 little-endian ELF64 relocatable module")
    ref, got = modinfo(stock), modinfo(candidate)
    for key in ("name", "alias", "license"):
        if set(got[key]) != set(ref[key]):
            failures.append(f"stock {key} differs: candidate {got[key]}")
    # Linux same_magic skips the release token when both sides use MODVERSIONS.
    if not got["vermagic"] or got["vermagic"][0].partition(" ")[2] != ref["vermagic"][0].partition(" ")[2]:
        failures.append(f"vermagic feature mismatch: {got['vermagic']}")
    print("candidate vermagic:", got["vermagic"])
    providers = vendor_exports(device_dir, dependencies(ref), symvers_output)
    live = set((device_dir / "live-kernel-exports.txt").read_text().splitlines())
    kmi = {v.strip() for v in (gki_dir / "abi_symbollist").read_text().splitlines()}
    for line in (gki_dir / "vmlinux.symvers").read_text().splitlines():
        crc, symbol, owner, export_type, namespace = line.split("\t")
        if owner == "vmlinux" and symbol in live and symbol in kmi:
            if symbol in providers:
                raise ValueError(f"ambiguous GKI/vendor export {symbol}")
            providers[symbol] = (int(crc, 16), owner, namespace)
    for name, crc in versions(stock).items():
        if name not in providers or crc != providers[name][0]:
            raise ValueError(f"target evidence cannot resolve reference import {name}")

    failures.extend(check_production_calls(stock, candidate, providers))
    table = symbols(candidate)
    live_owners = dict(line.split("\t") for line in (device_dir / "live-export-owners.tsv").read_text().splitlines())
    def module_exports(elf, symtab):
        return {key.removeprefix("__ksymtab_") for key, sym in symtab.items()
                if key.startswith("__ksymtab_") and isinstance(sym["st_shndx"], int)
                and elf.get_section(sym["st_shndx"]).name in ("__ksymtab", "__ksymtab_gpl")}
    public = module_exports(candidate, table)
    reference_public = module_exports(stock, symbols(stock))
    for key in sorted(public):
        if key in live_owners and live_owners[key] != STOCK_NAME:
            failures.append(f"candidate export {key} collides with {live_owners[key]}")
    if reference_public - public:
        failures.append(f"missing stock WLAN exports {sorted(reference_public - public)}")
    print(f"WLAN exports: stock {len(reference_public)}, candidate {len(public)}, "
          f"new exports {sorted(public - reference_public)}")
    strong = {n for n, s in table.items() if s["st_shndx"] == "SHN_UNDEF" and s["st_info"]["bind"] != "STB_WEAK"}
    crc_map = versions(candidate)
    owners = set()
    for name in sorted(strong | crc_map.keys() | {"module_layout"}):
        provider = providers.get(name)
        if provider is None:
            failures.append(f"unverified provider for {name}")
            continue
        crc, owner, ns = provider
        if crc_map.get(name) != crc:
            failures.append(f"{name}: expected {owner} CRC {crc:#010x}, got {crc_map.get(name)!r}")
        if ns and ns not in got["import_ns"]:
            failures.append(f"{name}: missing imported namespace {ns}")
        if owner != "vmlinux":
            owners.add(owner)
    if owners != dependencies(got):
        failures.append(f"modinfo depends differs from imports: {sorted(owners ^ dependencies(got))}")
    print(f"checked {len(crc_map)} CRC entries; direct vendor providers: {', '.join(sorted(owners))}")
    print("stock dependencies omitted:", sorted(dependencies(ref) - dependencies(got)))

    kernel = Btf(verified_bytes(device_dir / "vmlinux.btf", BTF_DIGEST))
    is_stock = sha256(candidate.stream.getbuffer()).hexdigest() == STOCK_DIGEST
    if not is_stock:
        # The target DEVAPC provider retains the registered callback and has
        # no deregistration API. After successful module init the Recovery
        # override must stay loaded until restart.
        this_module = required_section(candidate, ".gnu.linkonce.this_module")
        module_offsets = kernel.members(kernel.structs["module"][0])
        exit_offset = module_offsets["exit"][0] // 8
        pointers = required_section(candidate, ".rela.gnu.linkonce.this_module")
        if ("cleanup_module" in table or any(r["r_offset"] == exit_offset for r in pointers.iter_relocations())
                or struct.unpack_from("<Q", this_module.data(), exit_offset)[0]):
            failures.append("Recovery DEVAPC callback would remain registered after WLAN module removal")
    vendor_btf = {}
    for provider, digest, _ in json.loads((device_dir / "provider-btf.json").read_text()):
        if provider in ("cfg80211", "wmt_chrdev_wifi_connac3", "conninfra", "mddp",
                        "emi_mpu", "device_apc_common"):
            raw = verified_bytes(device_dir / "btf-modules" / (provider + ".btf"), digest)
            vendor_btf[provider] = Btf(raw, kernel)
    targets = defaultdict(list)
    interface_fields = {}
    vendor_interfaces = {
        "cfg80211_ops", "connv3_sub_drv_ops_cb", "connv3_power_on_cb", "connv3_whole_chip_rst_cb",
        "connv3_pre_calibration_cb", "connv3_cr_cb", "connv3_power_dump_cb", "connv3_hif_dump_cb",
        "mddp_drv_conf_t", "mddp_drv_handle_t", "mddpw_drv_handle_t", "MTK_WCN_WLAN_CB_INFO",
        "PARAM_CUSTOM_P2P_SET_STRUCT", "emimpu_region_t", "devapc_vio_callbacks",
    }
    data_fields = {
        "sk_buff": ("data", "head", "end", "tail", "len", "data_len", "truesize", "users"),
        "net_device": ("netdev_ops", "features", "mtu", "ieee80211_ptr"),
        "device": ("dma_mask", "coherent_dma_mask", "dma_ops", "driver", "iommu_group", "bus"),
        "pci_dev": ("dev", "vendor", "device", "bus", "irq", "driver"),
    }
    for name, keys in data_fields.items():
        members = kernel.members(kernel.structs[name][0])
        interface_fields[name] = {key: kernel.signature(members[key][1]) for key in keys}
    for provider, name in (("emi_mpu", "emimpu_region_t"), ("device_apc_common", "devapc_vio_callbacks")):
        btf = vendor_btf[provider]
        members = btf.members(btf.structs[name][0])
        interface_fields[name] = {key: btf.signature(member) for key, (_, member) in members.items()}
    for name in ("module", "net_device", "net_device_ops", "sk_buff", "device", "pci_dev",
                 "platform_driver", "pci_driver", "wiphy", "wireless_dev", *sorted(vendor_interfaces)):
        for btf in [kernel, *vendor_btf.values()]:
            targets[name].extend(btf.layout(tid) for tid in btf.structs.get(name, ()))
            if name in vendor_interfaces:
                for tid in btf.structs.get(name, ()):
                    interface_fields.setdefault(name, {}).update(btf.callback_types(tid))
        if not targets[name]:
            raise ValueError(f"missing target BTF for {name}")
    objects = {"mtk_pci_driver": "pci_driver", "mtk_axi_driver": "platform_driver", "wlan_netdev_ops": "net_device_ops"}
    for symbol, kind in objects.items():
        if symbol not in table or table[symbol]["st_size"] not in {size for size, _ in targets[kind]}:
            failures.append(f"{symbol} size differs from live kernel struct {kind}")
    if required_section(candidate, ".gnu.linkonce.this_module")["sh_size"] not in {size for size, _ in targets["module"]}:
        failures.append("struct module differs from live kernel BTF")
    if required_section(candidate, ".note.gnu.property").data() != required_section(stock, ".note.gnu.property").data():
        failures.append("AArch64 GNU branch protection property differs from stock")
    entry = table.get("__cfi_check")
    if entry is None or entry["st_info"]["type"] != "STT_FUNC" or entry["st_value"] % 4096 or candidate.get_section(entry["st_shndx"])["sh_addralign"] < 4096:
        failures.append("missing page-aligned Clang CFI entry point")
    expected_targets, actual_targets = cfi_targets(symbols(stock)), cfi_targets(table)
    shared = actual_targets.keys() & expected_targets.keys()
    if not shared or "__ubsan_handle_cfi_check_fail_abort" not in strong:
        failures.append("no comparable Clang CFI target groups or abort handler")
    for name in sorted(shared):
        if expected_targets[name] != actual_targets[name]:
            failures.append(f"CFI type changed for {name}")
    print(f"compared {len(shared)} named callbacks with resolvable CFI type labels; "
          f"{len(expected_targets.keys() - shared)} stock labelled targets not compared")

    cfg = vendor_btf["cfg80211"]
    cfg_tid = cfg.structs["cfg80211_ops"][0]
    by_offset = {bits // 8: (key, value) for key, (bits, value) in cfg.members(cfg_tid).items()}
    ref_size, ref_slots = callback_table(stock, "mtk_cfg_ops")
    actual_size, actual_slots = callback_table(candidate, "mtk_cfg_ops")
    if actual_size != ref_size or actual_size != cfg.layout(cfg_tid)[0]:
        failures.append(f"cfg80211_ops size {actual_size}, expected {ref_size}")
    reserved_slots = {value: key for key, value in ref_slots.items()}
    callbacks = {}
    devapc = vendor_btf["device_apc_common"]
    reg_type = devapc.structs["devapc_vio_callbacks"][0]
    devapc_members = devapc.members(reg_type)
    bits, member = devapc_members["debug_dump"]
    reg_name = "wlan_devapc_vio_handle"
    if reg_name not in table:
        failures.append(f"missing {reg_name} DEVAPC registration")
    else:
        expected_table = callback_table(stock, reg_name)
        size, slots = callback_table(candidate, reg_name)
        if ((size, slots) != expected_table or size != devapc.layout(reg_type)[0]
                or bits % 8 or bits // 8 not in slots):
            failures.append("DEVAPC registration differs from stock debug callback table")
        else:
            callbacks[slots[bits // 8]] = devapc.signature(member)[1]
        id_offset = devapc_members["id"][0] // 8
        def subsystem_id(elf, sym):
            return struct.unpack_from("<I", elf.get_section(sym["st_shndx"]).data(), sym["st_value"] + id_offset)[0]
        if subsystem_id(stock, symbols(stock)[reg_name]) != subsystem_id(candidate, table[reg_name]):
            failures.append("DEVAPC registration subsystem ID differs from stock")
    for offset, target in actual_slots.items():
        if offset not in by_offset or (target in reserved_slots and reserved_slots[target] != offset):
            failures.append(f"misplaced cfg80211 handler {target} at offset {offset}")
            continue
        name, member = by_offset[offset]
        ptr = cfg.signature(member)
        if not isinstance(ptr, tuple) or ptr[0] != "*":
            failures.append(f"{name} is not a callback in the target cfg80211_ops")
            continue
        callbacks[target] = ptr[1]
    print(f"checked {len(actual_slots)} cfg80211 function pointer slots against the loaded cfg80211 provider")
    print("stock cfg80211 handlers omitted:", sorted(set(ref_slots.values()) - set(actual_slots.values())))
    wmt = vendor_btf["wmt_chrdev_wifi_connac3"]
    reg = wmt.members(wmt.structs["MTK_WCN_WLAN_CB_INFO"][0])
    callbacks["wlan_func_on_by_chrdev"] = wmt.signature(reg["wlan_probe_cb"][1])[1]
    callbacks["wlan_func_off_by_chrdev"] = wmt.signature(reg["wlan_remove_cb"][1])[1]
    for handler, registrar in (("wlanNvramBufHandler", "register_file_buf_handler"),
                               ("set_p2p_mode_handler_wrapper", "register_set_p2p_mode_handler")):
        callbacks[handler] = wmt.signature(wmt.functions[registrar])[2][0][1]
    if not is_stock or debug_path:
        debug = ELFFile(BytesIO(debug_path.read_bytes())) if debug_path else candidate
        if required_section(debug, ".note.gnu.build-id").data() != required_section(candidate, ".note.gnu.build-id").data():
            raise ValueError("debug ELF and candidate build IDs differ")
        if not debug.has_dwarf_info(strict=True):
            failures.append("candidate layout and callback checks require its unstripped DWARF")
        else:
            failures.extend(compare_debug(debug, targets, callbacks, interface_fields))
    else:
        print("reference self-check only; the stock WLAN ELF has no DWARF")

    rodata = b"\0".join(s.data() for s in candidate.iter_sections() if s.name.startswith(".rodata"))
    for key in (b"flavor-bin", b"WIFI_RAM_CODE_MT%x_%s_%u.bin", b"WIFI_MT%x_PATCH_MCU_%s_%u_hdr.bin"):
        if key + b"\0" not in rodata:
            failures.append(f"missing stock firmware lookup string {key.decode()}")
    for name, digest in FIRMWARE.items():
        data = verified_bytes(device_dir / "firmware" / name, digest)
        if name.startswith("WIFI_RAM_CODE"):
            # TAILER_COMMON_FORMAT_T is 36 bytes, TAILER_REGION_FORMAT_T is
            # 40 bytes. Bit 7 of each region's feature byte requests EMI DL.
            regions = data[-34]
            first = len(data) - 36 - 40 * regions
            if first < 0 or not regions:
                raise ValueError("invalid MT6639 firmware region count")
            flags = [data[first + 40 * i + 24] for i in range(regions)]
            print(f"board firmware {name}: {regions} RAM regions, "
                  f"{sum(bool(f & 0x80) for f in flags)} request EMI download")
    for problem in failures:
        print("FAIL:", problem)
    if failures:
        raise ValueError(f"{len(failures)} static compatibility checks failed")
    print("static checks passed")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    cli.add_argument("candidate", type=Path)
    cli.add_argument("--device-dir", required=True, type=Path)
    cli.add_argument("--gki-dir", required=True, type=Path)
    cli.add_argument("--debug-elf", type=Path, help="unstripped ELF with the same build ID (default: candidate)")
    cli.add_argument("--write-vendor-symvers", type=Path, help="write LF-only KBUILD_EXTRA_SYMBOLS from the captured providers")
    args = cli.parse_args()
    try:
        check(args.device_dir, args.gki_dir, args.candidate, args.debug_elf, args.write_vendor_symvers)
    except (OSError, ValueError, KeyError, struct.error) as error:
        cli.exit(1, f"{error}\n")
