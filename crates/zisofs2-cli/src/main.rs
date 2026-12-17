//! zisofs2: command line tool for zisofs2 compressed files, directory trees
//! and ISO 9660 images.

#[cfg(feature = "mount")]
mod convert;
mod extra;
#[cfg(feature = "mount")]
mod glob;
mod isocmd;
#[cfg(feature = "mount")]
mod mount;
mod tree;
mod util;
mod vectors;
#[cfg(feature = "mount")]
mod view;

use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
use std::process::ExitCode;
use zisofs2::{Algorithm, Version, WriteOptions};

#[derive(Parser)]
#[command(
    name = "zisofs2",
    version,
    about = "Transparent compression for ISO 9660 filesystems (zisofs2, zisofs)"
)]
struct Cli {
    /// Number of threads. Default: one per CPU.
    #[arg(short = 'j', long, global = true)]
    jobs: Option<usize>,
    /// Report each file.
    #[arg(short, long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum Alg {
    /// Algorithm 1, readable by every zisofs2 reader.
    Zlib,
    /// Algorithm 2, xz. Required of readers since revision 2.1.
    Xz,
    /// Algorithm 3, LZ4 block with CRC-32. Required of readers since revision 2.1.
    Lz4,
    /// Algorithm 4, Zstandard. Required of readers since revision 2.1.
    Zstd,
    /// Algorithm 6, lzip. Optional for readers.
    Lzip,
    /// Algorithm 7, LZO1X with CRC-32. Required of readers since revision 2.1.
    Lzo,
}

