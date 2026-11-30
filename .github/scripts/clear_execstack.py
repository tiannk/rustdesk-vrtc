#!/usr/bin/env python3
"""Clear the PF_X flag on PT_GNU_STACK of ELF files.

glibc >= 2.41 refuses to dlopen an object whose PT_GNU_STACK program header
asks for an executable stack. The Volcengine RTC SDK .so files carry that
flag (none of them run stack code). `patchelf --clear-execstack` would do
this, but many distro patchelf builds lack the option, so rewrite the
program header directly.

Usage: clear_execstack.py FILE [FILE...]
"""
import struct
import sys


def clear_execstack(path: str) -> bool:
    with open(path, 'rb') as f:
        data = bytearray(f.read())
    if data[:4] != b'\x7fELF':
        return False
    is64 = data[4] == 2
    end = '<' if data[5] == 1 else '>'
    if is64:
        e_phoff = struct.unpack_from(end + 'Q', data, 0x20)[0]
        e_phentsize = struct.unpack_from(end + 'H', data, 0x36)[0]
        e_phnum = struct.unpack_from(end + 'H', data, 0x38)[0]
    else:
        e_phoff = struct.unpack_from(end + 'I', data, 0x1C)[0]
        e_phentsize = struct.unpack_from(end + 'H', data, 0x2C)[0]
        e_phnum = struct.unpack_from(end + 'H', data, 0x2E)[0]
    PT_GNU_STACK = 0x6474e551
    changed = False
    for i in range(e_phnum):
        off = e_phoff + i * e_phentsize
        p_type = struct.unpack_from(end + 'I', data, off)[0]
        p_flags_off = off + 4 if is64 else off + 24
        if p_type == PT_GNU_STACK:
            flags = struct.unpack_from(end + 'I', data, p_flags_off)[0]
            if flags & 1:  # PF_X
                struct.pack_into(end + 'I', data, p_flags_off, flags & ~1)
                changed = True
    if changed:
        with open(path, 'wb') as f:
            f.write(data)
    return changed


def main() -> int:
    rc = 0
    for p in sys.argv[1:]:
        try:
            if clear_execstack(p):
                print(f'{p}: PT_GNU_STACK PF_X cleared')
        except OSError as e:
            print(f'{p}: {e}', file=sys.stderr)
            rc = 1
    return rc


if __name__ == '__main__':
    sys.exit(main())
