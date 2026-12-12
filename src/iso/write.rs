//! Scrittura di un'immagine ISO 9660 con Joliet ed El Torito.

use std::io::{Read, Seek, SeekFrom, Write};

use super::names;
use super::{civil, put16_both, put32_both, put_bytes, sectors_for, SECTOR};
use crate::error::{Error, Result};
use crate::model::{BootEntry, BootImage, Content, Dir, Image, HOLE, MAX_DEPTH, MAX_ENTRIES};

const SEC: usize = 2048;
/// Dimensione massima di un blocco (extent) di un file: multiplo di 2048 sotto i 4 GiB.
const MAX_EXTENT: u64 = 0xFFFF_F800;
/// Limite di sicurezza per un solo file (8 TiB).
const MAX_FILE: u64 = 1 << 43;
const MAX_DIRS: usize = 65_535;
const MAX_BOOT: usize = 31;

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Scrive anche l'albero Joliet (nomi lunghi e Unicode).
    pub joliet: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { joliet: true }
    }
}

struct FlatFile {
    name: String,
    path: String,
    size: u64,
    mtime: i64,
    content: Content,
    lba: u64,
}

struct FlatDir {
    name: String,
    mtime: i64,
    parent: usize,
    files: Vec<usize>,
    dirs: Vec<usize>,
}

fn flatten(root: &Dir) -> Result<(Vec<FlatDir>, Vec<FlatFile>)> {
    let mut dirs = vec![FlatDir {
        name: String::new(),
        mtime: root.mtime,
        parent: 0,
        files: Vec::new(),
        dirs: Vec::new(),
    }];
    let mut files: Vec<FlatFile> = Vec::new();
    // (cartella del modello, indice piatto, percorso, profondità)
    let mut stack: Vec<(&Dir, usize, String, usize)> = vec![(root, 0, String::new(), 0)];
    while let Some((d, idx, path, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            return Err(Error::msg("Cartelle annidate troppo in profondità"));
        }
        for f in &d.files {
            if files.len() >= MAX_ENTRIES {
                return Err(Error::msg("Troppi file nell'immagine"));
            }
            if f.size > MAX_FILE {
                return Err(Error::msg(format!(
                    "«{}» è troppo grande per un'immagine ISO",
                    f.name
                )));
            }
            files.push(FlatFile {
                name: f.name.clone(),
                path: join(&path, &f.name),
                size: f.size,
                mtime: f.mtime,
                content: f.content.clone(),
                lba: 0,
            });
            let fi = files.len() - 1;
            if let Some(fd) = dirs.get_mut(idx) {
                fd.files.push(fi);
            }
        }
        for sub in &d.dirs {
            if dirs.len() > MAX_DIRS {
                return Err(Error::msg(
                    "Troppe cartelle: ISO 9660 ne ammette al massimo 65535",
                ));
            }
            dirs.push(FlatDir {
                name: sub.name.clone(),
                mtime: sub.mtime,
                parent: idx,
                files: Vec::new(),
                dirs: Vec::new(),
            });
            let di = dirs.len() - 1;
            if let Some(fd) = dirs.get_mut(idx) {
                fd.dirs.push(di);
            }
            stack.push((sub, di, join(&path, &sub.name), depth + 1));
        }
    }
    Ok((dirs, files))
}

fn join(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_lowercase()
    } else {
        format!("{path}/{}", name.to_lowercase())
    }
}

struct Child {
    id: Vec<u8>,
    dir: Option<usize>,
    file: Option<usize>,
}

/// Una delle due viste (ISO 9660 o Joliet) dello stesso albero.
struct Tree {
    children: Vec<Vec<Child>>,
    order: Vec<usize>,
    pos_of: Vec<usize>,
    dir_ids: Vec<Vec<u8>>,
    dir_size: Vec<u64>,
    dir_lba: Vec<u64>,
    pt_size: u64,
    pt_l: u64,
    pt_m: u64,
}

/// Quanti record di cartella servono per un file (uno ogni blocco da meno di 4 GiB).
fn n_extents(size: u64) -> u64 {
    size.div_ceil(MAX_EXTENT).max(1)
}

fn rec_len(id_len: usize) -> usize {
    33 + id_len + usize::from(id_len.is_multiple_of(2))
}

/// Byte occupati da una sequenza di record (che non attraversano mai il confine dei settori).
fn packed_size(lens: impl Iterator<Item = usize>) -> u64 {
    let mut sectors: u64 = 1;
    let mut used = 0usize;
    for l in lens {
        if used + l > SEC {
            sectors += 1;
            used = 0;
        }
        used += l;
    }
    sectors * SECTOR
}

