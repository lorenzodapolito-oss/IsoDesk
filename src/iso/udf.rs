//! Lettura di volumi UDF (ECMA-167 / OSTA UDF): le immagini di Windows e dei DVD.
//!
//! In queste immagini il vero contenuto sta in UDF; la parte ISO 9660 contiene spesso solo un
//! file «README.TXT» che avvisa di usare un sistema che capisce UDF. Qui si legge la struttura
//! con partizioni semplici (tipo 1) e «sparable» (senza usare la tabella dei difetti).
//! Ogni numero letto è ostile: indici controllati, limiti di profondità e di voci.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;

use super::read::clean_name;
use super::{from_civil, le16, le32, SECTOR};
use crate::error::{Error, Result};
use crate::model::{join_path, Content, Dir, File, HOLE, MAX_DEPTH, MAX_ENTRIES};

const MAX_DIR_BYTES: u64 = 64 << 20;
const MAX_EXTENTS: usize = 200_000;
const MAX_VDS_SECTORS: u64 = 256;

pub struct UdfVolume {
    pub root: Dir,
    pub label: String,
    /// Primo settore di ogni file non vuoto → percorso (serve per l'avvio El Torito).
    pub file_at: HashMap<u64, String>,
}

fn le64(b: &[u8], at: usize) -> Option<u64> {
    let s = b.get(at..at.checked_add(8)?)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Some(u64::from_le_bytes(a))
}

fn read_sector<R: Read + Seek>(r: &mut R, sector: u64, total: u64) -> Option<Vec<u8>> {
    let at = sector.checked_mul(SECTOR)?;
    if at.checked_add(SECTOR)? > total {
        return None;
    }
    r.seek(SeekFrom::Start(at)).ok()?;
    let mut v = vec![0u8; 2048];
    r.read_exact(&mut v).ok()?;
    Some(v)
}

/// Identificatore e controllo del descrittore (checksum del tag).
fn tag_id(b: &[u8]) -> Option<u16> {
    let t = b.get(..16)?;
    let sum = t
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 4)
        .fold(0u8, |a, (_, &x)| a.wrapping_add(x));
    (sum == t[4]).then(|| le16(t, 0)).flatten()
}

/// Testo «compresso» OSTA (primo byte 8 o 16).
pub fn decode_ostaunicode(b: &[u8]) -> String {
    let Some((&comp, rest)) = b.split_first() else {
        return String::new();
    };
    match comp {
        8 | 254 => rest.iter().map(|&c| char::from(c)).collect(),
        16 | 255 => {
            let units: Vec<u16> = rest
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::new(),
    }
}

/// Stringa di lunghezza fissa: l'ultimo byte è la lunghezza dei dati.
fn decode_dstring(b: &[u8]) -> String {
    let Some(&len) = b.last() else {
        return String::new();
    };
    let n = usize::from(len).min(b.len().saturating_sub(1));
    decode_ostaunicode(b.get(..n).unwrap_or(&[]))
}

fn timestamp(b: &[u8]) -> i64 {
    let tz = le16(b, 0).unwrap_or(0);
    let year = i64::from(le16(b, 2).unwrap_or(0) as i16);
    let g = |i: usize| i64::from(b.get(i).copied().unwrap_or(0));
    let (mo, d) = (g(4), g(5));
    if year < 1970 || !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return 0;
    }
    let t = from_civil(
        year,
        u32::try_from(mo).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
        u32::try_from(g(6).clamp(0, 23)).unwrap_or(0),
        u32::try_from(g(7).clamp(0, 59)).unwrap_or(0),
        u32::try_from(g(8).clamp(0, 59)).unwrap_or(0),
    );
    // I 12 bit bassi sono i minuti dal UTC (con segno); -2047 = non indicato.
    let raw = i64::from(tz & 0x0FFF);
    let minutes = if raw >= 0x800 { raw - 0x1000 } else { raw };
    if minutes == -2047 {
        t
    } else {
        t - minutes.clamp(-1440, 1440) * 60
    }
}

#[derive(Clone, Copy)]
struct PartMap {
    /// Primo settore della partizione.
    start: u64,
}

struct Vol<'a, R> {
    r: &'a mut R,
    total: u64,
    maps: Vec<PartMap>,
}

