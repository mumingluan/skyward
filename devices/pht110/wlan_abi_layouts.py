"""Compare driver DWARF struct fields with the kernel and provider split BTF."""

from collections import defaultdict
import struct

from elftools.dwarf.dwarf_expr import DWARFExprParser


class Btf:
    def __init__(self, data, base=None):
        magic, ver, _, header, offset, length, strings, slen = struct.unpack_from("<HBBIIIII", data)
        if (magic, ver) != (0xEB9F, 1):
            raise ValueError("unexpected BTF header")
        self.data = data
        self.base = base
        self.first = 1 if base is None else base.first + len(base.records)
        self.strings = (base.strings if base else b"") + data[header + strings:header + strings + slen]
        self.records = []
        self.structs = defaultdict(list)
        self.functions = {}
        pos, end = header + offset, header + offset + length
        fixed = {1: 4, 2: 0, 3: 12, 7: 0, 8: 0, 9: 0, 10: 0, 11: 0, 12: 0, 14: 4, 16: 0, 17: 4, 18: 0}
        variable = {4: 12, 5: 12, 6: 8, 13: 8, 15: 12, 19: 12}
        while pos < end:
            name, info, size = struct.unpack_from("<III", data, pos)
            kind, count = (info >> 24) & 31, info & 0xFFFF
            pos += 12
            tid = self.first + len(self.records)
            if kind == 4 and name:
                self.structs[self.string(name)].append(tid)
            if kind == 12 and name:
                self.functions[self.string(name)] = size
            self.records.append((kind, name, size, pos, count, info >> 31))
            pos += variable[kind] * count if kind in variable else fixed[kind]
        if pos != end:
            raise ValueError("invalid BTF record boundary")

    def string(self, offset):
        return self.strings[offset:self.strings.index(0, offset)].decode()

    def record(self, tid):
        source = self.base if tid < self.first else self
        return source, source.records[tid - source.first]

    def resolved(self, tid):
        while tid:
            owner, rec = self.record(tid)
            if rec[0] not in (8, 9, 10, 11, 18):
                return owner, rec
            tid = rec[2]
        raise ValueError("unexpected void as an aggregate")

    def layout(self, tid):
        owner, (kind, _, size, pos, count, flag) = self.resolved(tid)
        fields = {}
        for i in range(count):
            n, member, bits = struct.unpack_from("<III", owner.data, pos + i * 12)
            offset = bits & 0xFFFFFF if flag else bits
            width = bits >> 24 if flag else 0
            if n:
                fields[owner.string(n)] = (offset, width)
            else:
                _, inner = self.resolved(member)
                if inner[0] in (4, 5):
                    for key, (nested, w) in self.layout(member)[1].items():
                        fields[key] = (offset + nested, w)
        return size, fields

    def members(self, tid):
        owner, (_, _, _, pos, count, flag) = self.resolved(tid)
        result = {}
        for i in range(count):
            name, member, offset = struct.unpack_from("<III", owner.data, pos + i * 12)
            if name:
                result[owner.string(name)] = ((offset & 0xFFFFFF if flag else offset), member)
        return result

    def callback_types(self, tid):
        result = {}
        for name, (_, member) in self.members(tid).items():
            _, rec = self.resolved(member)
            if rec[0] == 2 and rec[2] and self.resolved(rec[2])[1][0] == 13:
                result[name] = self.signature(member)
        return result

    def signature(self, tid):
        if not tid:
            return "void"
        owner, (kind, name, value, pos, count, _) = self.resolved(tid)
        if kind == 2:
            return ("*", self.signature(value))
        if kind in (4, 5, 6, 7, 19):
            return ("tag", owner.string(name))
        if kind == 13:
            args = [struct.unpack_from("<II", owner.data, pos + i * 8)[1] for i in range(count)]
            return ("func", self.signature(value), tuple(self.signature(a) if a else "..." for a in args))
        if kind == 1:
            enc = struct.unpack_from("<I", owner.data, pos)[0] >> 24
            return ("scalar", "bool" if enc & 4 else "signed" if enc & 1 else "unsigned", value)
        raise ValueError(f"unsupported BTF function parameter kind {kind}")


