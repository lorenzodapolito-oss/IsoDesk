//! Lettura di un'immagine ISO 9660 (Joliet, Rock Ridge «NM» ed El Torito).
//!
//! Ogni numero letto dall'immagine è considerato ostile: nessun indice diretto, nessun
//! allocamento senza limite, cartelle a catena rilevate con l'elenco degli extent visitati.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{from_civil, le16, le32, udf, SECTOR};
use crate::error::{Error, Result};
use crate::model::{
    join_path, BootEntry, BootImage, Content, Dir, File, Image, MAX_DEPTH, MAX_ENTRIES,
};

const MAX_DIR_BYTES: u64 = 64 << 20;
const MAX_DESCRIPTORS: u64 = 64;

#[derive(Clone, Copy, Debug)]
pub struct ReadOptions {
    /// Usa l'albero Joliet se presente (nomi lunghi e Unicode).
    pub use_joliet: bool,
    /// Legge anche il volume UDF (immagini di Windows e DVD) e lo preferisce se ha più file.
    pub use_udf: bool,
}

impl Default for ReadOptions {
    fn default() -> Self {
        ReadOptions {
            use_joliet: true,
            use_udf: true,
        }
    }
}

#[derive(Debug)]
pub struct Parsed {
    pub image: Image,
    /// Avvisi (voci saltate, file troncati…).
    pub notes: Vec<String>,
    pub used_joliet: bool,
    pub used_udf: bool,
}

struct IsoPart {
    label: String,
    root: Dir,
    file_at: HashMap<u64, String>,
    boot_cat: Option<u64>,
    notes: Vec<String>,
    used_joliet: bool,
}

pub fn open(path: &Path, opts: ReadOptions) -> Result<Parsed> {
    let mut f = std::fs::File::open(path)?;
    parse(&mut f, Arc::new(path.to_path_buf()), opts)
}

fn read_at<R: Read + Seek>(r: &mut R, offset: u64, len: usize) -> Result<Vec<u8>> {
    r.seek(SeekFrom::Start(offset))?;
    let mut v = vec![0u8; len];
    r.read_exact(&mut v)
        .map_err(|_| Error::msg("L'immagine è troncata o danneggiata"))?;
    Ok(v)
}

struct Desc {
    data: Vec<u8>,
}

fn date_of(rec: &[u8]) -> i64 {
    let g = |i: usize| i64::from(rec.get(i).copied().unwrap_or(0));
    let (m, d) = (g(1).clamp(1, 12), g(2).clamp(1, 31));
    let local = from_civil(
        1900 + g(0),
        u32::try_from(m).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
        u32::try_from(g(3).clamp(0, 23)).unwrap_or(0),
        u32::try_from(g(4).clamp(0, 59)).unwrap_or(0),
        u32::try_from(g(5).clamp(0, 59)).unwrap_or(0),
    );
    let off = i64::from(rec.get(6).copied().unwrap_or(0) as i8);
    local - off * 900
}

pub(crate) fn clean_name(raw: &str) -> Option<String> {
    let s: String = raw
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let s = s.trim_end_matches(['\0']).to_string();
    if s.is_empty() || s == "." || s == ".." {
        None
    } else {
        Some(s.chars().take(255).collect())
    }
}