impl<R: Read + Seek> Vol<'_, R> {
    /// Posizione in byte di un blocco logico (partizione, numero).
    fn abs(&self, part_ref: u16, block: u32) -> Option<u64> {
        let m = self.maps.get(usize::from(part_ref))?;
        m.start.checked_add(u64::from(block))?.checked_mul(SECTOR)
    }

    fn read_at(&mut self, at: u64, len: u64) -> Option<Vec<u8>> {
        if at.checked_add(len)? > self.total {
            return None;
        }
        let n = usize::try_from(len).ok()?;
        self.r.seek(SeekFrom::Start(at)).ok()?;
        let mut v = vec![0u8; n];
        self.r.read_exact(&mut v).ok()?;
        Some(v)
    }
}

enum Data {
    Embedded(Vec<u8>),
    /// (posizione assoluta in byte o `HOLE`, lunghezza)
    Extents(Vec<(u64, u64)>),
}

struct Node {
    is_dir: bool,
    is_file: bool,
    size: u64,
    mtime: i64,
    data: Data,
}

/// Legge un'ICB (File Entry o Extended File Entry) e i suoi blocchi di dati.
fn read_node<R: Read + Seek>(v: &mut Vol<'_, R>, at: u64) -> Option<Node> {
    let b = v.read_at(at, SECTOR)?;
    let id = tag_id(&b)?;
    let (ea_at, ad_at_len, ad_base, mt_at) = match id {
        261 => (168usize, 172usize, 176usize, 84usize),
        266 => (208, 212, 216, 92),
        _ => return None,
    };
    let file_type = *b.get(27)?;
    let flags = le16(&b, 34)?;
    let size = le64(&b, 56)?;
    let l_ea = usize::try_from(le32(&b, ea_at)?).ok()?;
    let l_ad = usize::try_from(le32(&b, ad_at_len)?).ok()?;
    let ads_start = ad_base.checked_add(l_ea)?;
    let ads = b.get(ads_start..ads_start.checked_add(l_ad)?.min(b.len()))?;
    let mtime = timestamp(b.get(mt_at..mt_at + 12)?);
    let kind = flags & 7;
    let data = if kind == 3 {
        let n = usize::try_from(size).ok()?.min(ads.len());
        Data::Embedded(ads.get(..n)?.to_vec())
    } else {
        let mut ext: Vec<(u64, u64)> = Vec::new();
        let mut cur: Vec<u8> = ads.to_vec();
        let mut hops = 0;
        loop {
            let step = match kind {
                0 => 8usize,
                1 => 16,
                _ => return None,
            };
            let mut next: Option<(u16, u32, u32)> = None;
            for ad in cur.chunks_exact(step) {
                let raw = le32(ad, 0)?;
                let len = u64::from(raw & 0x3FFF_FFFF);
                let ty = raw >> 30;
                let (block, part) = if kind == 0 {
                    (le32(ad, 4)?, 0u16)
                } else {
                    (le32(ad, 4)?, le16(ad, 8)?)
                };
                match ty {
                    0 => ext.push((v.abs(part, block)?, len)),
                    1 | 2 => ext.push((HOLE, len)),
                    _ => next = Some((part, block, raw & 0x3FFF_FFFF)),
                }
                if ext.len() > MAX_EXTENTS {
                    return None;
                }
            }
            match next {
                Some((part, block, len)) if hops < 64 => {
                    hops += 1;
                    let at = v.abs(part, block)?;
                    let blk = v.read_at(at, u64::from(len).clamp(24, SECTOR))?;
                    if tag_id(&blk)? != 258 {
                        return None;
                    }
                    let n = usize::try_from(le32(&blk, 20)?).ok()?;
                    cur = blk
                        .get(24..24usize.checked_add(n)?.min(blk.len()))?
                        .to_vec();
                }
                _ => break,
            }
        }
        // Gli ultimi byte oltre la dimensione dichiarata non fanno parte del file.
        let mut left = size;
        let mut cut: Vec<(u64, u64)> = Vec::new();
        for (off, len) in ext {
            if left == 0 {
                break;
            }
            let take = len.min(left);
            left -= take;
            cut.push((off, take));
        }
        if left > 0 {
            cut.push((HOLE, left));
        }
        Data::Extents(cut)
    };
    Some(Node {
        is_dir: file_type == 4,
        is_file: file_type == 5 || file_type == 0,
        size,
        mtime,
        data,
    })
}

