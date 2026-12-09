#!/usr/bin/env python3
"""Compare built z2-mainline.dzImage structure against stock Z200FDDU0BQD2 dzImage."""
import struct
import subprocess
import sys

MAX_PART = 16384 * 512  # 8 MiB


def inspect(path):
    data = open(path, "rb").read()
    magic, koff, ksize, kend, dtsize, dtoff, psize = struct.unpack_from("<7I", data, 0)
    print(f"=== {path} ===")
    print(f"  file_size   = {len(data)} bytes ({len(data)/1048576:.2f} MiB / {MAX_PART/1048576:.2f} MiB)")
    print(f"  magic       = 0x{magic:08x} ({data[:4]!r})")
    print(f"  kernel_off  = 0x{koff:08x}, kernel_size = {ksize} (0x{ksize:x}), kernel_end = 0x{kend:x}")
    print(f"  dt_size     = {dtsize} (0x{dtsize:x}), dt_off = 0x{dtoff:08x}, page_size = {psize}")

    assert magic == 0x54495A4E, "Bad NZIT magic!"
    assert koff == 0x8000, "Unexpected kernel_off!"
    assert psize == 2048, "Unexpected page_size!"
    assert len(data) <= MAX_PART, "Exceeds 8 MiB KERNEL partition!"

    z_aligned = (ksize + psize - 1) // psize * psize
    dt_start = psize + z_aligned
    dt_end = dt_start + dtsize
    trailer = data[dt_end:]
    print(f"  zImage magic@+0x24 = 0x{struct.unpack_from('<I', data, psize + 0x24)[0]:08x} (expect 0x016f2818 ARM zImage)")
    print(f"  dt_start    = 0x{dt_start:x}, dt_end = 0x{dt_end:x}, trailer_len = {len(trailer)} bytes")

    dt_magic = data[dt_start:dt_start + 4]
    ver, count = struct.unpack_from("<2I", data, dt_start + 4)
    print(f"  dt.img hdr  = {dt_magic!r}, version={ver}, count={count}")
    assert dt_magic == b"SPRD" and ver == 1 and count >= 3

    for i in range(count):
        chip, rev, soc_rev, off, sz = struct.unpack_from("<5I", data, dt_start + 12 + i * 20)
        fdt_magic = struct.unpack_from(">I", data, dt_start + off)[0]
        print(f"    entry[{i}]: chip=0x{chip:x} rev={rev} soc_rev=0x{soc_rev:x} off=0x{off:x} sz=0x{sz:x} fdt=0x{fdt_magic:08x}")
        assert fdt_magic == 0xD00DFEED, f"Bad FDT magic in entry {i}!"
        if rev == 2:
            # Verify rev 2 DTB contains expected compatible and sc-id
            dtb = data[dt_start + off:dt_start + off + sz]
            dts = subprocess.run(
                ["dtc", "-q", "-I", "dtb", "-O", "dts"],
                input=dtb, check=True, capture_output=True
            ).stdout.decode(errors="ignore")
            for needle in ["sprd,sc-id = <0x2666 0x02 0x20000>", "0x9effc000"]:
                ok = needle in dts or needle.replace("0x02", "0x2") in dts
                print(f"      check {needle!r}: {'OK' if ok else 'MISSING'}")
    print()


if __name__ == "__main__":
    for p in sys.argv[1:]:
        inspect(p)
