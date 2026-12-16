//! Glob patterns for paths inside of an image.
//!
//! `*` matches any run of characters except '/', `**` any run including
//! '/', `?` one character except '/'. A pattern without '/' is compared with
//! the file name at any depth, one with '/' with the whole path ("/boot/*").
//! A pattern also matches everything below a directory which it matches.

fn rec(p: &[u8], t: &[u8]) -> bool {
    match p.first() {
        None => t.is_empty(),
        Some(b'*') => {
            let double = p.get(1) == Some(&b'*');
            let rest = if double { &p[2..] } else { &p[1..] };
            for i in 0..=t.len() {
                if rec(rest, &t[i..]) {
                    return true;
                }
                if !double && t.get(i) == Some(&b'/') {
                    break;
                }
            }
            false
        }
        Some(b'?') => t.first().is_some_and(|&c| c != b'/') && rec(&p[1..], &t[1..]),
        Some(&c) => t.first() == Some(&c) && rec(&p[1..], &t[1..]),
    }
}

/// Whether `pattern` matches `path` (which starts with '/') or one of its
/// parent directories.
pub fn matches(pattern: &str, path: &[u8]) -> bool {
    let p = pattern.as_bytes();
    let absolute = p.contains(&b'/');
    // Candidates: the whole path, and every parent directory of it.
    let mut ends: Vec<usize> = path
        .iter()
        .enumerate()
        .filter(|&(i, &c)| c == b'/' && i > 0)
        .map(|(i, _)| i)
        .collect();
    ends.push(path.len());
    for end in ends {
        let candidate = &path[..end];
        if absolute {
            let want = if p.first() == Some(&b'/') {
                p.to_vec()
            } else {
                [b"/".as_slice(), p].concat()
            };
            if rec(want.strip_suffix(b"/").unwrap_or(&want), candidate) {
                return true;
            }
        } else {
            let name = candidate.rsplit(|&c| c == b'/').next().unwrap_or(candidate);
            if rec(p, name) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn globs() {
        assert!(matches("/boot/**", b"/boot/grub/grub.cfg"));
        assert!(matches("/boot", b"/boot/grub/grub.cfg"));
        assert!(matches("/boot/", b"/boot/vmlinuz"));
        assert!(!matches("/boot", b"/bootx/a"));
        assert!(matches("vmlinuz*", b"/casper/vmlinuz.efi"));
        assert!(matches("*.efi", b"/EFI/boot/bootx64.efi"));
        assert!(!matches("*.efi", b"/data/efi/readme"));
        assert!(matches("/data/*.txt", b"/data/a.txt"));
        assert!(!matches("/data/*.txt", b"/data/sub/a.txt"));
        assert!(matches("/data/**.txt", b"/data/sub/a.txt"));
        assert!(matches("a?c", b"/x/abc"));
        assert!(!matches("a?c", b"/x/a/c"));
        assert!(matches("docs", b"/usr/share/docs/a/b"));
    }
}