fn node_bytes<R: Read + Seek>(v: &mut Vol<'_, R>, n: &Node) -> Option<Vec<u8>> {
    match &n.data {
        Data::Embedded(d) => Some(d.clone()),
        Data::Extents(e) => {
            let total: u64 = e.iter().map(|x| x.1).sum();
            if total > MAX_DIR_BYTES {
                return None;
            }
            let mut out = Vec::with_capacity(usize::try_from(total).ok()?);
            for &(off, len) in e {
                if off == HOLE {
                    out.resize(out.len() + usize::try_from(len).ok()?, 0);
                } else {
                    out.extend(v.read_at(off, len)?);
                }
            }
            Some(out)
        }
    }
}

struct Fid {
    name: String,
    is_dir: bool,
    part: u16,
    block: u32,
}

fn parse_fids(d: &[u8], notes: &mut Vec<String>) -> Vec<Fid> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 38 <= d.len() {
        let Some(rest) = d.get(at..) else { break };
        if tag_id(rest) != Some(257) {
            // Fine dei dati o area danneggiata: si ferma.
            if rest.iter().take(16).any(|&x| x != 0) {
                notes.push("Una cartella UDF contiene dati non validi: lettura interrotta".into());
            }
            break;
        }
        let chars = rest.get(18).copied().unwrap_or(0);
        let l_fi = usize::from(rest.get(19).copied().unwrap_or(0));
        let l_iu = usize::from(le16(rest, 36).unwrap_or(0));
        let total = (38 + l_iu + l_fi + 3) & !3;
        let name_at = 38 + l_iu;
        if let (Some(name), Some(block), Some(part)) = (
            rest.get(name_at..name_at + l_fi),
            le32(rest, 24),
            le16(rest, 28),
        ) {
            if chars & 0x0C == 0 {
                out.push(Fid {
                    name: decode_ostaunicode(name),
                    is_dir: chars & 2 != 0,
                    part,
                    block,
                });
            }
        }
        at += total.max(40);
    }
    out
}

