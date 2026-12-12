//! Modello in memoria di un'immagine: cartelle, file, etichetta e avvio.
//!
//! Gli indirizzi sono sempre percorsi di nomi (`["CARTELLA", "file.txt"]`), mai indici, così
//! restano validi dopo ogni modifica.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::{Error, Result};

/// Profondità massima accettata quando si legge un'immagine o una cartella del disco.
pub const MAX_DEPTH: usize = 64;
/// Numero massimo di voci accettate in una sola volta (difesa da immagini o cartelle ostili).
pub const MAX_ENTRIES: usize = 2_000_000;

/// Da dove si leggono i byte di un file quando si salva o si estrae.
#[derive(Clone, Debug)]
pub enum Content {
    /// Byte già in memoria.
    Bytes(Arc<Vec<u8>>),
    /// Un file del disco.
    Disk(Arc<PathBuf>),
    /// Un intervallo dell'immagine aperta.
    Image {
        path: Arc<PathBuf>,
        offset: u64,
        len: u64,
    },
    /// Più intervalli dell'immagine aperta, da leggere in sequenza (file frammentati di UDF).
    /// Un intervallo con `offset == HOLE` è fatto di zeri.
    Multi {
        path: Arc<PathBuf>,
        parts: Arc<Vec<(u64, u64)>>,
    },
}

/// Segna un intervallo vuoto (zeri) dentro `Content::Multi`.
pub const HOLE: u64 = u64::MAX;

#[derive(Clone, Debug)]
pub struct File {
    pub name: String,
    pub size: u64,
    pub mtime: i64,
    pub content: Content,
}

#[derive(Clone, Debug, Default)]
pub struct Dir {
    pub name: String,
    pub mtime: i64,
    pub files: Vec<File>,
    pub dirs: Vec<Dir>,
}

/// L'immagine di avvio di una voce El Torito.
#[derive(Clone, Debug)]
pub enum BootImage {
    /// Un file dell'albero, indicato col suo percorso (`DIR/FILE`).
    InTree(String),
    /// Un blocco non elencato nelle cartelle (si scrive comunque nell'immagine).
    Hidden(Content, u64),
}

#[derive(Clone, Debug)]
pub struct BootEntry {
    /// 0 = BIOS (x86), 0xEF = UEFI.
    pub platform: u8,
    /// 0 = nessuna emulazione, 1..=4 = emulazione floppy/disco.
    pub media: u8,
    /// Settori da 512 byte caricati all'avvio.
    pub load_sectors: u16,
    pub image: BootImage,
}

#[derive(Clone, Debug)]
pub struct Image {
    pub label: String,
    pub root: Dir,
    pub boot: Vec<BootEntry>,
}

impl Default for Image {
    fn default() -> Self {
        Image {
            label: "NUOVO_DISCO".to_string(),
            root: Dir::default(),
            boot: Vec::new(),
        }
    }
}

pub fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Un nome valido per una voce: non vuoto, senza separatori, né `.` / `..`, né caratteri di
/// controllo, lungo al massimo 255 byte.
pub fn check_name(name: &str) -> Result<()> {
    let bad = name.is_empty()
        || name == "."
        || name == ".."
        || name.len() > 255
        || name
            .chars()
            .any(|c| c == '/' || c == '\\' || c.is_control());
    if bad {
        Err(Error::Msg(format!("Nome non valido: «{name}»")))
    } else {
        Ok(())
    }
}