def dwarf_base(die):
    while die and die.tag in ("DW_TAG_typedef", "DW_TAG_const_type", "DW_TAG_restrict_type",
                              "DW_TAG_volatile_type", "DW_TAG_atomic_type"):
        die = dwarf_type(die)
    return die


def dwarf_type(die):
    if "DW_AT_type" in die.attributes:
        return die.get_DIE_from_attribute("DW_AT_type")
    for link in ("DW_AT_abstract_origin", "DW_AT_specification"):
        if link in die.attributes:
            return dwarf_type(die.get_DIE_from_attribute(link))
    return None


def dwarf_name(die):
    name = die.attributes.get("DW_AT_name")
    return name.value.decode() if name else ""


def dwarf_signature(die):
    die = dwarf_base(die)
    if die is None:
        return "void"
    if die.tag == "DW_TAG_pointer_type":
        return ("*", dwarf_signature(dwarf_type(die)))
    if die.tag in ("DW_TAG_structure_type", "DW_TAG_union_type", "DW_TAG_enumeration_type"):
        return ("tag", dwarf_name(die))
    if die.tag in ("DW_TAG_subprogram", "DW_TAG_subroutine_type"):
        args = []
        for child in die.iter_children():
            if child.tag == "DW_TAG_formal_parameter":
                args.append(dwarf_signature(dwarf_type(child)))
            elif child.tag == "DW_TAG_unspecified_parameters":
                args.append("...")
        return ("func", dwarf_signature(dwarf_type(die)), tuple(args))
    if die.tag == "DW_TAG_base_type":
        encoding = die.attributes["DW_AT_encoding"].value
        sign = {2: "bool", 5: "signed", 6: "signed", 7: "unsigned", 8: "unsigned"}[encoding]
        return ("scalar", sign, die.attributes["DW_AT_byte_size"].value)
    raise ValueError(f"unsupported DWARF function parameter {die.tag}")


def dwarf_layout(die):
    size = die.attributes["DW_AT_byte_size"].value
    fields = {}
    for child in die.iter_children():
        if child.tag != "DW_TAG_member":
            continue
        attrs = child.attributes
        loc = attrs.get("DW_AT_data_member_location")
        if loc is None:
            offset = 0
        elif isinstance(loc.value, int):
            offset = 8 * loc.value
        else:
            ops = DWARFExprParser(child.cu.structs).parse_expr(loc.value)
            if len(ops) != 1 or ops[0].op_name != "DW_OP_plus_uconst":
                raise ValueError("unsupported DWARF member location")
            offset = 8 * ops[0].args[0]
        bits = attrs["DW_AT_bit_size"].value if "DW_AT_bit_size" in attrs else 0
        if "DW_AT_data_bit_offset" in attrs:
            offset = attrs["DW_AT_data_bit_offset"].value
        elif "DW_AT_bit_offset" in attrs:
            storage = attrs.get("DW_AT_byte_size") or dwarf_base(dwarf_type(child)).attributes["DW_AT_byte_size"]
            offset += 8 * storage.value - attrs["DW_AT_bit_offset"].value - bits
        name = dwarf_name(child)
        if name:
            fields[name] = (offset, bits)
        else:
            member = dwarf_base(dwarf_type(child))
            if member and member.tag in ("DW_TAG_structure_type", "DW_TAG_union_type"):
                for key, (nested, width) in dwarf_layout(member)[1].items():
                    fields[key] = (offset + nested, width)
    return size, fields


