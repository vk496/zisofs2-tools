# zisofs2 user-space tool in Rust: design

Date: 2026-12-10. Status: **implemented** (see "As built" at the end). The design
was written by the assistant; the user set the scope
("it should do all. Any other feature is also welcome") and accepted Rust as the
language. Everything marked "my call" was decided by the assistant and can change.

## Intent

A reference-quality user-space implementation of `zisofs2_format.txt`
(Revision 2.1-draft1) that replaces the Python proof of concept. Today nothing but
xorriso can read a zisofs2 file; this tool closes that gap and doubles as the
conformance checker for the spec and for the future kernel reader.

## Goals

- Compress a file or a directory tree into zisofs2 files that `xorriso -zisofs
  by_magic=v2` imports, and uncompress them again.
- Read zisofs2 (and zisofs v1) files directly out of ISO 9660 images: list, cat,
  extract.
- Mount a compressed tree or an ISO image read-only through FUSE with transparent
  decompression.
- Verify: check a file, tree or image against every reader rule of the spec and
  name the violated rule (`[D6]/[P1]`, `[N7]`, ...).
- Algorithms 1 (zlib), 4 (Zstandard) and 6 (lzip), block sizes 32 KiB to 1 MiB,
  `@hdr_crc`, version 1 read and write.

## Non-goals

- Writing ISO images. xorriso does that.
- Algorithms the spec leaves unspecified (XZ, LZ4, Bzip2).
- Compatibility with the Python tool's command line.

## Anti-goals

- Accepting input the spec calls damaged, or silently presenting damaged data.
- Memory use that grows with the declared file size (spec: readers MUST have a limit).

## Approaches considered

1. **Rust workspace: library crate + CLI crate (chosen).** The library holds the
   format, codecs, reader, writer, ISO parser and tree operations; the CLI and the
   FUSE layer are thin. The library is what a future C interface or fuzz target
   wraps.
2. Single binary crate. Less ceremony, but nothing reusable for other projects.
3. Go. Rejected earlier: full-strength Zstandard and LZMA encoders need cgo.

## Design (my calls unless noted)

- **Location:** this repository, Cargo workspace at the root: `crates/zisofs2`
  (library) and `crates/zisofs2-cli` (binary `zisofs2`). The Python code stays until
  the Rust tool passes its interoperability tests, then it is removed (the user
  agreed to discard it).
- **Licence:** GPL-3.0-or-later, as the repository.
- **Codec back ends:** libdeflate for zlib streams (3 to 5 % smaller than zlib -9 in
  the project's benchmark, same format); libzstd through `zstd-safe`; liblzma's raw
  LZMA1 coder wrapped in lzip member framing (verified: `lzip` reads our members and
  we read `lzip`'s, same sizes as `lzip -9`). All three are built from bundled source
  and linked statically, so the binary has no codec dependencies at run time.
- **Reader:** works on any source that can be read at an offset (file, memory, a file
  inside an ISO image). Header tests before the first byte is delivered; pointers and
  blocks are tested when used. The whole pointer array is loaded and `@hdr_crc`
  verified only when it is at most 16 MiB; larger arrays are read in pieces.
  A small cache of decoded blocks serves sequential reads.
- **Writer:** compresses blocks in parallel (rayon), writes them in order, then seeks
  back to write header, pointers and `@hdr_crc`. Needs a seekable output.
  All-zero blocks get stored length 0. Refuses a block that exceeds the spec bound.
- **Tree compression:** a file is stored as zisofs2 only if that saves at least one
  2048-byte logical block (what libisofs does); otherwise it is copied unchanged.
  Never produces a zisofs2 file longer than the original.
- **Defaults:** zlib, 128 KiB blocks (libisofs's zisofs2 default), level 9 of 12 for
  zlib, 19 for Zstandard, 6 for lzip.
- **ISO reader:** own minimal ISO 9660 + SUSP/Rock Ridge parser (PVD, directories,
  NM names, PX modes, SL symlinks, CE continuation areas, CL/RE relocation,
  multi-extent files, ZF/Z2). Existing crates do not handle ZF and multi-extent.
- **Errors:** two classes as in the spec: "not zisofs2 for this reader" and "damaged",
  each carrying the rule number.
- **Commands:** `compress`, `extract`, `verify`, `info`, `iso ls|cat|extract|verify`,
  `mount`.

## Milestones

1. Library core (format, codecs, reader, writer) and `compress`, `extract`, `verify`,
   `info` for files and trees; tests with the spec's example files, damaged variants
   and xorriso round trips.
2. ISO reader and the `iso` commands; tests against images made by xorriso at all six
   block sizes.
3. FUSE `mount` for trees and images.
4. README, removal of the Python code.

## Left for later

C interface for other projects, fuzz targets (`cargo-fuzz`), packaging.

## As built (2026-12-10)

All four milestones are done; `cargo test --release` runs 28 tests.

Differences from the design above:

- Tree operations (`compress`, `extract`, `verify` on directories) live in the CLI
  crate, not in the library. The library has no directory walking.
- zlib level range is 1 to 12 (libdeflate), default 9. lzip levels 6 to 9 give the
  same result, because the dictionary never exceeds the block size.
- The pointer array is held in memory up to 16 MiB; larger ones are read pointer by
  pointer through the page cache instead of "in pieces" with an own cache.
- The writer needs the input size in advance and writes pointers batch by batch, so
  its memory use does not grow with the file size.
- `mount` takes a snapshot of a directory tree: files added later are not seen.
- Minimum Rust version is 1.85 (set by dependencies), not 1.80.
- A file with several File Sections whose ZF entries differ is treated as "not a
  zisofs2 file for this reader" and reported under [N2]. The specification demands
  equal entries from writers but names no reader test for this case.

Not built: C interface, fuzz targets (an ad-hoc mutation run of 5500 images found
no crash or hang), packaging, sparse-aware reading of input files.
