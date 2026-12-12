//! Estrazione di file e cartelle sul disco, con nomi resi sicuri per Windows.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::iso::write::copy_content;
use crate::model::{Dir, File};

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Un nome di file valido su Windows e Linux, senza separatori né `..`.
pub fn safe_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let s = s.trim_end_matches([' ', '.']).to_string();
    if s.is_empty() {
        return "_".into();
    }
    let stem = s.split('.').next().unwrap_or("").to_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        format!("_{s}")
    } else {
        s
    }
}

fn unique_in(used: &mut HashSet<String>, name: String) -> String {
    let mut cand = name.clone();
    let mut n = 1usize;
    while !used.insert(cand.to_lowercase()) {
        n += 1;
        cand = match name.rsplit_once('.') {
            Some((a, e)) if !a.is_empty() => format!("{a} ({n}).{e}"),
            _ => format!("{name} ({n})"),
        };
        if n > 100_000 {
            break;
        }
    }
    cand
}

/// Esito di un'estrazione.
#[derive(Debug, Default)]
pub struct Extracted {
    pub files: usize,
    pub errors: Vec<String>,
}

pub fn extract_file(
    file: &File,
    dest: &Path,
    done: &mut u64,
    total: u64,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<()> {
    let mut out = std::io::BufWriter::new(std::fs::File::create(dest)?);
    let r = copy_content(
        &file.content,
        file.size,
        &file.name,
        &mut out,
        done,
        total,
        progress,
    );
    out.flush()?;
    if r.is_err() {
        drop(out);
        let _ = std::fs::remove_file(dest);
    }
    r
}

/// Estrae il contenuto di `dir` dentro `dest` (creata se manca).
pub fn extract_dir(
    dir: &Dir,
    dest: &Path,
    done: &mut u64,
    total: u64,
    progress: &mut dyn FnMut(u64, u64) -> bool,
    report: &mut Extracted,
) -> Result<()> {
    std::fs::create_dir_all(dest)?;
    let mut used: HashSet<String> = HashSet::new();
    for sub in &dir.dirs {
        let name = unique_in(&mut used, safe_name(&sub.name));
        let target: PathBuf = dest.join(name);
        extract_dir(sub, &target, done, total, progress, report)?;
    }
    for f in &dir.files {
        let name = unique_in(&mut used, safe_name(&f.name));
        match extract_file(f, &dest.join(&name), done, total, progress) {
            Ok(()) => report.files += 1,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(e) => report.errors.push(format!("{}: {e}", f.name)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_made_safe() {
        assert_eq!(safe_name("a:b?.txt"), "a_b_.txt");
        assert_eq!(safe_name(".."), "_");
        assert_eq!(safe_name("..\\..\\x"), ".._.._x");
        assert_eq!(safe_name("nul.txt"), "_nul.txt");
        assert_eq!(safe_name("fine. "), "fine");
        assert_eq!(safe_name(""), "_");
        assert!(!safe_name("../../etc/passwd").contains('/'));
    }

    #[test]
    fn clashing_names_get_a_number() {
        let mut u = HashSet::new();
        assert_eq!(unique_in(&mut u, "a.txt".into()), "a.txt");
        assert_eq!(unique_in(&mut u, "A.TXT".into()), "A (2).TXT");
        assert_eq!(unique_in(&mut u, "dir".into()), "dir");
        assert_eq!(unique_in(&mut u, "dir".into()), "dir (2)");
    }
}