fn decode_joliet(id: &[u8]) -> String {
    let units: Vec<u16> = id
        .chunks_exact(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

/// Nome Rock Ridge («NM») nell'area di sistema di un record, se c'è.
pub fn rock_ridge_name(su: &[u8]) -> Option<String> {
    let mut at = 0usize;
    let mut name: Vec<u8> = Vec::new();
    let mut found = false;
    while at + 4 <= su.len() {
        let len = usize::from(*su.get(at + 2)?);
        if len < 4 || at + len > su.len() {
            break;
        }
        if su.get(at..at + 2) == Some(b"NM") && len >= 5 {
            found = true;
            let flags = *su.get(at + 4)?;
            if flags & 0x06 == 0 {
                name.extend_from_slice(su.get(at + 5..at + len)?);
            }
            if flags & 1 == 0 {
                break;
            }
        }
        at += len;
    }
    found.then(|| String::from_utf8_lossy(&name).into_owned())
}

struct Entry {
    name: String,
    is_dir: bool,
    lba: u64,
    len: u64,
    mtime: i64,
}

fn parse_records(data: &[u8], joliet: bool, notes: &mut Vec<String>) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    let mut at = 0usize;
    // Estensione multipla in corso: (nome, lba, byte accumulati, mtime)
    let mut pending: Option<(String, u64, u64, i64)> = None;
    while at < data.len() {
        let rl = usize::from(data[at]);
        if rl == 0 {
            at = (at / 2048 + 1) * 2048;
            continue;
        }
        let Some(rec) = data.get(at..at + rl) else {
            break;
        };
        at += rl;
        if rl < 34 {
            notes.push("Record di cartella non valido: saltato".into());
            continue;
        }
        let flags = rec[25];
        let idl = usize::from(rec[32]);
        let Some(id) = rec.get(33..33 + idl) else {
            notes.push("Nome non valido in una cartella: saltato".into());
            continue;
        };
        if idl == 1 && (id[0] == 0 || id[0] == 1) {
            continue;
        }
        let lba = u64::from(le32(rec, 2).unwrap_or(0));
        let len = u64::from(le32(rec, 10).unwrap_or(0));
        let is_dir = flags & 2 != 0;
        let mtime = date_of(rec.get(18..25).unwrap_or(&[]));
        let name = if joliet {
            decode_joliet(id)
        } else {
            let su_at = 33 + idl + usize::from(idl % 2 == 0);
            let su = rec.get(su_at..).unwrap_or(&[]);
            match rock_ridge_name(su) {
                Some(n) => n,
                None => {
                    let s: String = id
                        .iter()
                        .map(|&b| if b < 0x80 { char::from(b) } else { '_' })
                        .collect();
                    let s = s.split(';').next().unwrap_or("").to_string();
                    if is_dir {
                        s
                    } else {
                        s.strip_suffix('.').map_or(s.clone(), str::to_string)
                    }
                }
            }
        };
        let name = if joliet && !is_dir {
            // Joliet: toglie un eventuale ";1" finale.
            match name.rsplit_once(';') {
                Some((a, v)) if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) => {
                    a.to_string()
                }
                _ => name,
            }
        } else {
            name
        };
        let Some(name) = clean_name(&name) else {
            continue;
        };
        if is_dir {
            out.push(Entry {
                name,
                is_dir,
                lba,
                len,
                mtime,
            });
            continue;
        }
        // Estensioni multiple: si uniscono se i blocchi sono contigui.
        if let Some((pn, plba, plen, pm)) = pending.take() {
            let contiguous = plen % SECTOR == 0 && plba.checked_add(plen / SECTOR) == Some(lba);
            if pn == name && contiguous {
                let total = plen.saturating_add(len);
                if flags & 0x80 != 0 {
                    pending = Some((pn, plba, total, pm));
                } else {
                    out.push(Entry {
                        name: pn,
                        is_dir: false,
                        lba: plba,
                        len: total,
                        mtime: pm,
                    });
                }
                continue;
            }
            notes.push(format!("«{pn}»: file in più parti non contigue, saltato"));
            if pn == name {
                continue;
            }
        }
        if flags & 0x80 != 0 {
            pending = Some((name, lba, len, mtime));
        } else {
            out.push(Entry {
                name,
                is_dir,
                lba,
                len,
                mtime,
            });
        }
    }
    if let Some((pn, ..)) = pending {
        notes.push(format!("«{pn}»: file in più parti incompleto, saltato"));
    }
    out
}

