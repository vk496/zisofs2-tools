# zisofs2-tools

zisofs2 is transparent compression for data files in ISO 9660 filesystems
(CD, DVD, BD images). It extends zisofs by H. Peter Anvin:

- files of 4 GiB and more,
- block sizes up to 1 MiB,
- more than one compression algorithm: zlib (required for every reader),
  Zstandard and lzip (optional).

The format is described in [zisofs2_format.txt](zisofs2_format.txt)
(Revision 2.1, draft) and its predecessor in
[zisofs_format.txt](zisofs_format.txt).

This repository holds that specification and `zisofs2`, a program and
Rust library which implement it completely: writer, reader, and every
test which the specification demands from readers.

## What the program does

| Command | Purpose |
|---|---|
| `zisofs2 compress IN OUT` | Compress a file, or a directory tree which xorriso can then put into an image |
| `zisofs2 extract IN OUT` | Uncompress a file (`-` for standard output) or a tree |
| `zisofs2 verify PATH...` | Check files or trees against the specification, naming the violated rule |
| `zisofs2 info FILE...` | Show header fields, `--blocks` lists the block table |
| `zisofs2 iso ls IMAGE [PATH]` | List an ISO image with the compression state of each file |
| `zisofs2 iso cat IMAGE PATH` | Write one file of an image to standard output |
| `zisofs2 iso extract IMAGE PATH DEST` | Extract a file or tree, `--raw` keeps files compressed |
| `zisofs2 iso verify IMAGE` | Check every compressed file of an image |
| `zisofs2 mount SOURCE MOUNTPOINT` | Mount a compressed tree or an image read-only through FUSE |

`zisofs2 help` and `zisofs2 help COMMAND` show all options.

## Building

A Rust toolchain (1.85 or newer) and a C compiler are needed. The
compression libraries (libdeflate, libzstd, liblzma) are compiled from
bundled sources and linked statically.

    cargo build --release
    ./target/release/zisofs2 --version

`zisofs2 mount` needs `fusermount3` at run time. Build without it by
`cargo build --release --no-default-features`.

## Making a compressed ISO image

    zisofs2 compress my_tree/ my_tree.zf/
    xorriso -outdev image.iso -zisofs by_magic=v2 -map my_tree.zf/ /

A file is stored compressed only if that saves at least one 2048 byte
block of the image. Others are copied unchanged.

Options of `compress`:

    -a zlib|zstd|lzip      algorithm (default zlib)
    -b 32k ... 1m          block size (default 128k)
    -l N                   level: zlib 1-12 (9), zstd 1-22 (19), lzip 0-9 (6)
    --legacy               zisofs version 1 (zlib, up to 128k, below 4 GiB)

**Who can read what** (December 2026):

| | zlib | Zstandard | lzip |
|---|---|---|---|
| `zisofs2` (this program) | yes | yes | yes |
| xorriso / libisofs 1.5.4 to 1.5.8 | yes | no: file appears compressed | no: import of the tree fails |
| Linux kernel | version 1 only | no | no |

So use the default (zlib) unless all readers of the image are known.
For images which Linux shall mount, use `--legacy` and `-zisofs by_magic=on`.

## Reading images

    zisofs2 iso ls image.iso
    zisofs2 iso verify image.iso
    zisofs2 iso extract image.iso / out_dir/
    mkdir mnt && zisofs2 mount image.iso mnt      # Ctrl-C or fusermount3 -u mnt

The image reader understands Rock Ridge names, attributes, symbolic
links, relocated directories, files with several extents (4 GiB and
more) and both zisofs versions. `--superblock N` selects an older
session of a multi-session image.

A file whose ZF entry this program cannot use (for example an algorithm
without specification) is presented as it is recorded, with a warning.
A file with valid entry but damaged content yields an error and never
its raw bytes. This is the behaviour which the specification demands.

## Exit status

0: success. 1: at least one file failed (damaged, not readable).
2: the command could not be carried out at all.

## Tests

    cargo test --release

The tests use `xorriso`, `lzip`, `zstd` and `python3` to check
interoperability if these programs are installed, and skip those parts
otherwise.

## Layout

- `crates/zisofs2`: the library (format, codecs, reader, writer, ISO 9660 reader)
- `crates/zisofs2-cli`: the program
- `docs/`: design notes

The former Python program `mkzftree2` was a proof of concept. It is
gone from the tree and available in the git history.

## License

GPL-3.0-or-later, see [LICENSE](LICENSE).
