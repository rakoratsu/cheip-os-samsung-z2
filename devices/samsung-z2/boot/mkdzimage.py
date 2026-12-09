#!/usr/bin/env python3
"""
Pack a Linux ARM zImage and one or more DTBs into a Samsung Tizen dzImage
for the Samsung Z2 (SM-Z200F, Spreadtrum SC9830i / scx35l).

Verified directly against stock Z200FDDU0BQD2 dzImage and sboot.bin disassembly:
  - Header (2048 bytes, page-aligned):
      u32 magic        = 0x54495a4e ("NZIT")
      u32 kernel_off   = 0x00008000
      u32 kernel_size  = len(zImage)
      u32 kernel_end   = kernel_off + kernel_size
      u32 dt_size      = len(merged_dt)
      u32 dt_off       = 0x01e00000
      u32 page_size    = 0x00000800
  - Payload:
      [0x0000 .. 0x0800)                    : NZIT header
      [0x0800 .. 0x0800 + align2048(zImage)): zImage (padded with 0x00)
      [dt_start .. dt_start + dt_size)      : SPRD v1 dt.img (chipset=0x2666, rev=0,1,2)
      [end .. end + 1024)                   : 1024-byte 0xFF trailer (sboot reads +1024)
  - Partition limit (from z2-pit.txt):
      KERNEL / RECOVERY = 16384 * 512 = 8,388,608 bytes (8.00 MiB)
"""
import argparse
import os
import struct
import subprocess
import sys
import tempfile

PAGE = 2048
MAX_PART_SIZE = 16384 * 512  # 8 MiB exact KERNEL/RECOVERY partition size
MAGIC_NZIT = 0x54495A4E
KERNEL_LOAD_OFF = 0x00008000
DT_LOAD_OFF = 0x01E00000
CHIPSET = 0x2666   # 9830 (SC9830i)
SOC_REV = 0x20000
BOARD_REVS = [0, 1, 2]  # Stock Z200FDDU0BQD2 carries rev 0, 1, 2 (user unit is rev 2)


def pad_align(n, align=PAGE):
    return (align - (n % align)) % align


def pad_qcdt(n):
    """dtbToolSPRD pads to next PAGE boundary (or full page if aligned)."""
    r = n % PAGE
    return (PAGE - r) if r else PAGE


def dtb_for_rev(dtb_path, rev, tmpdir):
    src = subprocess.run(
        ["dtc", "-q", "-I", "dtb", "-O", "dts", dtb_path],
        check=True, capture_output=True, text=True
    ).stdout
    target = "sprd,sc-id = <0x2666 0x02 0x20000>;"
    alt = "sprd,sc-id = <0x2666 0x2 0x20000>;"
    repl = f"sprd,sc-id = <0x2666 {rev:#04x} 0x20000>;"
    if target in src:
        src = src.replace(target, repl)
    elif alt in src:
        src = src.replace(alt, repl)
    else:
        raise RuntimeError(f"sprd,sc-id placeholder not found in {dtb_path}")
    # Also update sprd,board-id if present
    src = src.replace("sprd,board-id = <0x2666 0x02 0x20000>;", f"sprd,board-id = <0x2666 {rev:#04x} 0x20000>;")
    src = src.replace("sprd,board-id = <0x2666 0x2 0x20000>;", f"sprd,board-id = <0x2666 {rev:#04x} 0x20000>;")
    out_dtb = os.path.join(tmpdir, f"rev{rev}.dtb")
    subprocess.run(
        ["dtc", "-q", "-I", "dts", "-O", "dtb", "-o", out_dtb, "-"],
        input=src, check=True, text=True
    )
    return open(out_dtb, "rb").read()


def build_sprd_dtimg(dtbs):
    count = len(dtbs)
    hdr_raw_len = 12 + 20 * count + 4
    first_off = hdr_raw_len + pad_qcdt(hdr_raw_len)
    table = b""
    blobs = b""
    off = first_off
    for rev, blob in dtbs:
        sz = len(blob) + pad_align(len(blob), PAGE)
        table += struct.pack("<5I", CHIPSET, rev, SOC_REV, off, sz)
        blobs += blob + b"\x00" * (sz - len(blob))
        off += sz
    hdr = b"SPRD" + struct.pack("<2I", 1, count) + table + struct.pack("<I", 0)
    hdr += b"\x00" * (first_off - len(hdr))
    return hdr + blobs


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--zimage", required=True)
    ap.add_argument("--dtb", required=True)
    ap.add_argument("-o", "--output", required=True)
    args = ap.parse_args()

    zimg = open(args.zimage, "rb").read()
    with tempfile.TemporaryDirectory() as tmp:
        dtbs = [(rev, dtb_for_rev(args.dtb, rev, tmp)) for rev in BOARD_REVS]
    dtimg = build_sprd_dtimg(dtbs)

    zimg_padded = zimg + b"\x00" * pad_align(len(zimg), PAGE)
    dt_padded = dtimg + b"\x00" * pad_align(len(dtimg), PAGE)

    hdr = struct.pack(
        "<7I",
        MAGIC_NZIT,
        KERNEL_LOAD_OFF,
        len(zimg),
        KERNEL_LOAD_OFF + len(zimg),
        len(dt_padded),
        DT_LOAD_OFF,
        PAGE,
    )
    hdr = hdr.ljust(PAGE, b"\x00")
    trailer = b"\xff" * 1024

    out = hdr + zimg_padded + dt_padded + trailer
    if len(out) > MAX_PART_SIZE:
        sys.exit(
            f"ERROR: dzImage size {len(out)} ({len(out)/1048576:.2f} MiB) exceeds "
            f"8.00 MiB KERNEL partition limit ({MAX_PART_SIZE} bytes)!"
        )

    os.makedirs(os.path.dirname(os.path.abspath(args.output)), exist_ok=True)
    open(args.output, "wb").write(out)
    print(
        f"Wrote {args.output}: total={len(out)} bytes ({len(out)/1048576:.2f} MiB / 8.00 MiB), "
        f"zImage={len(zimg)} bytes, dtimg={len(dt_padded)} bytes"
    )


if __name__ == "__main__":
    main()