fn parse_iso<R: Read + Seek>(
    r: &mut R,
    total: u64,
    source: &Arc<PathBuf>,
    opts: ReadOptions,
) -> Result<IsoPart> {
    let not_iso = || Error::msg("Il file non è un'immagine ISO 9660 valida");
    if total < 17 * SECTOR {
        return Err(not_iso());
    }
    let mut pvd: Option<Desc> = None;
    let mut svd: Option<Desc> = None;
    let mut boot_cat: Option<u64> = None;
    for n in 0..MAX_DESCRIPTORS {
        let at = (16 + n) * SECTOR;
        if at + SECTOR > total {
            break;
        }
        let d = read_at(r, at, 2048)?;
        if d.get(1..6) != Some(b"CD001") {
            if n == 0 {
                return Err(not_iso());
            }
            break;
        }
        match d[0] {
            0 if d.get(7..30) == Some(b"EL TORITO SPECIFICATION") => {
                boot_cat = le32(&d, 71).map(u64::from);
            }
            1 if pvd.is_none() => pvd = Some(Desc { data: d }),
            2 if svd.is_none()
                && matches!(d.get(88..91), Some([b'%', b'/', b'@' | b'C' | b'E'])) =>
            {
                svd = Some(Desc { data: d });
            }
            255 => break,
            _ => {}
        }
    }
    let pvd = pvd.ok_or_else(not_iso)?;
    let used_joliet = opts.use_joliet && svd.is_some();
    let chosen = match (&svd, used_joliet) {
        (Some(s), true) => s,
        _ => &pvd,
    };
    let label = {
        let primary = String::from_utf8_lossy(pvd.data.get(40..72).unwrap_or(&[]))
            .trim()
            .to_string();
        if used_joliet {
            decode_joliet(chosen.data.get(40..72).unwrap_or(&[]))
                .trim()
                .trim_end_matches('\0')
                .to_string()
        } else {
            primary
        }
    };
    let root_rec = chosen.data.get(156..190).ok_or_else(not_iso)?;
    let root_lba = u64::from(le32(root_rec, 2).ok_or_else(not_iso)?);
    let root_len = u64::from(le32(root_rec, 10).ok_or_else(not_iso)?);
    let root_mtime = date_of(root_rec.get(18..25).unwrap_or(&[]));

    let mut notes: Vec<String> = Vec::new();
    let mut root = Dir {
        mtime: root_mtime,
        ..Dir::default()
    };
    let mut file_at: HashMap<u64, String> = HashMap::new();
    let mut visited: HashSet<u64> = HashSet::new();
    let mut count = 0usize;
    // (percorso, lba, lunghezza, profondità)
    let mut stack: Vec<(Vec<String>, u64, u64, usize)> = vec![(Vec::new(), root_lba, root_len, 0)];
    while let Some((path, lba, len, depth)) = stack.pop() {
        if !visited.insert(lba) {
            notes.push("Cartella ripetuta o ciclo nell'immagine: ignorato".into());
            continue;
        }
        if depth > MAX_DEPTH {
            notes.push("Cartelle troppo annidate: contenuto ignorato".into());
            continue;
        }
        let start = lba.checked_mul(SECTOR);
        let fits = start.is_some_and(|s| s.checked_add(len).is_some_and(|e| e <= total));
        if !fits || len > MAX_DIR_BYTES || len == 0 {
            notes.push(format!(
                "Cartella «{}» non leggibile: saltata",
                join_path(&path)
            ));
            continue;
        }
        let data = read_at(
            r,
            start.unwrap_or(0),
            usize::try_from(len).map_err(|_| not_iso())?,
        )?;
        let entries = parse_records(&data, used_joliet, &mut notes);
        let Some(dir) = root.find_dir_mut(&path) else {
            continue;
        };
        for e in entries {
            count += 1;
            if count > MAX_ENTRIES {
                return Err(Error::msg("L'immagine contiene troppe voci"));
            }
            if e.is_dir {
                match dir.ensure_dir(&e.name, e.mtime) {
                    Ok(_) => {
                        let mut p = path.clone();
                        p.push(e.name.clone());
                        stack.push((p, e.lba, e.len, depth + 1));
                    }
                    Err(err) => notes.push(format!("«{}»: {err}", e.name)),
                }
            } else {
                let avail = total.saturating_sub(e.lba.saturating_mul(SECTOR));
                let size = if e.len > avail {
                    notes.push(format!("«{}» è troncato nell'immagine", e.name));
                    avail
                } else {
                    e.len
                };
                let full = {
                    let mut p = path.clone();
                    p.push(e.name.clone());
                    join_path(&p)
                };
                // Un file vuoto condivide l'indirizzo col file seguente: non può essere un avvio.
                if size > 0 {
                    file_at.entry(e.lba).or_insert(full);
                }
                let file = File {
                    name: e.name.clone(),
                    size,
                    mtime: e.mtime,
                    content: Content::Image {
                        path: Arc::clone(source),
                        offset: e.lba.saturating_mul(SECTOR),
                        len: size,
                    },
                };
                if let Err(err) = dir.put_file(file) {
                    notes.push(format!("«{}»: {err}", e.name));
                }
            }
        }
    }
    root.sort();
    Ok(IsoPart {
        label,
        root,
        file_at,
        boot_cat,
        notes,
        used_joliet,
    })
}