#[derive(Args)]
struct CompressArgs {
    /// File or directory to compress.
    input: PathBuf,
    /// Result: a file, or a directory which mirrors the input directory.
    output: PathBuf,
    /// Compression algorithm.
    #[arg(short, long, value_enum, default_value = "zlib")]
    algorithm: Alg,
    /// Block size: 32k, 64k, 128k, 256k, 512k, 1m.
    #[arg(short, long, default_value = "128k", value_parser = util::parse_block_size)]
    block_size: u8,
    /// Compression level: zlib 1-12 (default 9), xz 0-9 (6), lz4 1-12 (9),
    /// zstd 1-22 (19), lzip 0-9 (6), lzo has one level.
    #[arg(short, long)]
    level: Option<u32>,
    /// Write zisofs version 1: zlib, blocks up to 128k, files below 4 GiB.
    #[arg(long)]
    legacy: bool,
    /// Do not record the check value of header and block pointers.
    #[arg(long)]
    no_header_check: bool,
    /// In a tree, compress every file, even if that saves no 2048 byte block.
    #[arg(short, long)]
    force: bool,
    /// Replace existing output files.
    #[arg(short, long)]
    overwrite: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Compress a file, or a directory tree for `xorriso -zisofs by_magic=v2`.
    Compress(CompressArgs),
    /// Uncompress a file ("-" writes to standard output) or a directory tree.
    Extract {
        input: PathBuf,
        output: PathBuf,
        /// Replace existing output files.
        #[arg(short, long)]
        overwrite: bool,
    },
    /// Check files or trees against every rule of the specification.
    Verify {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Show the header of compressed files.
    Info {
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// List all blocks.
        #[arg(long)]
        blocks: bool,
    },
    /// Compare algorithms, block sizes and levels on your own data.
    Bench {
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// Algorithms, comma separated.
        #[arg(short, long, default_value = "zlib,xz,lz4,zstd,lzip,lzo")]
        algorithms: String,
        /// Block sizes, comma separated.
        #[arg(short, long, default_value = "64k,128k,256k,1m")]
        block_sizes: String,
        /// Levels, comma separated (default: the default of each algorithm).
        #[arg(short, long)]
        levels: Option<String>,
        /// Use at most this much input, in MiB.
        #[arg(long, default_value_t = 256)]
        max_mib: u64,
        /// Machine readable output.
        #[arg(long)]
        json: bool,
    },
    /// Write a corpus of valid and damaged images for testing other readers.
    Testvectors {
        /// Directory to fill.
        dir: PathBuf,
        /// The xorriso program.
        #[arg(long, default_value = "xorriso")]
        xorriso: String,
    },
    /// Print a completion script for a shell.
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Print the manual page (roff) to standard output.
    Man,
    /// Read ISO 9660 images.
    Iso {
        /// Block number of the volume descriptors, for older sessions.
        #[arg(long, global = true)]
        superblock: Option<u64>,
        #[command(subcommand)]
        command: IsoCommand,
    },
    /// Mount a compressed tree or an ISO image read-only, uncompressed.
    #[cfg(feature = "mount")]
    Mount {
        /// Directory tree or ISO image.
        source: PathBuf,
        mountpoint: PathBuf,
        /// Block number of the volume descriptors of an image.
        #[arg(long)]
        superblock: Option<u64>,
        /// Let other users access the mount (needs user_allow_other in /etc/fuse.conf).
        #[arg(long)]
        allow_other: bool,
    },
}

#[cfg(feature = "mount")]
#[derive(Clone, Copy, ValueEnum)]
enum ConvAlg {
    /// Uncompress every file.
    None,
    Zlib,
    Xz,
    Lz4,
    Zstd,
    Lzip,
    Lzo,
}

#[cfg(feature = "mount")]
#[derive(Args)]
struct ConvertArgs {
    /// The image to read.
    input: PathBuf,
    /// The new image.
    output: PathBuf,
    /// Algorithm of the new image; "none" uncompresses everything.
    #[arg(short, long, value_enum, default_value = "zlib")]
    algorithm: ConvAlg,
    /// Block size: 32k, 64k, 128k, 256k, 512k, 1m.
    #[arg(short, long, default_value = "128k", value_parser = util::parse_block_size)]
    block_size: u8,
    /// Compression level: zlib 1-12 (default 9), xz 0-9 (6), lz4 1-12 (9),
    /// zstd 1-22 (19), lzip 0-9 (6), lzo has one level.
    /// Files which have the wanted algorithm and block size are else kept.
    #[arg(short, long)]
    level: Option<u32>,
    /// Write zisofs version 1: zlib, blocks up to 128k, files below 4 GiB.
    /// This is what the Linux kernel can read today.
    #[arg(long)]
    legacy: bool,
    /// Do not record the check value of header and block pointers.
    #[arg(long)]
    no_header_check: bool,
    /// Compress files again even if they have the wanted format already.
    #[arg(long)]
    recompress: bool,
    /// Compress only files which are compressed in the old image; the others
    /// stay as they are.
    #[arg(long)]
    only_compressed: bool,
    /// Compress every file, even if that saves no 2048 byte block.
    #[arg(short, long)]
    force: bool,
    /// Leave matching files uncompressed. A pattern with "/" is compared
    /// with the path ("/docs/*.txt"), one without with the file name
    /// ("*.jpg"). May be given several times.
    #[arg(long = "exclude", value_name = "PATTERN")]
    excludes: Vec<String>,
    /// Compress only matching files.
    #[arg(long = "include", value_name = "PATTERN")]
    includes: Vec<String>,
    /// Also compress boot images, kernels, initrds and files below /boot,
    /// /isolinux, /EFI and the like, which are left alone by default because
    /// boot loaders cannot read zisofs.
    #[arg(long)]
    compress_boot: bool,
    /// Where the compressed files are kept until the image is written.
    /// Default: next to the output. Needs about as much space as the new
    /// compressed files.
    #[arg(long, value_name = "DIR")]
    spool_dir: Option<PathBuf>,
    /// Compress to find out the result, write nothing.
    #[arg(short = 'n', long)]
    dry_run: bool,
    /// Replace an existing output file.
    #[arg(short, long)]
    overwrite: bool,
    /// Do not compare the content of the new image with the old one.
    #[arg(long)]
    no_verify: bool,
    /// The xorriso program.
    #[arg(long, default_value = "xorriso", value_name = "PROGRAM")]
    xorriso: String,
    /// An additional argument for xorriso, put before the final -commit
    /// (e.g. --xorriso-arg=-volid --xorriso-arg=NAME). May be repeated.
    #[arg(long = "xorriso-arg", value_name = "ARG", allow_hyphen_values = true)]
    xorriso_args: Vec<String>,
}

#[derive(Subcommand)]
enum IsoCommand {
    /// Describe an image: volume, boot setup, and how much is compressed how.
    Info {
        image: PathBuf,
        /// Machine readable output.
        #[arg(long)]
        json: bool,
    },
    /// Write a copy of an image with other compression: other algorithm,
    /// block size or level, or none. Needs xorriso and FUSE.
    #[cfg(feature = "mount")]
    Convert(ConvertArgs),
    /// List files with their compression state.
    Ls {
        image: PathBuf,
        #[arg(default_value = "/")]
        path: String,
    },
    /// Write the content of a file to standard output.
    Cat {
        image: PathBuf,
        path: String,
        /// The recorded bytes, without decompression.
        #[arg(long)]
        raw: bool,
    },
    /// Extract a file or a tree.
    Extract {
        image: PathBuf,
        /// What to extract.
        path: String,
        dest: PathBuf,
        /// Keep compressed files compressed, e.g. to feed them to xorriso again.
        #[arg(long)]
        raw: bool,
        /// Replace existing output files.
        #[arg(short, long)]
        overwrite: bool,
    },
    /// Check every compressed file of the image.
    Verify { image: PathBuf },
}

fn run(cli: Cli) -> util::CliResult<bool> {
    let verbose = cli.verbose;
    match cli.command {
        Command::Compress(a) => {
            let options = WriteOptions {
                version: if a.legacy { Version::V1 } else { Version::V2 },
                alg: match a.algorithm {
                    Alg::Zlib => Algorithm::Zlib,
                    Alg::Xz => Algorithm::Xz,
                    Alg::Lz4 => Algorithm::Lz4,
                    Alg::Zstd => Algorithm::Zstd,
                    Alg::Lzip => Algorithm::Lzip,
                    Alg::Lzo => Algorithm::Lzo,
                },
                shift: a.block_size,
                level: a.level,
                header_check: !a.no_header_check,
            };
            let job = tree::CompressJob {
                options,
                force: a.force,
                overwrite: a.overwrite,
                verbose,
            };
            tree::cmd_compress(&a.input, &a.output, &job)
        }
        Command::Extract {
            input,
            output,
            overwrite,
        } => tree::cmd_extract(&input, &output, overwrite, verbose),
        Command::Verify { paths } => tree::cmd_verify(&paths, verbose),
        Command::Bench {
            inputs,
            algorithms,
            block_sizes,
            levels,
            max_mib,
            json,
        } => extra::cmd_bench(&extra::BenchJob {
            inputs,
            algorithms,
            block_sizes,
            levels,
            max_bytes: max_mib << 20,
            json,
        }),
        Command::Testvectors { dir, xorriso } => vectors::cmd_vectors(&dir, &xorriso),
        Command::Completions { shell } => {
            use clap::CommandFactory;
            clap_complete::generate(
                shell,
                &mut Cli::command(),
                "zisofs2",
                &mut std::io::stdout(),
            );
            Ok(true)
        }
        Command::Man => {
            use clap::CommandFactory;
            clap_mangen::Man::new(Cli::command())
                .render(&mut std::io::stdout())
                .map_err(|e| e.to_string())?;
            Ok(true)
        }
        Command::Info { files, blocks } => tree::cmd_info(&files, blocks),
        Command::Iso {
            superblock,
            command,
        } => match command {
            #[cfg(feature = "mount")]
            IsoCommand::Convert(a) => {
                let target = match a.algorithm {
                    ConvAlg::None => None,
                    alg => Some(WriteOptions {
                        version: if a.legacy { Version::V1 } else { Version::V2 },
                        alg: match alg {
                            ConvAlg::Xz => Algorithm::Xz,
                            ConvAlg::Lz4 => Algorithm::Lz4,
                            ConvAlg::Zstd => Algorithm::Zstd,
                            ConvAlg::Lzip => Algorithm::Lzip,
                            ConvAlg::Lzo => Algorithm::Lzo,
                            _ => Algorithm::Zlib,
                        },
                        shift: a.block_size,
                        level: a.level,
                        header_check: !a.no_header_check,
                    }),
                };
                convert::cmd_convert(&convert::ConvertJob {
                    input: a.input,
                    output: a.output,
                    superblock,
                    target,
                    level_given: a.level.is_some(),
                    recompress: a.recompress,
                    only_compressed: a.only_compressed,
                    force: a.force,
                    excludes: a.excludes,
                    includes: a.includes,
                    compress_boot: a.compress_boot,
                    spool_dir: a.spool_dir,
                    dry_run: a.dry_run,
                    overwrite: a.overwrite,
                    verify: !a.no_verify,
                    xorriso: a.xorriso,
                    xorriso_args: a.xorriso_args,
                    verbose,
                })
            }
            IsoCommand::Info { image, json } => extra::cmd_iso_info(&image, json, superblock),
            IsoCommand::Ls { image, path } => isocmd::cmd_ls(&image, &path, superblock),
            IsoCommand::Cat { image, path, raw } => isocmd::cmd_cat(&image, &path, raw, superblock),
            IsoCommand::Extract {
                image,
                path,
                dest,
                raw,
                overwrite,
            } => isocmd::cmd_extract(&image, &path, &dest, raw, overwrite, verbose, superblock),
            IsoCommand::Verify { image } => isocmd::cmd_verify(&image, verbose, superblock),
        },
        #[cfg(feature = "mount")]
        Command::Mount {
            source,
            mountpoint,
            superblock,
            allow_other,
        } => mount::cmd_mount(&source, &mountpoint, superblock, allow_other),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Some(n) = cli.jobs {
        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(n.max(1))
            .build_global();
    }
    match run(cli) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("zisofs2: {e}");
            ExitCode::from(2)
        }
    }
}
