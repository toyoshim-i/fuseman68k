# fuseman68k

FUSE filesystem for Sharp X68000 Human68k SCSI/SASI disk images (`.hda` / `.hdf`, including BlueSCSI 256/512/1024-byte sector images).

## Features
- Parses `X68SCSI1` header and `X68K` partition table (256/512/1024-byte sectors, plus raw single-partition images).
- Full read/write Human68k FAT16 support:
  - Big-endian BPB and FAT (keeps FAT1 and FAT2 synchronized)
  - Little-endian directory entry cluster/size
  - Human68k 18.3 filenames (`name1[8] + name2[10] + '.' + ext[3]`)
  - Shift-JIS (CP932) ↔ UTF-8 filename conversion
  - `read`, `write`, `create`, `truncate`, `unlink`, `mkdir`, `rmdir`, `rename`
- Read-only mount mode (`-r` / `--read-only`) for safely inspecting real disk images.
- Uses pure-Rust `fuser` + `fusermount3` (no `libfuse-dev` required).

## Usage

```bash
# List partitions in a disk image
fuseman68k --list-partitions HD1_1024.hda

# Mount partition 0 read-only
fuseman68k -r HD1_1024.hda /tmp/x68hd

# Mount partition 0 read-write
fuseman68k HD5_1024.hda /tmp/x68hd

# Unmount
fusermount3 -u /tmp/x68hd
```