pub fn parse<R: Read + Seek>(r: &mut R, source: Arc<PathBuf>, opts: ReadOptions) -> Result<Parsed> {
    let total = r.seek(SeekFrom::End(0))?;
    let iso = parse_iso(r, total, &source, opts);
    let mut udf_notes: Vec<String> = Vec::new();
    let udf = if opts.use_udf {
        udf::read(r, total, &source, &mut udf_notes)
    } else {
        Ok(None)
    };
    let (mut part, mut used_udf) = match (iso, udf) {
        (Ok(p), Ok(Some(u))) => {
            // Windows e DVD: l'albero ISO è spesso solo un segnaposto, il contenuto è in UDF.
            if u.root.counts().0 > p.root.counts().0 {
                let label = if u.label.is_empty() { p.label } else { u.label };
                (
                    IsoPart {
                        label,
                        root: u.root,
                        file_at: u.file_at,
                        boot_cat: p.boot_cat,
                        notes: p.notes,
                        used_joliet: false,
                    },
                    true,
                )
            } else {
                (p, false)
            }
        }
        (Ok(p), Ok(None)) => (p, false),
        (Ok(mut p), Err(u)) => {
            p.notes.push(format!("Volume UDF non letto: {u}"));
            (p, false)
        }
        (Err(_), Ok(Some(u))) => (
            IsoPart {
                label: u.label,
                root: u.root,
                file_at: u.file_at,
                boot_cat: None,
                notes: Vec::new(),
                used_joliet: false,
            },
            true,
        ),
        (Err(e), Ok(None)) => return Err(e),
        (Err(e), Err(u)) => {
            return Err(Error::msg(format!("{e} (UDF: {u})")));
        }
    };
    part.notes.extend(udf_notes);
    if used_udf && part.root.counts().0 == 0 {
        used_udf = false;
    }
    let mut boot: Vec<BootEntry> = Vec::new();
    if let Some(cat) = part.boot_cat {
        match cat.checked_mul(SECTOR).filter(|s| s + SECTOR <= total) {
            Some(at) => {
                let c = read_at(r, at, 2048)?;
                boot = parse_catalog(&c, &part.file_at, &source, total, &mut part.notes);
            }
            None => part.notes.push("Catalogo di avvio non leggibile".into()),
        }
    }
    Ok(Parsed {
        image: Image {
            label: part.label,
            root: part.root,
            boot,
        },
        notes: part.notes,
        used_joliet: part.used_joliet,
        used_udf,
    })
}