/// Cerca e legge un volume UDF. `Ok(None)` se non c'è.
pub fn read<R: Read + Seek>(
    r: &mut R,
    total: u64,
    source: &Arc<PathBuf>,
    notes: &mut Vec<String>,
) -> Result<Option<UdfVolume>> {
    let sectors = total / SECTOR;
    // Puntatore di ancoraggio: settore 256, oppure vicino alla fine.
    let mut anchor: Option<Vec<u8>> = None;
    for s in [
        Some(256u64),
        sectors.checked_sub(1),
        sectors.checked_sub(257),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(b) = read_sector(r, s, total) {
            if tag_id(&b) == Some(2) {
                anchor = Some(b);
                break;
            }
        }
    }
    let Some(anchor) = anchor else {
        return Ok(None);
    };
    let bad = || Error::msg("Il volume UDF è danneggiato");
    let vds_len = u64::from(le32(&anchor, 16).ok_or_else(bad)?);
    let vds_loc = u64::from(le32(&anchor, 20).ok_or_else(bad)?);
    let mut parts: HashMap<u16, u64> = HashMap::new();
    let mut lvd: Option<Vec<u8>> = None;
    let mut queue = vec![(vds_loc, vds_len / SECTOR)];
    let mut hops = 0;
    while let Some((loc, n)) = queue.pop() {
        hops += 1;
        if hops > 8 {
            break;
        }
        for k in 0..n.min(MAX_VDS_SECTORS) {
            let Some(b) = read_sector(r, loc + k, total) else {
                break;
            };
            match tag_id(&b) {
                Some(5) => {
                    if let (Some(num), Some(start)) = (le16(&b, 22), le32(&b, 188)) {
                        parts.insert(num, u64::from(start));
                    }
                }
                Some(6) if lvd.is_none() => lvd = Some(b),
                Some(3) => {
                    if let (Some(l), Some(loc2)) = (le32(&b, 20), le32(&b, 24)) {
                        queue.push((u64::from(loc2), u64::from(l) / SECTOR));
                    }
                }
                Some(8) => break,
                _ => {}
            }
        }
    }
    let lvd = lvd.ok_or_else(bad)?;
    if le32(&lvd, 212) != Some(2048) {
        return Err(Error::msg(
            "UDF con blocchi diversi da 2048 byte non supportato",
        ));
    }
    let label = decode_dstring(lvd.get(84..212).ok_or_else(bad)?)
        .trim()
        .to_string();
    let n_maps = le32(&lvd, 268).ok_or_else(bad)?;
    let mut maps: Vec<PartMap> = Vec::new();
    let mut at = 440usize;
    for _ in 0..n_maps.min(16) {
        let ty = *lvd.get(at).ok_or_else(bad)?;
        let len = usize::from(*lvd.get(at + 1).ok_or_else(bad)?);
        if len == 0 {
            break;
        }
        let num = match ty {
            1 => le16(&lvd, at + 4),
            2 => {
                let id = lvd.get(at + 5..at + 36).unwrap_or(&[]);
                if String::from_utf8_lossy(id).contains("Virtual") {
                    return Err(Error::msg("UDF con partizione virtuale non supportato"));
                }
                le16(&lvd, at + 38)
            }
            _ => None,
        };
        let start = num.and_then(|n| parts.get(&n)).copied();
        match start {
            Some(start) => maps.push(PartMap { start }),
            None => return Err(Error::msg("Partizione UDF non trovata")),
        }
        at += len;
    }
    if maps.is_empty() {
        return Err(bad());
    }
    let mut v = Vol { r, total, maps };
    let fsd_block = le32(&lvd, 252).ok_or_else(bad)?;
    let fsd_part = le16(&lvd, 256).ok_or_else(bad)?;
    let fsd_at = v.abs(fsd_part, fsd_block).ok_or_else(bad)?;
    let fsd = v.read_at(fsd_at, SECTOR).ok_or_else(bad)?;
    if tag_id(&fsd) != Some(256) {
        return Err(bad());
    }
    let root_block = le32(&fsd, 404).ok_or_else(bad)?;
    let root_part = le16(&fsd, 408).ok_or_else(bad)?;
    let root_at = v.abs(root_part, root_block).ok_or_else(bad)?;
    let root_node = read_node(&mut v, root_at).ok_or_else(bad)?;
    if !root_node.is_dir {
        return Err(bad());
    }

    let mut root = Dir {
        mtime: root_node.mtime,
        ..Dir::default()
    };
    let mut file_at: HashMap<u64, String> = HashMap::new();
    let mut seen: HashSet<u64> = HashSet::from([root_at]);
    let mut stack: Vec<(Vec<String>, Node, usize)> = vec![(Vec::new(), root_node, 0)];
    let mut count = 0usize;
    while let Some((path, node, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            notes.push("UDF: cartelle troppo annidate, contenuto ignorato".into());
            continue;
        }
        let Some(bytes) = node_bytes(&mut v, &node) else {
            notes.push(format!(
                "UDF: la cartella «{}» non è leggibile",
                join_path(&path)
            ));
            continue;
        };
        for f in parse_fids(&bytes, notes) {
            count += 1;
            if count > MAX_ENTRIES {
                return Err(Error::msg("L'immagine contiene troppe voci"));
            }
            let Some(name) = clean_name(&f.name) else {
                continue;
            };
            let Some(at) = v.abs(f.part, f.block) else {
                continue;
            };
            if !seen.insert(at) {
                notes.push(format!("UDF: «{name}» ripetuto o ciclo: ignorato"));
                continue;
            }
            let Some(child) = read_node(&mut v, at) else {
                notes.push(format!("UDF: «{name}» non leggibile: saltato"));
                continue;
            };
            let Some(dir) = root.find_dir_mut(&path) else {
                continue;
            };
            if f.is_dir || child.is_dir {
                if !child.is_dir {
                    continue;
                }
                if let Ok(_d) = dir.ensure_dir(&name, child.mtime) {
                    let mut p = path.clone();
                    p.push(name);
                    stack.push((p, child, depth + 1));
                }
            } else if child.is_file {
                let content = match &child.data {
                    Data::Embedded(d) => Content::Bytes(Arc::new(d.clone())),
                    Data::Extents(e) => {
                        // Si uniscono i blocchi attigui; un file frammentato diventa `Multi`.
                        let mut parts: Vec<(u64, u64)> = Vec::new();
                        for &(off, len) in e {
                            if len == 0 {
                                continue;
                            }
                            match parts.last_mut() {
                                Some((po, pl))
                                    if off != HOLE
                                        && *po != HOLE
                                        && po.checked_add(*pl) == Some(off) =>
                                {
                                    *pl += len;
                                }
                                Some((po, pl)) if off == HOLE && *po == HOLE => *pl += len,
                                _ => parts.push((off, len)),
                            }
                        }
                        match parts.as_slice() {
                            [] => Content::Bytes(Arc::new(Vec::new())),
                            [(o, l)] if *o != HOLE => Content::Image {
                                path: Arc::clone(source),
                                offset: *o,
                                len: *l,
                            },
                            _ => Content::Multi {
                                path: Arc::clone(source),
                                parts: Arc::new(parts),
                            },
                        }
                    }
                };
                if child.size > 0 {
                    if let Data::Extents(e) = &child.data {
                        if let Some(&(off, _)) = e.first() {
                            if off != HOLE {
                                let mut p = path.clone();
                                p.push(name.clone());
                                file_at.entry(off / SECTOR).or_insert(join_path(&p));
                            }
                        }
                    }
                }
                let file = File {
                    name: name.clone(),
                    size: child.size,
                    mtime: child.mtime,
                    content,
                };
                if let Err(e) = dir.put_file(file) {
                    notes.push(format!("«{name}»: {e}"));
                }
            }
        }
    }
    root.sort();
    Ok(Some(UdfVolume {
        root,
        label,
        file_at,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_unicode_decodes_both_widths() {
        assert_eq!(decode_ostaunicode(&[8, b'a', b'b', 0xE8]), "abè");
        assert_eq!(decode_ostaunicode(&[16, 0x65, 0xE5, 0x00, b'x']), "日x");
        assert_eq!(decode_ostaunicode(&[9, b'a']), "");
        assert_eq!(decode_ostaunicode(&[]), "");
        let mut d = [0u8; 16];
        d[0] = 8;
        d[1] = b'D';
        d[2] = b'V';
        d[15] = 3;
        assert_eq!(decode_dstring(&d), "DV");
        assert_eq!(decode_dstring(&[]), "");
        d[15] = 200;
        let _ = decode_dstring(&d);
    }

    #[test]
    fn timestamps_use_the_offset_and_survive_garbage() {
        // 2020-01-02 03:04:05, fuso +60 minuti.
        let mut t = vec![0u8; 12];
        t[0..2].copy_from_slice(&(0x1000u16 | 60).to_le_bytes());
        t[2..4].copy_from_slice(&2020i16.to_le_bytes());
        t[4] = 1;
        t[5] = 2;
        t[6] = 3;
        t[7] = 4;
        t[8] = 5;
        let utc = from_civil(2020, 1, 2, 2, 4, 5);
        assert_eq!(timestamp(&t), utc);
        assert_eq!(timestamp(&[]), 0);
        assert_eq!(timestamp(&[0xFF; 12]), 0);
    }

    #[test]
    fn tag_checksum_is_verified() {
        let mut t = vec![0u8; 16];
        t[0] = 5;
        let sum = t
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 4)
            .fold(0u8, |a, (_, &x)| a.wrapping_add(x));
        t[4] = sum;
        assert_eq!(tag_id(&t), Some(5));
        t[0] = 6;
        assert_eq!(tag_id(&t), None);
        assert_eq!(tag_id(&[1, 2]), None);
    }

    #[test]
    fn a_non_udf_image_has_no_volume() {
        let mut c = std::io::Cursor::new(vec![0u8; 600 * 2048]);
        let mut notes = Vec::new();
        let r = read(&mut c, 600 * 2048, &Arc::new(PathBuf::new()), &mut notes);
        assert!(matches!(r, Ok(None)));
    }
}
