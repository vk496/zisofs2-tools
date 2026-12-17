# zisofs2-tools

[![CI](https://github.com/vk496/zisofs2-tools/actions/workflows/ci.yml/badge.svg)](https://github.com/vk496/zisofs2-tools/actions/workflows/ci.yml)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)

Compress, inspect, convert and mount ISO 9660 images with transparent file compression.

zisofs2 is the successor of H. Peter Anvin's zisofs. It lifts three limits of the old format:

- Files can be 4 GiB and larger.
- Blocks can be up to 1 MiB, where zisofs stopped at 128 KiB.
- The algorithm is recorded per file. zlib, xz, LZ4, Zstandard and LZO are required of every reader; lzip and bzip2 are optional.

This repository holds the format specification and `zisofs2`, a command line program and Rust library that implement it: writer, reader, and every check the specification demands from a reader. The specification is [zisofs2_format.txt](zisofs2_format.txt) (revision 2.1); the format it extends is described in [zisofs_format.txt](zisofs_format.txt).

## A short session

```console
$ zisofs2 compress tree/ tree.zf/
1 files compressed, 1 copied unchanged, 0 skipped, 0 failed; 2.4 MiB -> 363.0 KiB (14.7%)

$ xorriso -outdev demo.iso -zisofs by_magic=v2 -map tree.zf/ /

$ zisofs2 iso ls demo.iso
mode                size      recorded zisofs     name
drwxr-xr-x          2048          2048 -          /
-rw-r--r--       2228894         71663 zlib/128k  /log.txt
-rw-r--r--        300000        300000 -          /random.bin

$ zisofs2 iso info demo.iso
volume id      ISOIMAGE
image size     832.0 KiB (851968 bytes)
rock ridge     yes   joliet no
el torito      none
objects        0 directories, 0 symbolic links, 0 special files
plain files    1 (293.0 KiB)
zisofs files   format           files        stored     uncompressed   ratio
               zlib/128k            1      70.0 KiB          2.1 MiB   3.2%
               total                1      70.0 KiB          2.1 MiB   3.2%
```

`random.bin` is random data. It did not shrink, so it is stored as it was.

## Installation

Each [release](https://github.com/vk496/zisofs2-tools/releases) has one archive per platform. Every archive holds the program, a manual page, shell completions and the specification.

| Platform | Archive | Commands |
|---|---|---|
| Linux x86_64, aarch64 | `.tar.gz`, statically linked (musl), runs on any distribution | all |
| FreeBSD 14, x86_64 | `.tar.gz` | all but `mount` and `iso convert` |
| macOS, Apple silicon and Intel | `.tar.gz` | all but `mount` and `iso convert` |
| Windows, x86_64 and ARM64 | `.zip` | all but `mount` and `iso convert` |

`mount` and `iso convert` need FUSE and are part of the Linux builds only. `testvectors` and `iso convert` call `xorriso`, which has to be installed.

```sh
tar xzf zisofs2-v0.2.0-linux-x86_64.tar.gz
sudo install -m 755 zisofs2-v0.2.0-linux-x86_64/zisofs2 /usr/local/bin/
```

The macOS and Windows programs are not signed. macOS may refuse to start a downloaded copy until you run `xattr -d com.apple.quarantine zisofs2`; Windows SmartScreen asks for confirmation on the first start.

On Linux, `mount` calls `fusermount3` from the FUSE 3 package. Everything else works without it.

## Building

You need a Rust toolchain (1.85 or newer) and a C compiler. The compression libraries (libdeflate, liblzma, liblz4, libzstd) are built from bundled sources and linked statically.

```sh
cargo build --release
./target/release/zisofs2 --version
```

`zisofs2 mount` needs `fusermount3` at run time. To build without mount and convert, as is done for Windows, macOS and FreeBSD:

```sh
cargo build --release --no-default-features
```

For a static binary, add the musl target and build for it:

```sh
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc cargo build --release --target x86_64-unknown-linux-musl
```

## Commands

`zisofs2 help` and `zisofs2 help COMMAND` list every option.

**Files and trees**

| Command | What it does |
|---|---|
| `compress IN OUT` | Compress a file, or a directory tree that xorriso can then put into an image |
| `extract IN OUT` | Uncompress a file (`-` writes to standard output) or a tree |
| `verify PATH...` | Check files or trees against the specification and name the rule that is broken |
| `info FILE...` | Show the header fields; `--blocks` lists the block table |
| `bench PATH...` | Compare algorithms, block sizes and levels on your own data |

**Images**

| Command | What it does |
|---|---|
| `iso ls IMAGE [PATH]` | List an image with the compression state of each file |
| `iso info IMAGE` | Volume, El Torito boot setup, how many files are compressed and how; `--json` |
| `iso cat IMAGE PATH` | Write one file of an image to standard output |
| `iso extract IMAGE PATH DEST` | Extract a file or tree; `--raw` keeps files compressed |
| `iso verify IMAGE` | Check every compressed file of an image |
| `iso convert IN.iso OUT.iso` | Write a copy with another algorithm, block size or level, or none |
| `mount SOURCE MOUNTPOINT` | Mount a compressed tree or an image read-only through FUSE |

**Development**

| Command | What it does |
|---|---|
| `testvectors DIR` | Write valid and damaged images for testing another reader |
| `completions SHELL` | Print a shell completion script |
| `man` | Print the manual page |

## Making a compressed image

```sh
zisofs2 compress my_tree/ my_tree.zf/
xorriso -outdev image.iso -zisofs by_magic=v2 -map my_tree.zf/ /
```

A file is stored compressed only if that saves at least one 2048-byte block of the image. All others are copied unchanged.

Options of `compress`:

```text
-a zlib|xz|lz4|zstd|lzip|lzo   algorithm (default zlib)
-b 32k ... 1m          block size (default 128k)
-l N                   level: zlib 1-12 (9), xz 0-9 (6), lz4 1-12 (9), zstd 1-22 (19),
                       lzip 0-9 (6); lzo has one level
--legacy               zisofs version 1 (zlib, up to 128k, below 4 GiB)
```

### Who can read what

State of December 2026.

| | zlib | xz, LZ4, Zstandard, LZO | lzip |
|---|---|---|---|
| `zisofs2` (this program) | yes | yes | yes |
| xorriso / libisofs 1.5.4 to 1.5.8 | yes | no: the file appears compressed, or the import of the tree fails | no: import of the tree fails |
| Linux kernel | version 1 only | no | no |

LZ4 and LZO have no checksum of their own. In zisofs2 their units end with a CRC-32 of the original block, so that damage is noticed (see the specification). Use the default (zlib) unless you know every reader of the image. For images that Linux has to mount, use `--legacy` together with `-zisofs by_magic=on` in xorriso.

`zisofs2 bench` shows which parameters pay off for your data. On 2.1 MiB of repetitive text it reports:

```text
algo    block level         stored   ratio   compress decompress
zlib     128k     9          71663    3.2%     325 M/s     886 M/s
zstd     128k    19          31540    1.4%      19 M/s     858 M/s
zstd       1m    19          24913    1.1%       3 M/s    2214 M/s
lzip     256k     6          16593    0.7%      19 M/s    1012 M/s
```

The speeds depend on the machine, and the table shows four of the twelve rows.

## Converting an image

```sh
zisofs2 iso convert old.iso new.iso -a xz -b 256k        # other algorithm
zisofs2 iso convert old.iso new.iso -a zlib --legacy     # for the Linux kernel of today
zisofs2 iso convert old.iso plain.iso -a none            # uncompress everything
zisofs2 iso convert old.iso new.iso -a lzip -n           # dry run: what would it save?
```

The files are compressed again, and xorriso builds the new image from a FUSE view of the old one. No copy of the tree is written to disk, only the newly compressed files, in a spool directory next to the output. xorriso carries over the volume attributes, the El Torito boot setup, the hybrid MBR/GPT and appended partitions. Afterwards the program checks that every file has the planned form and that its content equals the old content.

Files that boot loaders read stay uncompressed unless you pass `--compress-boot`:

- El Torito images
- everything below `/boot`, `/isolinux`, `/syslinux`, `/EFI`, `/loader` and `/limine`
- files named `vmlinuz*`, `initrd*`, `initramfs*`, `*.efi`, `*.c32`, `ldlinux.*` and `memtest*`

`--exclude PATTERN` adds to this list (a pattern containing "/" is compared with the whole path) and `--include PATTERN` removes from it. A file that already has the wanted algorithm and block size is kept as it is, unless `--level` or `--recompress` is given.

Not carried over: hard links (each name becomes its own file), device files, FIFOs, extended attributes and ACLs, UDF and HFS+ trees. The program says so when it meets them. It needs xorriso 1.5.4 or newer and FUSE.

## Reading images

```sh
zisofs2 iso ls image.iso
zisofs2 iso verify image.iso
zisofs2 iso extract image.iso / out_dir/
mkdir mnt && zisofs2 mount image.iso mnt      # stop with Ctrl-C or fusermount3 -u mnt
```

The image reader understands Rock Ridge names and attributes, symbolic links, relocated directories, files with several extents (4 GiB and more) and both zisofs versions. `--superblock N` selects an older session of a multi-session image.

If the ZF entry of a file cannot be used, for example because it names an algorithm without a specification, the file is presented as recorded and a warning is printed. A file with a valid entry but damaged content produces an error and never its raw bytes. The specification demands both behaviours.

## Testing another reader

```sh
zisofs2 testvectors vectors/
```

This writes 38 small images and `MANIFEST.tsv`. The images contain valid files of every algorithm and block size, entries that a reader cannot use (rules N4 to N8) and damaged files (D2 to D7, D10). For each `/data` the manifest says whether the reader must deliver its content (with size and CRC-32), present the recorded bytes, or fail. The expectations come from this program; the zlib images were also checked against xorriso.

## Exit status

| Code | Meaning |
|---|---|
| 0 | success |
| 1 | at least one file failed (damaged or unreadable) |
| 2 | the command could not be carried out at all |

## Development

```sh
cargo test --release
```

The tests check interoperability with `xorriso`, `lzip`, `zstd` and `python3` where they are installed and skip those parts otherwise. CI also runs `cargo fmt --check` and `cargo clippy -- -D warnings`.

| Path | Content |
|---|---|
| `crates/zisofs2` | the library: format, codecs, reader, writer, ISO 9660 reader |
| `crates/zisofs2-cli` | the program |
| `docs/` | design notes |

The Python program `mkzftree2`, an earlier proof of concept, was removed from the tree and is still in the git history.

## License

GPL-3.0-or-later, see [LICENSE](LICENSE).