def dwarf_type_info(elf):
    # A linked Clang/LTO module can carry millions of ELF64 RELA entries in
    # .debug_info. Parse those fixed-width entries in one pass. Only these
    # sections participate in resolving types, names and DIE references.
    if elf["e_machine"] != "EM_AARCH64" or elf["e_type"] != "ET_REL" or not elf.little_endian:
        return elf.get_dwarf_info()
    dwarf = elf.get_dwarf_info(relocate_dwarf_sections=False)
    for name in ("debug_info", "debug_abbrev", "debug_str", "debug_str_offsets",
                 "debug_line_str", "debug_addr", "debug_types"):
        rel = elf.get_section_by_name(".rela." + name)
        if rel is None:
            continue
        syms = elf.get_section(rel["sh_link"]).data()
        values = [row[4] for row in struct.iter_unpack("<IBBHQQ", syms)]
        section = getattr(dwarf, name + "_sec")
        with section.stream.getbuffer() as data:
            for offset, info, addend in struct.iter_unpack("<QQq", rel.data()):
                kind = info & 0xFFFFFFFF
                value = values[info >> 32] + addend
                if kind == 257:  # R_AARCH64_ABS64
                    struct.pack_into("<Q", data, offset, value & 0xFFFFFFFFFFFFFFFF)
                elif kind in (258, 261):  # R_AARCH64_ABS32 or PREL32
                    if kind == 261:
                        value -= offset
                    struct.pack_into("<I", data, offset, value & 0xFFFFFFFF)
                else:
                    raise ValueError(f"unsupported relocation {kind} in .{name}")
    return dwarf


def compare_debug(debug_elf, targets, callbacks, interface_fields=None):
    if not debug_elf.has_dwarf_info(strict=True):
        raise ValueError("driver DWARF is required for member-offset and vendor registration checks")
    missing = set(targets) | set(callbacks)
    compared = set()
    errors = []
    interface_fields = interface_fields or {}
    dwarf = dwarf_type_info(debug_elf)
    for cu in dwarf.iter_CUs():
        for die in cu.iter_DIEs():
            if die.tag not in ("DW_TAG_structure_type", "DW_TAG_subprogram"):
                continue
            name = dwarf_name(die)
            if die.tag == "DW_TAG_structure_type" and name in targets and "DW_AT_byte_size" in die.attributes:
                size, fields = dwarf_layout(die)
                identity = (name, size, tuple(sorted(fields.items())))
                if identity in compared:
                    continue
                compared.add(identity)
                options = []
                for refsize, ref in targets[name]:
                    shared = ref.keys() & fields.keys()
                    bad = [key for key in shared if ref[key] != fields[key]]
                    options.append((size != refsize, len(bad), -len(shared), sorted(bad), refsize))
                wrong_size, wrong_fields, matched, bad_names, refsize = min(options)
                if wrong_size or wrong_fields or not matched:
                    errors.append(f"{name}: size {size}/{refsize}, differing offsets/bit widths {bad_names}")
                print(f"DWARF/BTF {name}: {size}/{refsize} bytes, {-matched} shared field names, {wrong_fields} field differences")
                if name in interface_fields:
                    expected = interface_fields[name]
                    seen = set()
                    for member in die.iter_children():
                        field = dwarf_name(member)
                        if member.tag == "DW_TAG_member" and field in expected:
                            seen.add(field)
                            if dwarf_signature(dwarf_type(member)) != expected[field]:
                                errors.append(f"{name}.{field}: type differs from target BTF")
                    if seen != expected.keys():
                        errors.append(f"{name}: missing required members {sorted(expected.keys() - seen)}")
                missing.discard(name)
            elif die.tag == "DW_TAG_subprogram" and name in callbacks:
                actual = dwarf_signature(die)
                if actual != callbacks[name]:
                    errors.append(f"{name} callback or registration signature: {actual!r} vs live {callbacks[name]!r}")
                missing.discard(name)
    if missing:
        errors.append(f"missing full driver debug definitions for {sorted(missing)}")
    return errors