fn build_tree(dirs: &[FlatDir], files: &[FlatFile], joliet: bool) -> Tree {
    let mut children: Vec<Vec<Child>> = Vec::with_capacity(dirs.len());
    let mut dir_ids: Vec<Vec<u8>> = vec![Vec::new(); dirs.len()];
    for d in dirs {
        let mut entries: Vec<(String, bool, Option<usize>, Option<usize>)> = Vec::new();
        for &fi in &d.files {
            if let Some(f) = files.get(fi) {
                entries.push((f.name.clone(), false, None, Some(fi)));
            }
        }
        for &di in &d.dirs {
            if let Some(s) = dirs.get(di) {
                entries.push((s.name.clone(), true, Some(di), None));
            }
        }
        let ids = if joliet {
            let n: Vec<String> = entries.iter().map(|e| e.0.clone()).collect();
            names::joliet_ids(&n)
        } else {
            let n: Vec<(String, bool)> = entries.iter().map(|e| (e.0.clone(), e.1)).collect();
            names::primary_ids(&n)
        };
        let mut ch: Vec<Child> = entries
            .into_iter()
            .zip(ids)
            .map(|((_, _, dir, file), id)| Child { id, dir, file })
            .collect();
        ch.sort_by(|a, b| a.id.cmp(&b.id));
        for c in &ch {
            if let Some(di) = c.dir {
                if let Some(slot) = dir_ids.get_mut(di) {
                    slot.clone_from(&c.id);
                }
            }
        }
        children.push(ch);
    }
    if let Some(root) = dir_ids.first_mut() {
        *root = vec![0];
    }
    // Ordine del path table: per livelli, rispettando l'ordine dei genitori.
    let mut order = Vec::with_capacity(dirs.len());
    let mut queue = std::collections::VecDeque::from([0usize]);
    while let Some(i) = queue.pop_front() {
        order.push(i);
        if let Some(ch) = children.get(i) {
            for c in ch {
                if let Some(di) = c.dir {
                    queue.push_back(di);
                }
            }
        }
    }
    let mut pos_of = vec![0usize; dirs.len()];
    for (p, &i) in order.iter().enumerate() {
        if let Some(slot) = pos_of.get_mut(i) {
            *slot = p;
        }
    }
    let dir_size: Vec<u64> = (0..dirs.len())
        .map(|i| {
            let own = children
                .get(i)
                .map(|c| {
                    c.iter()
                        .flat_map(|x| {
                            let n = x
                                .file
                                .and_then(|fi| files.get(fi))
                                .map_or(1, |f| usize::try_from(n_extents(f.size)).unwrap_or(1));
                            std::iter::repeat_n(rec_len(x.id.len()), n)
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            packed_size([34usize, 34].into_iter().chain(own))
        })
        .collect();
    let pt_size: u64 = order
        .iter()
        .map(|&i| {
            let l = dir_ids.get(i).map_or(1, Vec::len);
            (8 + l + (l % 2)) as u64
        })
        .sum();
    Tree {
        children,
        order,
        pos_of,
        dir_ids,
        dir_size,
        dir_lba: vec![0; dirs.len()],
        pt_size,
        pt_l: 0,
        pt_m: 0,
    }
}

struct Layout {
    dirs: Vec<FlatDir>,
    files: Vec<FlatFile>,
    iso: Tree,
    jol: Option<Tree>,
    catalog_lba: Option<u64>,
    /// Blocchi di avvio non presenti nell'albero: (contenuto, lunghezza, lba).
    hidden: Vec<(Content, u64, u64)>,
    boot_lbas: Vec<u64>,
    data_start: u64,
    total: u64,
}

fn plan(img: &Image, opts: Options) -> Result<Layout> {
    let (dirs, mut files) = flatten(&img.root)?;
    let mut iso = build_tree(&dirs, &files, false);
    let mut jol = opts.joliet.then(|| build_tree(&dirs, &files, true));
    if img.boot.len() > MAX_BOOT {
        return Err(Error::msg("Troppe voci di avvio"));
    }
    let mut cur: u64 = 16;
    cur += 1; // PVD
    if !img.boot.is_empty() {
        cur += 1; // Boot Record
    }
    if jol.is_some() {
        cur += 1; // SVD Joliet
    }
    cur += 1; // terminatore
    for t in std::iter::once(&mut iso).chain(jol.iter_mut()) {
        let n = sectors_for(t.pt_size);
        t.pt_l = cur;
        cur += n;
        t.pt_m = cur;
        cur += n;
    }
    let catalog_lba = (!img.boot.is_empty()).then(|| {
        let l = cur;
        cur += 1;
        l
    });
    for t in std::iter::once(&mut iso).chain(jol.iter_mut()) {
        for &i in &t.order.clone() {
            if let Some(slot) = t.dir_lba.get_mut(i) {
                *slot = cur;
            }
            cur += sectors_for(t.dir_size.get(i).copied().unwrap_or(SECTOR));
        }
    }
    let data_start = cur;
    // I file nell'ordine dell'albero ISO, per avere dati contigui per cartella.
    let order: Vec<usize> = iso.order.clone();
    for di in order {
        let list: Vec<usize> = iso
            .children
            .get(di)
            .map(|c| c.iter().filter_map(|x| x.file).collect())
            .unwrap_or_default();
        for fi in list {
            if let Some(f) = files.get_mut(fi) {
                f.lba = cur;
                cur += sectors_for(f.size);
            }
        }
    }
    let mut hidden = Vec::new();
    let mut boot_lbas = Vec::new();
    for b in &img.boot {
        match &b.image {
            BootImage::InTree(p) => {
                let key = crate::model::split_path(p)
                    .iter()
                    .map(|s| s.to_lowercase())
                    .collect::<Vec<_>>()
                    .join("/");
                let f = files
                    .iter()
                    .find(|f| f.path == key)
                    .ok_or_else(|| Error::msg(format!("Immagine di avvio «{p}» non trovata")))?;
                boot_lbas.push(f.lba);
            }
            BootImage::Hidden(c, len) => {
                boot_lbas.push(cur);
                hidden.push((c.clone(), *len, cur));
                cur += sectors_for(*len);
            }
        }
    }
    if cur > u64::from(u32::MAX) {
        return Err(Error::msg("L'immagine supera la dimensione massima"));
    }
    Ok(Layout {
        dirs,
        files,
        iso,
        jol,
        catalog_lba,
        hidden,
        boot_lbas,
        data_start,
        total: cur,
    })
}

/// Dimensione in byte che avrà l'immagine una volta salvata.
pub fn estimate_size(img: &Image, opts: Options) -> Result<u64> {
    Ok(plan(img, opts)?.total * SECTOR)
}

fn date7(t: i64) -> [u8; 7] {
    let (y, m, d, hh, mm, ss) = civil(t);
    let yy = u8::try_from((y - 1900).clamp(0, 255)).unwrap_or(0);
    [
        yy,
        u8::try_from(m).unwrap_or(1),
        u8::try_from(d).unwrap_or(1),
        u8::try_from(hh).unwrap_or(0),
        u8::try_from(mm).unwrap_or(0),
        u8::try_from(ss).unwrap_or(0),
        0,
    ]
}

fn date17(t: i64) -> [u8; 17] {
    let (y, m, d, hh, mm, ss) = civil(t);
    let s = format!("{:04}{m:02}{d:02}{hh:02}{mm:02}{ss:02}00", y.clamp(0, 9999));
    let mut out = [b'0'; 17];
    for (o, c) in out.iter_mut().zip(s.bytes()) {
        *o = c;
    }
    out[16] = 0;
    out
}

pub(crate) fn record(lba: u64, size: u64, mtime: i64, flags: u8, id: &[u8]) -> Vec<u8> {
    let len = rec_len(id.len());
    let mut r = vec![0u8; len];
    r[0] = u8::try_from(len).unwrap_or(0);
    put32_both(&mut r, 2, u32::try_from(lba).unwrap_or(0));
    put32_both(&mut r, 10, u32::try_from(size).unwrap_or(0));
    put_bytes(&mut r, 18, &date7(mtime));
    r[25] = flags;
    put16_both(&mut r, 28, 1);
    r[32] = u8::try_from(id.len()).unwrap_or(0);
    put_bytes(&mut r, 33, id);
    r
}

fn put_records(buf: &mut [u8], base: usize, recs: &[Vec<u8>]) {
    let mut used = 0usize;
    let mut sector = 0usize;
    for r in recs {
        if used + r.len() > SEC {
            sector += 1;
            used = 0;
        }
        put_bytes(buf, base + sector * SEC + used, r);
        used += r.len();
    }
}

fn volume_descriptor(
    kind: u8,
    label: Vec<u8>,
    joliet: bool,
    total: u64,
    t: &Tree,
    dirs: &[FlatDir],
    now: i64,
) -> Vec<u8> {
    let mut b = vec![0u8; SEC];
    b[0] = kind;
    put_bytes(&mut b, 1, b"CD001");
    b[6] = 1;
    let blank = |n: usize| -> Vec<u8> {
        if joliet {
            (0..n / 2).flat_map(|_| [0u8, b' ']).collect()
        } else {
            vec![b' '; n]
        }
    };
    put_bytes(&mut b, 8, &blank(32));
    let mut lab = label;
    lab.truncate(32);
    let mut full = blank(32);
    put_bytes(&mut full, 0, &lab);
    put_bytes(&mut b, 40, &full);
    put32_both(&mut b, 80, u32::try_from(total).unwrap_or(0));
    if joliet {
        put_bytes(&mut b, 88, b"%/E");
    }
    put16_both(&mut b, 120, 1);
    put16_both(&mut b, 124, 1);
    put16_both(&mut b, 128, 2048);
    put32_both(&mut b, 132, u32::try_from(t.pt_size).unwrap_or(0));
    put_bytes(
        &mut b,
        140,
        &u32::try_from(t.pt_l).unwrap_or(0).to_le_bytes(),
    );
    put_bytes(
        &mut b,
        148,
        &u32::try_from(t.pt_m).unwrap_or(0).to_be_bytes(),
    );
    let root = record(
        t.dir_lba.first().copied().unwrap_or(0),
        t.dir_size.first().copied().unwrap_or(SECTOR),
        dirs.first().map_or(now, |d| d.mtime),
        2,
        &[0],
    );
    put_bytes(&mut b, 156, &root);
    // Insiemi di caratteri testuali: tutti vuoti (spazi), tranne l'identificativo applicazione.
    for (at, n) in [(190usize, 128usize), (318, 128), (446, 128), (574, 128)] {
        put_bytes(&mut b, at, &blank(n));
    }
    for at in [702usize, 739, 776] {
        put_bytes(&mut b, at, &blank(36));
        b[at + 36] = 0x20;
    }
    let app: Vec<u8> = if joliet {
        "IsoDesk"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect()
    } else {
        b"ISODESK".to_vec()
    };
    let mut appid = blank(128);
    put_bytes(&mut appid, 0, &app);
    put_bytes(&mut b, 574, &appid);
    put_bytes(&mut b, 813, &date17(now));
    put_bytes(&mut b, 830, &date17(now));
    put_bytes(&mut b, 847, &[b'0'; 16]);
    put_bytes(&mut b, 864, &date17(now));
    b[881] = 1;
    b
}

fn boot_catalog(boot: &[BootEntry], lbas: &[u64]) -> Vec<u8> {
    let mut c = vec![0u8; SEC];
    let first_platform = boot.first().map_or(0, |b| b.platform);
    c[0] = 1;
    c[1] = first_platform;
    put_bytes(&mut c, 4, b"ISODESK");
    c[30] = 0x55;
    c[31] = 0xAA;
    let sum: u32 = c[..32]
        .chunks(2)
        .map(|w| u32::from(u16::from_le_bytes([w[0], w[1]])))
        .sum();
    let check = (0x1_0000u32 - (sum & 0xFFFF)) & 0xFFFF;
    put_bytes(&mut c, 28, &(check as u16).to_le_bytes());
    let mut at = 32usize;
    for (i, (b, &lba)) in boot.iter().zip(lbas).enumerate() {
        if i > 0 {
            c[at] = if i + 1 == boot.len() { 0x91 } else { 0x90 };
            c[at + 1] = b.platform;
            put_bytes(&mut c, at + 2, &1u16.to_le_bytes());
            at += 32;
        }
        c[at] = 0x88;
        c[at + 1] = b.media & 0x0F;
        put_bytes(&mut c, at + 6, &b.load_sectors.to_le_bytes());
        put_bytes(
            &mut c,
            at + 8,
            &u32::try_from(lba).unwrap_or(0).to_le_bytes(),
        );
        at += 32;
    }
    c
}

fn fill_tree(meta: &mut [u8], t: &Tree, l: &Layout, now: i64) {
    // Path table (little e big endian).
    for big in [false, true] {
        let mut at = usize::try_from(if big { t.pt_m } else { t.pt_l } * SECTOR).unwrap_or(0);
        for &i in &t.order {
            let id: &[u8] = t.dir_ids.get(i).map_or(&[0u8][..], Vec::as_slice);
            let parent = if i == 0 {
                1u16
            } else {
                let p = l.dirs.get(i).map_or(0, |d| d.parent);
                u16::try_from(t.pos_of.get(p).copied().unwrap_or(0) + 1).unwrap_or(1)
            };
            let lba = u32::try_from(t.dir_lba.get(i).copied().unwrap_or(0)).unwrap_or(0);
            if let Some(s) = meta.get_mut(at..at + 8) {
                s[0] = u8::try_from(id.len()).unwrap_or(1);
                s[1] = 0;
                if big {
                    s[2..6].copy_from_slice(&lba.to_be_bytes());
                    s[6..8].copy_from_slice(&parent.to_be_bytes());
                } else {
                    s[2..6].copy_from_slice(&lba.to_le_bytes());
                    s[6..8].copy_from_slice(&parent.to_le_bytes());
                }
            }
            put_bytes(meta, at + 8, id);
            at += 8 + id.len() + (id.len() % 2);
        }
    }
    // Directory.
    for &i in &t.order {
        let base = usize::try_from(t.dir_lba.get(i).copied().unwrap_or(0) * SECTOR).unwrap_or(0);
        let me = l.dirs.get(i);
        let parent = if i == 0 {
            0
        } else {
            me.map_or(0, |d| d.parent)
        };
        let par = l.dirs.get(parent);
        let mut recs = vec![
            record(
                t.dir_lba.get(i).copied().unwrap_or(0),
                t.dir_size.get(i).copied().unwrap_or(SECTOR),
                me.map_or(now, |d| d.mtime),
                2,
                &[0],
            ),
            record(
                t.dir_lba.get(parent).copied().unwrap_or(0),
                t.dir_size.get(parent).copied().unwrap_or(SECTOR),
                par.map_or(now, |d| d.mtime),
                2,
                &[1],
            ),
        ];
        if let Some(ch) = t.children.get(i) {
            for c in ch {
                if let Some(di) = c.dir {
                    recs.push(record(
                        t.dir_lba.get(di).copied().unwrap_or(0),
                        t.dir_size.get(di).copied().unwrap_or(SECTOR),
                        l.dirs.get(di).map_or(now, |d| d.mtime),
                        2,
                        &c.id,
                    ));
                } else if let Some(fi) = c.file {
                    if let Some(f) = l.files.get(fi) {
                        let n = n_extents(f.size);
                        for k in 0..n {
                            let start = k * MAX_EXTENT;
                            let len = f.size.saturating_sub(start).min(MAX_EXTENT);
                            let flags = if k + 1 < n { 0x80 } else { 0 };
                            recs.push(record(f.lba + start / SECTOR, len, f.mtime, flags, &c.id));
                        }
                    }
                }
            }
        }
        put_records(meta, base, &recs);
    }
}

pub(crate) fn copy_content(
    c: &Content,
    size: u64,
    name: &str,
    out: &mut dyn Write,
    done: &mut u64,
    total: u64,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<()> {
    let changed = || Error::msg(format!("«{name}» è cambiato o non è più leggibile"));
    let (path, parts): (&std::path::Path, Vec<(u64, u64)>) = match c {
        Content::Bytes(b) => {
            let n = usize::try_from(size).unwrap_or(usize::MAX);
            let data = b.get(..n).ok_or_else(changed)?;
            out.write_all(data)?;
            *done += size;
            if !progress(*done, total) {
                return Err(Error::Cancelled);
            }
            return Ok(());
        }
        Content::Disk(p) => (p.as_path(), vec![(0, size)]),
        Content::Image { path, offset, len } => (path.as_path(), vec![(*offset, *len)]),
        Content::Multi { path, parts } => (path.as_path(), parts.as_ref().clone()),
    };
    let mut file: Option<std::fs::File> = None;
    let mut buf = vec![0u8; 1 << 20];
    let mut left = size;
    for (offset, len) in parts {
        let mut part_left = len.min(left);
        left -= part_left;
        if offset == HOLE {
            buf.fill(0);
        } else {
            if file.is_none() {
                file = Some(std::fs::File::open(path).map_err(|_| changed())?);
            }
            if let Some(f) = file.as_mut() {
                f.seek(SeekFrom::Start(offset)).map_err(|_| changed())?;
            }
        }
        while part_left > 0 {
            let want = usize::try_from(part_left.min(buf.len() as u64)).unwrap_or(buf.len());
            let n = if offset == HOLE {
                want
            } else {
                let f = file.as_mut().ok_or_else(changed)?;
                let n = f.read(&mut buf[..want]).map_err(|_| changed())?;
                if n == 0 {
                    return Err(changed());
                }
                n
            };
            out.write_all(&buf[..n])?;
            part_left -= n as u64;
            *done += n as u64;
            if !progress(*done, total) {
                return Err(Error::Cancelled);
            }
        }
    }
    // Un intervallo più corto del dichiarato: si completa con zeri.
    let zeros = vec![0u8; 1 << 16];
    while left > 0 {
        let n = usize::try_from(left.min(zeros.len() as u64)).unwrap_or(zeros.len());
        out.write_all(&zeros[..n])?;
        left -= n as u64;
    }
    Ok(())
}

fn pad_to_sector(out: &mut dyn Write, written: u64) -> Result<()> {
    let rem = written % SECTOR;
    if rem != 0 {
        let pad = vec![0u8; usize::try_from(SECTOR - rem).unwrap_or(0)];
        out.write_all(&pad)?;
    }
    Ok(())
}

/// Scrive l'immagine. `progress(fatti, totali)` restituisce `false` per fermare.
/// Restituisce i byte scritti.
pub fn write_image(
    img: &Image,
    opts: Options,
    out: &mut dyn Write,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<u64> {
    let l = plan(img, opts)?;
    let now = crate::model::now();
    let mut meta = vec![
        0u8;
        usize::try_from(l.data_start * SECTOR)
            .map_err(|_| Error::msg("Immagine troppo grande"))?
    ];
    let mut sector = 16usize;
    let mut put_sector = |meta: &mut Vec<u8>, data: &[u8]| {
        put_bytes(meta, sector * SEC, data);
        sector += 1;
    };
    put_sector(
        &mut meta,
        &volume_descriptor(
            1,
            names::primary_label(&img.label).into_bytes(),
            false,
            l.total,
            &l.iso,
            &l.dirs,
            now,
        ),
    );
    if let Some(cat) = l.catalog_lba {
        let mut br = vec![0u8; SEC];
        put_bytes(&mut br, 1, b"CD001");
        br[6] = 1;
        put_bytes(&mut br, 7, b"EL TORITO SPECIFICATION");
        put_bytes(&mut br, 71, &u32::try_from(cat).unwrap_or(0).to_le_bytes());
        put_sector(&mut meta, &br);
    }
    if let Some(j) = &l.jol {
        let label: Vec<u8> = names::joliet_label(&img.label)
            .iter()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        put_sector(
            &mut meta,
            &volume_descriptor(2, label, true, l.total, j, &l.dirs, now),
        );
    }
    let mut term = vec![0u8; SEC];
    term[0] = 255;
    put_bytes(&mut term, 1, b"CD001");
    term[6] = 1;
    put_sector(&mut meta, &term);
    fill_tree(&mut meta, &l.iso, &l, now);
    if let Some(j) = &l.jol {
        fill_tree(&mut meta, j, &l, now);
    }
    if let Some(cat) = l.catalog_lba {
        let c = boot_catalog(&img.boot, &l.boot_lbas);
        put_bytes(&mut meta, usize::try_from(cat * SECTOR).unwrap_or(0), &c);
    }
    let total_bytes = l.total * SECTOR;
    out.write_all(&meta)?;
    let mut done: u64 = 0;
    let mut written = meta.len() as u64;
    // File in ordine di LBA.
    let mut order: Vec<usize> = (0..l.files.len()).collect();
    order.sort_by_key(|&i| l.files.get(i).map_or(0, |f| f.lba));
    for i in order {
        let Some(f) = l.files.get(i) else { continue };
        if f.size == 0 {
            continue;
        }
        copy_content(
            &f.content,
            f.size,
            &f.name,
            out,
            &mut done,
            total_bytes,
            progress,
        )?;
        written += f.size;
        pad_to_sector(out, written)?;
        written = written.div_ceil(SECTOR) * SECTOR;
    }
    for (c, len, _) in &l.hidden {
        copy_content(
            c,
            *len,
            "immagine di avvio",
            out,
            &mut done,
            total_bytes,
            progress,
        )?;
        written += *len;
        pad_to_sector(out, written)?;
        written = written.div_ceil(SECTOR) * SECTOR;
    }
    out.flush()?;
    progress(total_bytes, total_bytes);
    Ok(written)
}