/// Spezza un percorso `A/B/C` nei suoi nomi, scartando le parti vuote.
pub fn split_path(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn join_path(parts: &[String]) -> String {
    parts.join("/")
}

impl Dir {
    pub fn find_dir(&self, path: &[String]) -> Option<&Dir> {
        let mut cur = self;
        for p in path {
            cur = cur.dirs.iter().find(|d| same_name(&d.name, p))?;
        }
        Some(cur)
    }

    pub fn find_dir_mut(&mut self, path: &[String]) -> Option<&mut Dir> {
        let mut cur = self;
        for p in path {
            cur = cur.dirs.iter_mut().find(|d| same_name(&d.name, p))?;
        }
        Some(cur)
    }

    pub fn find_file(&self, path: &[String]) -> Option<&File> {
        let (name, parent) = path.split_last()?;
        self.find_dir(parent)?
            .files
            .iter()
            .find(|f| same_name(&f.name, name))
    }

    /// Numero di file e di cartelle contenuti (ricorsivo).
    pub fn counts(&self) -> (usize, usize) {
        let mut files = self.files.len();
        let mut dirs = self.dirs.len();
        for d in &self.dirs {
            let (f, s) = d.counts();
            files = files.saturating_add(f);
            dirs = dirs.saturating_add(s);
        }
        (files, dirs)
    }

    /// Somma delle dimensioni dei file (ricorsiva, saturante).
    pub fn bytes(&self) -> u64 {
        let own = self
            .files
            .iter()
            .fold(0u64, |a, f| a.saturating_add(f.size));
        self.dirs
            .iter()
            .fold(own, |a, d| a.saturating_add(d.bytes()))
    }

    /// Aggiunge o sostituisce un file in questa cartella. Un file con lo stesso nome viene
    /// rimpiazzato; una cartella con lo stesso nome blocca l'operazione.
    pub fn put_file(&mut self, file: File) -> Result<()> {
        check_name(&file.name)?;
        if self.dirs.iter().any(|d| same_name(&d.name, &file.name)) {
            return Err(Error::Msg(format!(
                "Esiste già una cartella chiamata «{}»",
                file.name
            )));
        }
        match self
            .files
            .iter_mut()
            .find(|f| same_name(&f.name, &file.name))
        {
            Some(old) => *old = file,
            None => self.files.push(file),
        }
        Ok(())
    }

    /// Crea (se manca) la sottocartella `name` e la restituisce.
    pub fn ensure_dir(&mut self, name: &str, mtime: i64) -> Result<&mut Dir> {
        check_name(name)?;
        if self.files.iter().any(|f| same_name(&f.name, name)) {
            return Err(Error::Msg(format!("Esiste già un file chiamato «{name}»")));
        }
        let pos = match self.dirs.iter().position(|d| same_name(&d.name, name)) {
            Some(p) => p,
            None => {
                self.dirs.push(Dir {
                    name: name.to_string(),
                    mtime,
                    ..Dir::default()
                });
                self.dirs.len() - 1
            }
        };
        self.dirs
            .get_mut(pos)
            .ok_or_else(|| Error::Msg("Cartella non trovata".into()))
    }

    pub fn sort(&mut self) {
        self.files.sort_by_key(|f| f.name.to_lowercase());
        self.dirs.sort_by_key(|d| d.name.to_lowercase());
        for d in &mut self.dirs {
            d.sort();
        }
    }
}

/// Secondi Unix da un orario di sistema (0 se prima del 1970).
pub fn unix_secs(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

pub fn now() -> i64 {
    unix_secs(std::time::SystemTime::now())
}

/// Risultato dell'importazione di un file o di una cartella dal disco.
#[derive(Debug, Default)]
pub struct Imported {
    pub files: usize,
    pub dirs: usize,
    /// Voci saltate (collegamenti simbolici, file illeggibili, troppo grandi…).
    pub skipped: Vec<String>,
}

fn disk_file(path: &Path) -> Result<File> {
    let meta = std::fs::metadata(path)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| Error::Msg("Percorso senza nome".into()))?;
    Ok(File {
        name,
        size: meta.len(),
        mtime: meta.modified().map(unix_secs).unwrap_or(0),
        content: Content::Disk(Arc::new(path.to_path_buf())),
    })
}

impl Image {
    /// Aggiunge un file del disco nella cartella `at`.
    pub fn add_disk_file(&mut self, at: &[String], path: &Path) -> Result<()> {
        let f = disk_file(path)?;
        let dir = self
            .root
            .find_dir_mut(at)
            .ok_or_else(|| Error::Msg("Cartella di destinazione non trovata".into()))?;
        dir.put_file(f)
    }

    /// Aggiunge una cartella del disco (con tutto il contenuto) dentro `at`.
    /// Con `contents_only` mette nella cartella `at` il contenuto invece della cartella stessa.
    pub fn add_disk_dir(
        &mut self,
        at: &[String],
        path: &Path,
        contents_only: bool,
    ) -> Result<Imported> {
        let mut report = Imported::default();
        let dest = self
            .root
            .find_dir_mut(at)
            .ok_or_else(|| Error::Msg("Cartella di destinazione non trovata".into()))?;
        let mtime = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .map(unix_secs)
            .unwrap_or(0);
        if contents_only {
            scan_into(dest, path, 0, &mut report)?;
        } else {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .ok_or_else(|| Error::Msg("Percorso senza nome".into()))?;
            let sub = dest.ensure_dir(&name, mtime)?;
            report.dirs += 1;
            scan_into(sub, path, 0, &mut report)?;
        }
        Ok(report)
    }

    pub fn make_dir(&mut self, at: &[String], name: &str) -> Result<()> {
        let dir = self
            .root
            .find_dir_mut(at)
            .ok_or_else(|| Error::Msg("Cartella non trovata".into()))?;
        if dir.dirs.iter().any(|d| same_name(&d.name, name)) {
            return Err(Error::Msg(format!("Esiste già «{name}»")));
        }
        dir.ensure_dir(name, now()).map(|_| ())
    }

    /// Elimina un file o una cartella di `at`.
    pub fn remove(&mut self, at: &[String], name: &str) -> Result<()> {
        let dir = self
            .root
            .find_dir_mut(at)
            .ok_or_else(|| Error::Msg("Cartella non trovata".into()))?;
        let before = dir.files.len() + dir.dirs.len();
        dir.files.retain(|f| !same_name(&f.name, name));
        dir.dirs.retain(|d| !same_name(&d.name, name));
        if dir.files.len() + dir.dirs.len() == before {
            return Err(Error::Msg(format!("«{name}» non trovato")));
        }
        // I riferimenti all'avvio verso file cancellati non hanno più senso.
        let prefix = {
            let mut p = at.to_vec();
            p.push(name.to_string());
            join_path(&p).to_lowercase()
        };
        self.boot.retain(|b| match &b.image {
            BootImage::InTree(p) => {
                let p = p.to_lowercase();
                p != prefix && !p.starts_with(&format!("{prefix}/"))
            }
            BootImage::Hidden(..) => true,
        });
        Ok(())
    }

    pub fn rename(&mut self, at: &[String], old: &str, new: &str) -> Result<()> {
        check_name(new)?;
        let dir = self
            .root
            .find_dir_mut(at)
            .ok_or_else(|| Error::Msg("Cartella non trovata".into()))?;
        if !same_name(old, new)
            && (dir.files.iter().any(|f| same_name(&f.name, new))
                || dir.dirs.iter().any(|d| same_name(&d.name, new)))
        {
            return Err(Error::Msg(format!("Esiste già «{new}»")));
        }
        let old_full = {
            let mut p = at.to_vec();
            p.push(old.to_string());
            join_path(&p)
        };
        let new_full = {
            let mut p = at.to_vec();
            p.push(new.to_string());
            join_path(&p)
        };
        if let Some(f) = dir.files.iter_mut().find(|f| same_name(&f.name, old)) {
            f.name = new.to_string();
        } else if let Some(d) = dir.dirs.iter_mut().find(|d| same_name(&d.name, old)) {
            d.name = new.to_string();
        } else {
            return Err(Error::Msg(format!("«{old}» non trovato")));
        }
        for b in &mut self.boot {
            if let BootImage::InTree(p) = &mut b.image {
                let low = p.to_lowercase();
                let o = old_full.to_lowercase();
                if low == o {
                    *p = new_full.clone();
                } else if low.starts_with(&format!("{o}/")) {
                    let rest: String = p.chars().skip(old_full.chars().count()).collect();
                    *p = format!("{new_full}{rest}");
                }
            }
        }
        Ok(())
    }

    /// Imposta una voce di avvio: il file indicato (percorso `DIR/FILE`) diventa l'immagine di
    /// avvio BIOS. Sostituisce le voci BIOS precedenti.
    pub fn set_boot_file(&mut self, path: &str, load_sectors: u16) -> Result<()> {
        let parts = split_path(path);
        if self.root.find_file(&parts).is_none() {
            return Err(Error::Msg(format!("«{path}» non è un file dell'immagine")));
        }
        self.boot.retain(|b| b.platform != 0);
        self.boot.insert(
            0,
            BootEntry {
                platform: 0,
                media: 0,
                load_sectors,
                image: BootImage::InTree(join_path(&parts)),
            },
        );
        Ok(())
    }

    pub fn clear_boot(&mut self) {
        self.boot.clear();
    }
}

fn scan_into(dest: &mut Dir, path: &Path, depth: usize, report: &mut Imported) -> Result<()> {
    if depth >= MAX_DEPTH {
        report
            .skipped
            .push(format!("{} (troppo in profondità)", path.display()));
        return Ok(());
    }
    let rd = std::fs::read_dir(path)?;
    let mut items: Vec<PathBuf> = Vec::new();
    for e in rd {
        match e {
            Ok(e) => items.push(e.path()),
            Err(err) => report.skipped.push(format!("{} ({err})", path.display())),
        }
        if items.len() > MAX_ENTRIES {
            return Err(Error::Msg("Troppe voci nella cartella".into()));
        }
    }
    items.sort();
    for p in items {
        let meta = match std::fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(err) => {
                report.skipped.push(format!("{} ({err})", p.display()));
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            report
                .skipped
                .push(format!("{} (collegamento simbolico)", p.display()));
            continue;
        }
        let name = match p.file_name() {
            Some(n) => n.to_string_lossy().into_owned(),
            None => continue,
        };
        if check_name(&name).is_err() {
            report
                .skipped
                .push(format!("{} (nome non valido)", p.display()));
            continue;
        }
        if meta.is_dir() {
            let mtime = meta.modified().map(unix_secs).unwrap_or(0);
            match dest.ensure_dir(&name, mtime) {
                Ok(sub) => {
                    report.dirs += 1;
                    scan_into(sub, &p, depth + 1, report)?;
                }
                Err(err) => report.skipped.push(format!("{} ({err})", p.display())),
            }
        } else if meta.is_file() {
            let file = File {
                name,
                size: meta.len(),
                mtime: meta.modified().map(unix_secs).unwrap_or(0),
                content: Content::Disk(Arc::new(p.clone())),
            };
            match dest.put_file(file) {
                Ok(()) => report.files += 1,
                Err(err) => report.skipped.push(format!("{} ({err})", p.display())),
            }
        } else {
            report
                .skipped
                .push(format!("{} (non è un file)", p.display()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes_file(name: &str, data: &[u8]) -> File {
        File {
            name: name.into(),
            size: data.len() as u64,
            mtime: 0,
            content: Content::Bytes(Arc::new(data.to_vec())),
        }
    }

    #[test]
    fn names_are_validated() {
        for bad in ["", ".", "..", "a/b", "a\\b", "x\u{0}y"] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
        assert!(check_name("Relazione finale.docx").is_ok());
        assert!(check_name(&"x".repeat(256)).is_err());
    }

    #[test]
    fn put_replaces_files_and_refuses_clashes_with_folders() {
        let mut d = Dir::default();
        d.put_file(bytes_file("A.txt", b"1")).unwrap();
        d.put_file(bytes_file("a.TXT", b"22")).unwrap();
        assert_eq!(d.files.len(), 1);
        assert_eq!(d.files[0].size, 2);
        d.ensure_dir("Cart", 0).unwrap();
        assert!(d.put_file(bytes_file("cart", b"")).is_err());
        assert!(d.ensure_dir("A.txt", 0).is_err());
    }

    #[test]
    fn remove_rename_and_boot_references_follow() {
        let mut img = Image::default();
        img.root.ensure_dir("BOOT", 0).unwrap();
        img.root
            .find_dir_mut(&["BOOT".into()])
            .unwrap()
            .put_file(bytes_file("boot.img", b"xxxx"))
            .unwrap();
        img.set_boot_file("BOOT/boot.img", 4).unwrap();
        assert!(img.set_boot_file("BOOT/manca.img", 4).is_err());
        img.rename(&[], "BOOT", "AVVIO").unwrap();
        match &img.boot[0].image {
            BootImage::InTree(p) => assert_eq!(p, "AVVIO/boot.img"),
            BootImage::Hidden(..) => panic!("atteso un file"),
        }
        img.rename(&["AVVIO".into()], "boot.img", "b.img").unwrap();
        assert!(matches!(&img.boot[0].image, BootImage::InTree(p) if p == "AVVIO/b.img"));
        img.remove(&[], "AVVIO").unwrap();
        assert!(img.boot.is_empty());
        assert!(img.remove(&[], "AVVIO").is_err());
        assert!(img.rename(&[], "x", "..").is_err());
    }

    #[test]
    fn counting_and_sizes_saturate() {
        let mut d = Dir::default();
        let mut f = bytes_file("a", b"");
        f.size = u64::MAX;
        d.put_file(f).unwrap();
        let mut g = bytes_file("b", b"");
        g.size = 10;
        d.ensure_dir("s", 0).unwrap().put_file(g).unwrap();
        assert_eq!(d.bytes(), u64::MAX);
        assert_eq!(d.counts(), (2, 1));
    }

    #[test]
    fn importing_a_disk_folder_skips_symlinks_and_reports() {
        let base = std::env::temp_dir().join(format!("isodesk-model-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(base.join("a.txt"), b"abc").unwrap();
        std::fs::write(base.join("sub").join("b.txt"), b"de").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("a.txt"), base.join("link")).unwrap();
        let mut img = Image::default();
        let rep = img.add_disk_dir(&[], &base, false).unwrap();
        let top = base.file_name().unwrap().to_string_lossy().into_owned();
        let d = img.root.find_dir(std::slice::from_ref(&top)).unwrap();
        assert_eq!(d.counts(), (2, 1));
        assert_eq!(rep.files, 2);
        #[cfg(unix)]
        assert_eq!(rep.skipped.len(), 1);
        let mut flat = Image::default();
        flat.add_disk_dir(&[], &base, true).unwrap();
        assert_eq!(flat.root.files.len(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }
}