fn parse_catalog(
    c: &[u8],
    file_at: &HashMap<u64, String>,
    source: &Arc<PathBuf>,
    total: u64,
    notes: &mut Vec<String>,
) -> Vec<BootEntry> {
    let mut out = Vec::new();
    if c.first() != Some(&1) || c.get(30..32) != Some(&[0x55, 0xAA]) {
        notes.push("Catalogo di avvio non valido: avvio ignorato".into());
        return out;
    }
    let mut platform = c.get(1).copied().unwrap_or(0);
    let mut at = 32usize;
    while let Some(e) = c.get(at..at + 32) {
        at += 32;
        if e.iter().all(|&b| b == 0) {
            break;
        }
        match e[0] {
            0x88 => {
                let lba = u64::from(le32(e, 8).unwrap_or(0));
                let sectors = le16(e, 6).unwrap_or(0);
                let image = match file_at.get(&lba) {
                    Some(p) => BootImage::InTree(p.clone()),
                    None => {
                        let len = (u64::from(sectors) * 512).max(SECTOR);
                        let off = lba.saturating_mul(SECTOR);
                        let len = len.min(total.saturating_sub(off));
                        BootImage::Hidden(
                            Content::Image {
                                path: Arc::clone(source),
                                offset: off,
                                len,
                            },
                            len,
                        )
                    }
                };
                out.push(BootEntry {
                    platform,
                    media: e[1] & 0x0F,
                    load_sectors: sectors,
                    image,
                });
            }
            0x90 | 0x91 => platform = e[1],
            0x00 | 0x44 => {}
            _ => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rock_ridge_names_are_read_and_bounded() {
        let mut su = vec![b'N', b'M', 9, 1, 0];
        su.extend_from_slice(b"abcd");
        assert_eq!(rock_ridge_name(&su).as_deref(), Some("abcd"));
        let mut two = vec![b'N', b'M', 7, 1, 1];
        two.extend_from_slice(b"ab");
        two.extend_from_slice(&[b'N', b'M', 7, 1, 0, b'c', b'd']);
        assert_eq!(rock_ridge_name(&two).as_deref(), Some("abcd"));
        assert_eq!(rock_ridge_name(&[b'N', b'M', 200, 1, 0]), None);
        assert_eq!(rock_ridge_name(&[b'N', b'M', 0, 1, 0]), None);
        assert_eq!(rock_ridge_name(&[]), None);
    }

    #[test]
    fn contiguous_extents_of_a_big_file_are_merged() {
        use crate::iso::write::record;
        const EXT: u64 = 0xFFFF_F800;
        let mut data = Vec::new();
        data.extend(record(100, EXT, 0, 0x80, b"BIG.BIN;1"));
        data.extend(record(100 + EXT / SECTOR, 5000, 0, 0, b"BIG.BIN;1"));
        // Un file con la stessa parte iniziale ma non attiguo non va unito.
        data.extend(record(10, EXT, 0, 0x80, b"BAD.BIN;1"));
        data.extend(record(5, 100, 0, 0, b"BAD.BIN;1"));
        let mut notes = Vec::new();
        let e = parse_records(&data, false, &mut notes);
        assert_eq!(e.len(), 1, "{notes:?}");
        assert_eq!(e[0].name, "BIG.BIN");
        assert_eq!(e[0].len, EXT + 5000);
        assert_eq!(e[0].lba, 100);
        assert!(!notes.is_empty());
    }

    #[test]
    fn hostile_names_are_cleaned() {
        assert_eq!(clean_name("a/b\\c").as_deref(), Some("a_b_c"));
        assert_eq!(clean_name(".."), None);
        assert_eq!(clean_name(""), None);
        assert_eq!(clean_name("x\u{7}y").as_deref(), Some("x_y"));
    }

    #[test]
    fn not_an_iso_is_an_error_not_a_panic() {
        let mut c = std::io::Cursor::new(vec![0u8; 100]);
        assert!(parse(&mut c, Arc::new(PathBuf::new()), ReadOptions::default()).is_err());
        let mut c = std::io::Cursor::new(vec![0u8; 40_000]);
        assert!(parse(&mut c, Arc::new(PathBuf::new()), ReadOptions::default()).is_err());
    }
}
