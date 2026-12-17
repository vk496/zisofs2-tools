//! Commands which tell about images and about the choice of parameters:
//! \`iso info\` and \`bench\`.

use crate::isocmd::open_image;
use crate::util::*;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{Cursor, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;
use walkdir::WalkDir;
use zisofs2::iso::{Compression, Kind};
use zisofs2::{compress, Algorithm, Reader, Version, WriteOptions};

#[derive(Default)]
struct Group {
    files: u64,
    stored: u64,
    size: u64,
}

fn json_str(s: &str) -> String {
    let mut o = String::from("\"");
    for ch in s.chars() {
        match ch {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

pub fn cmd_iso_info(image: &Path, json: bool, superblock: Option<u64>) -> CliResult<bool> {
    let img = open_image(image, superblock)?;
    let (mut dirs, mut links, mut specials, mut plain, mut unusable) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut plain_bytes = 0u64;
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    img.walk(img.root(), |_, node| {
        match &node.kind {
            Kind::Directory => dirs += 1,
            Kind::Symlink(_) => links += 1,
            Kind::Special => specials += 1,
            Kind::File => match &node.compression {
                Compression::None => {
                    plain += 1;
                    plain_bytes += node.recorded_size();
                }
                Compression::Unusable { .. } => {
                    unusable += 1;
                    plain_bytes += node.recorded_size();
                }
                Compression::Zisofs(p) => {
                    let key = format!(
                        "{}{}/{}",
                        if p.version == Version::V1 { "v1:" } else { "" },
                        p.alg.name(),
                        block_size_name(p.shift)
                    );
                    let g = groups.entry(key).or_default();
                    g.files += 1;
                    g.stored += node.recorded_size();
                    g.size += p.size;
                }
            },
        }
        Ok(true)
    })
    .map_err(|e| e.to_string())?;
    dirs -= 1; // the root
    let total = std::fs::metadata(image).map(|m| m.len()).unwrap_or(0);
    let boots = img.boot_images();
    if json {
        let g: Vec<String> = groups
            .iter()
            .map(|(k, g)| {
                format!(
                    "{{\"format\":{},\"files\":{},\"stored\":{},\"size\":{}}}",
                    json_str(k),
                    g.files,
                    g.stored,
                    g.size
                )
            })
            .collect();
        let b: Vec<String> = boots
            .iter()
            .map(|b| {
                format!(
                    "{{\"platform\":{},\"media\":{},\"bootable\":{},\"lba\":{},\"sectors\":{}}}",
                    b.platform, b.media, b.bootable, b.lba, b.sectors
                )
            })
            .collect();
        println!(
            "{{\"volume_id\":{},\"image_bytes\":{total},\"block_size\":{},\"rock_ridge\":{},\"joliet\":{},\"boot_catalog\":{},\"boot_images\":[{}],\"directories\":{dirs},\"symlinks\":{links},\"special\":{specials},\"plain_files\":{plain},\"plain_bytes\":{plain_bytes},\"unusable_zf\":{unusable},\"zisofs\":[{}]}}",
            json_str(img.volume_id()),
            img.block_size(),
            img.has_rock_ridge(),
            img.has_joliet(),
            img.boot_catalog().map_or("null".to_string(), |c| c.to_string()),
            b.join(","),
            g.join(",")
        );
        return Ok(true);
    }
    println!("volume id      {}", img.volume_id());
    println!("image size     {} ({total} bytes)", human(total));
    println!(
        "rock ridge     {}   joliet {}",
        if img.has_rock_ridge() { "yes" } else { "no" },
        if img.has_joliet() { "yes" } else { "no" }
    );
    match img.boot_catalog() {
        Some(c) => {
            println!("el torito      catalog at block {c}");
            for b in boots {
                let platform = match b.platform {
                    0 => "BIOS",
                    1 => "PowerPC",
                    2 => "Mac",
                    0xEF => "EFI",
                    _ => "other",
                };
                println!(
                    "               {platform} {}image at block {}, {} sectors",
                    if b.bootable { "" } else { "(not bootable) " },
                    b.lba,
                    b.sectors
                );
            }
        }
        None => println!("el torito      none"),
    }
    println!("objects        {dirs} directories, {links} symbolic links, {specials} special files");
    println!(
        "plain files    {plain} ({}){}",
        human(plain_bytes),
        if unusable > 0 {
            format!(", {unusable} with an unusable ZF entry")
        } else {
            String::new()
        }
    );
    if groups.is_empty() {
        println!("zisofs files   none");
    } else {
        println!("zisofs files   format           files        stored     uncompressed   ratio");
        let (mut fs, mut st, mut sz) = (0, 0, 0);
        for (k, g) in &groups {
            println!(
                "               {k:<14} {:>7} {:>13} {:>16}   {}",
                g.files,
                human(g.stored),
                human(g.size),
                percent(g.stored, g.size)
            );
            fs += g.files;
            st += g.stored;
            sz += g.size;
        }
        println!(
            "               {:<14} {fs:>7} {:>13} {:>16}   {}",
            "total",
            human(st),
            human(sz),
            percent(st, sz)
        );
    }
    Ok(true)
}

/// Splits "a,b,c".
fn list<T>(s: &str, parse: impl Fn(&str) -> Result<T, String>) -> CliResult<Vec<T>> {
    s.split(',')
        .filter(|x| !x.is_empty())
        .map(|x| parse(x.trim()))
        .collect()
}

pub struct BenchJob {
    pub inputs: Vec<PathBuf>,
    pub algorithms: String,
    pub block_sizes: String,
    pub levels: Option<String>,
    pub max_bytes: u64,
    pub json: bool,
}

pub fn cmd_bench(job: &BenchJob) -> CliResult<bool> {
    let algs = list(&job.algorithms, |a| {
        Algorithm::from_name(a)
            .ok_or_else(|| format!("'{a}' is not an algorithm: zlib, xz, lz4, zstd, lzip, lzo"))
    })?;
    let shifts = list(&job.block_sizes, parse_block_size)?;
    // Samples: files in the order found, until the budget is used.
    let mut samples: Vec<Vec<u8>> = Vec::new();
    let mut total = 0u64;
    for input in &job.inputs {
        for e in WalkDir::new(input).sort_by_file_name() {
            let e = e.map_err(|e| e.to_string())?;
            if !e.file_type().is_file() || total >= job.max_bytes {
                continue;
            }
            let data = ctx(std::fs::read(e.path()), "cannot read", e.path())?;
            let take = data.len().min((job.max_bytes - total) as usize);
            if take == 0 {
                continue;
            }
            total += take as u64;
            samples.push(data[..take].to_vec());
        }
    }
    if total == 0 {
        return Err("no data to compress".into());
    }
    let mut rows = Vec::new();
    for &alg in &algs {
        let levels: Vec<Option<u32>> = match &job.levels {
            Some(l) => list(l, |x| x.parse::<u32>().map(Some).map_err(|e| e.to_string()))?,
            None => vec![None],
        };
        for &shift in &shifts {
            for &level in &levels {
                let opts = WriteOptions {
                    version: Version::V2,
                    alg,
                    shift,
                    level,
                    header_check: true,
                };
                let eff = opts.validate().map_err(|e| e.to_string())?;
                let (mut stored, mut blocks_saved) = (0u64, 0u64);
                let mut kept: Vec<Vec<u8>> = Vec::new();
                let t0 = Instant::now();
                for s in &samples {
                    let mut out = Cursor::new(Vec::new());
                    let sum = compress(&mut s.as_slice(), s.len() as u64, &mut out, &opts)
                        .map_err(|e| e.to_string())?;
                    stored += sum.stored_len;
                    if sum.saves_blocks() {
                        blocks_saved += 1;
                    }
                    kept.push(out.into_inner());
                }
                let ct = t0.elapsed().as_secs_f64();
                let t1 = Instant::now();
                for k in kept {
                    let r = Reader::open(k).map_err(|e| e.to_string())?;
                    r.copy_to(&mut std::io::sink()).map_err(|e| e.to_string())?;
                }
                let dt = t1.elapsed().as_secs_f64();
                rows.push((alg, shift, eff, stored, blocks_saved, ct, dt));
            }
        }
    }
    let mb = total as f64 / (1 << 20) as f64;
    if job.json {
        let r: Vec<String> = rows
            .iter()
            .map(|(a, s, l, st, bs, ct, dt)| {
                format!(
                    "{{\"algorithm\":\"{}\",\"block_size\":{},\"level\":{l},\"input\":{total},\"stored\":{st},\"compress_mib_s\":{:.1},\"decompress_mib_s\":{:.1},\"files_saving_a_block\":{bs}}}",
                    a.name(),
                    1u64 << s,
                    mb / ct.max(1e-9),
                    mb / dt.max(1e-9)
                )
            })
            .collect();
        println!("[{}]", r.join(","));
        return Ok(true);
    }
    println!(
        "{} files, {} of input. Speeds are for this machine, all threads.",
        samples.len(),
        human(total)
    );
    println!(
        "{:<6} {:>6} {:>5} {:>14} {:>7} {:>10} {:>10}",
        "algo", "block", "level", "stored", "ratio", "compress", "decompress"
    );
    for (a, s, l, st, _, ct, dt) in &rows {
        println!(
            "{:<6} {:>6} {:>5} {:>14} {:>7} {:>7.0} M/s {:>7.0} M/s",
            a.name(),
            block_size_name(*s),
            l,
            st,
            percent(*st, total),
            mb / ct.max(1e-9),
            mb / dt.max(1e-9)
        );
    }
    Ok(true)
}

/// True for the algorithms which older libisofs refuse.
pub(crate) fn needs_disguise(alg: Algorithm) -> bool {
    !matches!(alg, Algorithm::Zlib | Algorithm::Zstd)
}

/// Older libisofs know only the algorithms 1 and 4. For the other ones the
/// view shows id 4 and libisofs writes a "ZD" entry. Both are changed back
/// inside of the new image.
pub(crate) fn restore_disguised(
    path: &Path,
    lzip: &HashMap<Vec<u8>, Algorithm>,
    superblock: Option<u64>,
) -> CliResult<()> {
    let img = open_image(path, superblock.filter(|_| false))?;
    let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut found = 0usize;
    let mut stack = vec![(img.root().clone(), Vec::<u8>::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for n in img.read_dir(&dir).map_err(|e| e.to_string())? {
            let mut p = prefix.clone();
            p.push(b'/');
            p.extend_from_slice(&n.name);
            if n.is_dir() {
                stack.push((n, p));
            } else if let Some(alg) = lzip.get(&p) {
                let Compression::Zisofs(params) = &n.compression else {
                    return Err(format!(
                        "{}: xorriso did not record the file as compressed",
                        String::from_utf8_lossy(&p)
                    ));
                };
                if params.alg != Algorithm::Zstd || n.zf_at.len() != n.extents.len() {
                    return Err(format!(
                        "{}: unexpected entry while restoring the algorithm",
                        String::from_utf8_lossy(&p)
                    ));
                }
                patches.push((n.extents[0].start + 10, vec![alg.id()]));
                for at in &n.zf_at {
                    patches.push((*at + 4, alg.code().to_vec()));
                }
                found += 1;
            }
        }
    }
    drop(img);
    if found != lzip.len() {
        return Err(format!(
            "{} files with a disguised algorithm expected in the new image, {found} found",
            lzip.len()
        ));
    }
    let mut f = File::options()
        .write(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    for (at, bytes) in patches {
        f.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
        f.write_all(&bytes).map_err(|e| e.to_string())?;
    }
    Ok(())
}
