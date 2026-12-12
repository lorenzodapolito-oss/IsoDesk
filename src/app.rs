//! Interfaccia di IsoDesk: elenco cartelle, elenco file, barra della capacità del disco.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use eframe::egui::{self, Color32, RichText, Sense};

use crate::error::{Error, Result};
use crate::extract::{extract_dir, extract_file, safe_name, Extracted};
use crate::iso::civil;
use crate::iso::read::{self, Parsed, ReadOptions};
use crate::iso::write::{estimate_size, write_image, Options};
use crate::model::{join_path, split_path, BootEntry, BootImage, Dir, File, Image};
use crate::theme;

pub const APP_TITLE: &str = "IsoDesk";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Supporti ottici: nome e capacità in byte.
pub const MEDIA: [(&str, u64); 6] = [
    ("CD 650 MB", 681_984_000),
    ("CD 700 MB", 737_280_000),
    ("DVD 4,7 GB", 4_700_372_992),
    ("DVD doppio strato 8,5 GB", 8_543_666_176),
    ("Blu-ray 25 GB", 25_025_314_816),
    ("Blu-ray 50 GB", 50_050_629_632),
];

/// Dimensione leggibile, con la virgola decimale.
pub fn fmt_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64;
    let mut u = 0usize;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u]).replace('.', ",")
}

pub fn fmt_date(t: i64) -> String {
    if t <= 0 {
        return String::new();
    }
    let (y, m, d, hh, mm, _) = civil(t);
    format!("{d:02}/{m:02}/{y:04} {hh:02}:{mm:02}")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortBy {
    Name,
    Size,
    Date,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
}

pub fn rows_of(dir: &Dir, by: SortBy, ascending: bool) -> Vec<Row> {
    let mut dirs: Vec<Row> = dir
        .dirs
        .iter()
        .map(|d| Row {
            name: d.name.clone(),
            is_dir: true,
            size: d.bytes(),
            mtime: d.mtime,
        })
        .collect();
    let mut files: Vec<Row> = dir
        .files
        .iter()
        .map(|f| Row {
            name: f.name.clone(),
            is_dir: false,
            size: f.size,
            mtime: f.mtime,
        })
        .collect();
    for list in [&mut dirs, &mut files] {
        match by {
            SortBy::Name => list.sort_by_key(|r| r.name.to_lowercase()),
            SortBy::Size => list.sort_by_key(|r| (r.size, r.name.to_lowercase())),
            SortBy::Date => list.sort_by_key(|r| (r.mtime, r.name.to_lowercase())),
        }
        if !ascending {
            list.reverse();
        }
    }
    // Le cartelle stanno sempre in cima.
    dirs.extend(files);
    dirs
}

enum Msg {
    Progress(u64, u64),
    Saved(Result<(PathBuf, Parsed)>),
    Extracted(Result<Extracted>),
}

struct Task {
    title: String,
    done: u64,
    total: u64,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Msg>,
}

#[derive(Clone, Debug)]
enum Action {
    Delete,
    NewImage,
    OpenImage,
    Quit,
}

enum Dialog {
    Info {
        title: String,
        text: String,
    },
    Ask {
        title: String,
        text: String,
        action: Action,
    },
    NewFolder(String),
    Rename {
        old: String,
        value: String,
    },
    Boot {
        file: Option<String>,
        uefi: bool,
        sectors: u16,
    },
    Properties,
}

/// Salva l'immagine in `dest` passando da un file temporaneo e la rilegge: i file dell'immagine
/// puntano così al nuovo file, anche se si è sovrascritto quello aperto.
pub fn do_save(
    image: &Image,
    dest: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Parsed> {
    let mut tmp = dest.as_os_str().to_owned();
    tmp.push(".isodesk-tmp");
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let f = std::fs::File::create(&tmp)?;
        let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
        write_image(image, Options::default(), &mut w, &mut |d, t| {
            progress(d, t);
            !cancel.load(Ordering::Relaxed)
        })?;
        use std::io::Write;
        w.flush()?;
        drop(w);
        std::fs::rename(&tmp, dest)?;
        read::open(dest, ReadOptions::default())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

pub struct App {
    pub image: Image,
    pub path: Option<PathBuf>,
    pub dirty: bool,
    pub cwd: Vec<String>,
    pub selection: BTreeSet<String>,
    anchor: Option<usize>,
    pub sort_by: SortBy,
    pub ascending: bool,
    pub size_bytes: u64,
    pub size_error: Option<String>,
    pub media: usize,
    pub notes: Vec<String>,
    pub status: String,
    task: Option<Task>,
    dialog: Option<Dialog>,
    quit_ok: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply(&cc.egui_ctx);
        let mut app = Self::blank();
        if let Some(arg) = std::env::args_os().nth(1) {
            app.open_path(Path::new(&arg));
        }
        app
    }

    pub fn blank() -> Self {
        let mut a = App {
            image: Image::default(),
            path: None,
            dirty: false,
            cwd: Vec::new(),
            selection: BTreeSet::new(),
            anchor: None,
            sort_by: SortBy::Name,
            ascending: true,
            size_bytes: 0,
            size_error: None,
            media: 1,
            notes: Vec::new(),
            status: "Trascina qui file e cartelle per aggiungerli all'immagine.".into(),
            task: None,
            dialog: None,
            quit_ok: false,
        };
        a.recalc();
        a
    }

    fn info(&mut self, title: &str, text: impl Into<String>) {
        self.dialog = Some(Dialog::Info {
            title: title.into(),
            text: text.into(),
        });
    }

    /// Ricalcola la dimensione che avrà l'immagine.
    pub fn recalc(&mut self) {
        match estimate_size(&self.image, Options::default()) {
            Ok(n) => {
                self.size_bytes = n;
                self.size_error = None;
            }
            Err(e) => self.size_error = Some(e.to_string()),
        }
    }

    fn touch(&mut self) {
        self.dirty = true;
        self.recalc();
    }

    pub fn current_dir(&self) -> &Dir {
        self.image
            .root
            .find_dir(&self.cwd)
            .unwrap_or(&self.image.root)
    }

    pub fn rows(&self) -> Vec<Row> {
        rows_of(self.current_dir(), self.sort_by, self.ascending)
    }

    pub fn enter(&mut self, name: &str) {
        let mut p = self.cwd.clone();
        p.push(name.to_string());
        if self.image.root.find_dir(&p).is_some() {
            self.cwd = p;
            self.selection.clear();
            self.anchor = None;
        }
    }

    pub fn go_up(&mut self) {
        if self.cwd.pop().is_some() {
            self.selection.clear();
            self.anchor = None;
        }
    }

    pub fn go_to(&mut self, path: Vec<String>) {
        if self.image.root.find_dir(&path).is_some() {
            self.cwd = path;
            self.selection.clear();
            self.anchor = None;
        }
    }

    /// Clic su una riga: semplice, con Ctrl (alterna) o con Maiusc (intervallo).
    pub fn click_row(&mut self, index: usize, ctrl: bool, shift: bool) {
        let rows = self.rows();
        let Some(r) = rows.get(index) else { return };
        if shift {
            let from = self
                .anchor
                .unwrap_or(index)
                .min(rows.len().saturating_sub(1));
            let (a, b) = (from.min(index), from.max(index));
            if !ctrl {
                self.selection.clear();
            }
            for r in rows.iter().take(b + 1).skip(a) {
                self.selection.insert(r.name.clone());
            }
        } else if ctrl {
            if !self.selection.remove(&r.name) {
                self.selection.insert(r.name.clone());
            }
            self.anchor = Some(index);
        } else {
            self.selection.clear();
            self.selection.insert(r.name.clone());
            self.anchor = Some(index);
        }
    }

    pub fn select_all(&mut self) {
        self.selection = self.rows().into_iter().map(|r| r.name).collect();
    }

    /// Aggiunge file o cartelle del disco alla cartella corrente.
    pub fn add_paths(&mut self, paths: &[PathBuf]) {
        let mut files = 0usize;
        let mut dirs = 0usize;
        let mut problems: Vec<String> = Vec::new();
        for p in paths {
            let cwd = self.cwd.clone();
            if p.is_dir() {
                match self.image.add_disk_dir(&cwd, p, false) {
                    Ok(r) => {
                        files += r.files;
                        dirs += r.dirs;
                        problems.extend(r.skipped);
                    }
                    Err(e) => problems.push(format!("{}: {e}", p.display())),
                }
            } else {
                match self.image.add_disk_file(&cwd, p) {
                    Ok(()) => files += 1,
                    Err(e) => problems.push(format!("{}: {e}", p.display())),
                }
            }
        }
        if files + dirs > 0 {
            self.touch();
        }
        self.status = format!("Aggiunti {files} file e {dirs} cartelle.");
        if !problems.is_empty() {
            let shown: Vec<String> = problems.iter().take(12).cloned().collect();
            let more = problems.len().saturating_sub(12);
            let mut text = format!(
                "Alcune voci non sono state aggiunte:\n\n{}",
                shown.join("\n")
            );
            if more > 0 {
                text.push_str(&format!("\n… e altre {more}"));
            }
            self.info("Attenzione", text);
        }
    }

    pub fn add_folder_contents(&mut self, path: &Path) {
        let cwd = self.cwd.clone();
        match self.image.add_disk_dir(&cwd, path, true) {
            Ok(r) => {
                self.touch();
                self.status = format!("Aggiunti {} file e {} cartelle.", r.files, r.dirs);
            }
            Err(e) => self.info("Errore", e.to_string()),
        }
    }

    pub fn new_folder(&mut self, name: &str) {
        let cwd = self.cwd.clone();
        match self.image.make_dir(&cwd, name.trim()) {
            Ok(()) => self.touch(),
            Err(e) => self.info("Errore", e.to_string()),
        }
    }

    pub fn delete_selected(&mut self) {
        let names: Vec<String> = self.selection.iter().cloned().collect();
        let cwd = self.cwd.clone();
        let mut n = 0usize;
        for name in names {
            match self.image.remove(&cwd, &name) {
                Ok(()) => n += 1,
                Err(e) => self.info("Errore", e.to_string()),
            }
        }
        self.selection.clear();
        self.anchor = None;
        if n > 0 {
            self.touch();
            self.status = format!("Eliminate {n} voci.");
        }
    }

    pub fn rename(&mut self, old: &str, new: &str) {
        let cwd = self.cwd.clone();
        match self.image.rename(&cwd, old, new.trim()) {
            Ok(()) => {
                self.selection.clear();
                self.selection.insert(new.trim().to_string());
                self.touch();
            }
            Err(e) => self.info("Errore", e.to_string()),
        }
    }

    /// Percorso completo (`A/B/file`) di una voce della cartella corrente.
    pub fn full_path(&self, name: &str) -> String {
        let mut p = self.cwd.clone();
        p.push(name.to_string());
        join_path(&p)
    }

    pub fn set_boot(&mut self, name: &str, uefi: bool, sectors: u16) {
        let path = self.full_path(name);
        let parts = split_path(&path);
        if self.image.root.find_file(&parts).is_none() {
            self.info("Avvio", "Scegli un file, non una cartella.");
            return;
        }
        let entry = BootEntry {
            platform: if uefi { 0xEF } else { 0 },
            media: 0,
            load_sectors: sectors,
            image: BootImage::InTree(path),
        };
        self.image.boot.retain(|b| b.platform != entry.platform);
        self.image.boot.push(entry);
        self.image.boot.sort_by_key(|b| b.platform);
        self.touch();
    }

    fn reset_view(&mut self) {
        self.cwd.clear();
        self.selection.clear();
        self.anchor = None;
    }

    pub fn new_image(&mut self) {
        self.image = Image::default();
        self.path = None;
        self.dirty = false;
        self.notes.clear();
        self.reset_view();
        self.recalc();
        self.status = "Nuova immagine.".into();
    }

    pub fn open_path(&mut self, path: &Path) {
        match read::open(path, ReadOptions::default()) {
            Ok(p) => {
                let udf = p.used_udf;
                self.adopt(p, path.to_path_buf());
                self.status = format!("Aperta: {}", path.display());
                if udf {
                    self.status
                        .push_str(" (volume UDF: salvando diventa ISO 9660 + Joliet)");
                }
            }
            Err(e) => self.info("Impossibile aprire", format!("{}\n\n{e}", path.display())),
        }
    }

    fn adopt(&mut self, parsed: Parsed, path: PathBuf) {
        let keep = self.cwd.clone();
        self.image = parsed.image;
        self.notes = parsed.notes;
        self.path = Some(path);
        self.dirty = false;
        self.reset_view();
        if self.image.root.find_dir(&keep).is_some() {
            self.cwd = keep;
        }
        self.recalc();
    }

    fn start_save(&mut self, dest: PathBuf) {
        if self.task.is_some() {
            return;
        }
        let image = self.image.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx): (Sender<Msg>, Receiver<Msg>) = channel();
        let c2 = Arc::clone(&cancel);
        let d2 = dest.clone();
        std::thread::spawn(move || {
            let tx2 = tx.clone();
            let r = do_save(&image, &d2, &c2, &mut |d, t| {
                let _ = tx2.send(Msg::Progress(d, t));
            });
            let _ = tx.send(Msg::Saved(r.map(|p| (d2, p))));
        });
        self.task = Some(Task {
            title: format!("Salvo {}", dest.display()),
            done: 0,
            total: self.size_bytes,
            cancel,
            rx,
        });
    }

    pub fn save(&mut self) {
        match self.path.clone() {
            Some(p) => self.start_save(p),
            None => self.save_as(),
        }
    }

    pub fn save_as(&mut self) {
        let mut dlg = rfd::FileDialog::new()
            .add_filter("Immagine ISO", &["iso"])
            .set_file_name(format!("{}.iso", safe_name(&self.image.label)));
        if let Some(dir) = self.path.as_ref().and_then(|p| p.parent()) {
            dlg = dlg.set_directory(dir);
        }
        if let Some(p) = dlg.save_file() {
            let p = if p.extension().is_none() {
                p.with_extension("iso")
            } else {
                p
            };
            self.start_save(p);
        }
    }

    fn selected_dirs_and_files(&self) -> (Vec<Dir>, Vec<File>) {
        let cur = self.current_dir();
        let dirs = cur
            .dirs
            .iter()
            .filter(|d| self.selection.contains(&d.name))
            .cloned()
            .collect();
        let files = cur
            .files
            .iter()
            .filter(|f| self.selection.contains(&f.name))
            .cloned()
            .collect();
        (dirs, files)
    }

    fn start_extract(&mut self, dirs: Vec<Dir>, files: Vec<File>, dest: PathBuf) {
        if self.task.is_some() {
            return;
        }
        let total: u64 = dirs
            .iter()
            .map(Dir::bytes)
            .chain(files.iter().map(|f| f.size))
            .fold(0u64, u64::saturating_add);
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let c2 = Arc::clone(&cancel);
        let shown = dest.display().to_string();
        std::thread::spawn(move || {
            let mut report = Extracted::default();
            let mut done = 0u64;
            let mut progress = |d: u64, t: u64| {
                let _ = tx.send(Msg::Progress(d, t));
                !c2.load(Ordering::Relaxed)
            };
            let res = (|| -> Result<()> {
                std::fs::create_dir_all(&dest)?;
                let mut used = BTreeSet::new();
                for d in &dirs {
                    let name = unique(&mut used, safe_name(&d.name));
                    extract_dir(
                        d,
                        &dest.join(name),
                        &mut done,
                        total,
                        &mut progress,
                        &mut report,
                    )?;
                }
                for f in &files {
                    let name = unique(&mut used, safe_name(&f.name));
                    match extract_file(f, &dest.join(name), &mut done, total, &mut progress) {
                        Ok(()) => report.files += 1,
                        Err(Error::Cancelled) => return Err(Error::Cancelled),
                        Err(e) => report.errors.push(format!("{}: {e}", f.name)),
                    }
                }
                Ok(())
            })();
            let _ = tx.send(Msg::Extracted(res.map(|()| report)));
        });
        self.task = Some(Task {
            title: format!("Estraggo in {shown}"),
            done: 0,
            total,
            cancel,
            rx,
        });
    }

    pub fn extract_selection(&mut self) {
        let (dirs, files) = self.selected_dirs_and_files();
        if dirs.is_empty() && files.is_empty() {
            self.info("Estrai", "Seleziona prima qualcosa da estrarre.");
            return;
        }
        if let Some(dest) = rfd::FileDialog::new().set_title("Estrai in…").pick_folder() {
            self.start_extract(dirs, files, dest);
        }
    }

    pub fn extract_all(&mut self) {
        let root = self.image.root.clone();
        if let Some(dest) = rfd::FileDialog::new()
            .set_title("Estrai tutto in…")
            .pick_folder()
        {
            self.start_extract(root.dirs, root.files, dest);
        }
    }

    fn pump(&mut self) {
        let mut finished: Option<Msg> = None;
        if let Some(t) = &mut self.task {
            while let Ok(m) = t.rx.try_recv() {
                match m {
                    Msg::Progress(d, tot) => {
                        t.done = d;
                        t.total = tot.max(1);
                    }
                    other => finished = Some(other),
                }
            }
        }
        let Some(m) = finished else { return };
        self.task = None;
        match m {
            Msg::Saved(Ok((path, parsed))) => {
                self.adopt(parsed, path.clone());
                self.status = format!("Salvata: {}", path.display());
            }
            Msg::Saved(Err(Error::Cancelled)) => self.status = "Salvataggio annullato.".into(),
            Msg::Saved(Err(e)) => self.info("Salvataggio non riuscito", e.to_string()),
            Msg::Extracted(Ok(r)) => {
                self.status = format!("Estratti {} file.", r.files);
                if !r.errors.is_empty() {
                    let t = r
                        .errors
                        .iter()
                        .take(12)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.info("Alcuni file non sono stati estratti", t);
                }
            }
            Msg::Extracted(Err(Error::Cancelled)) => self.status = "Estrazione annullata.".into(),
            Msg::Extracted(Err(e)) => self.info("Estrazione non riuscita", e.to_string()),
            Msg::Progress(..) => {}
        }
    }

    fn ask_unsaved(&mut self, action: Action, title: &str) -> bool {
        if self.dirty {
            self.dialog = Some(Dialog::Ask {
                title: title.into(),
                text: "L'immagine ha modifiche non salvate. Continuare e perderle?".into(),
                action,
            });
            false
        } else {
            true
        }
    }

    fn run_action(&mut self, a: Action) {
        match a {
            Action::Delete => self.delete_selected(),
            Action::NewImage => self.new_image(),
            Action::OpenImage => self.pick_and_open(),
            Action::Quit => self.quit_ok = true,
        }
    }

    fn pick_and_open(&mut self) {
        if let Some(p) = rfd::FileDialog::new()
            .add_filter("Immagini disco", &["iso", "img", "bin"])
            .pick_file()
        {
            self.open_path(&p);
        }
    }

    // ---- disegno -----------------------------------------------------------------------

    fn button(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
        ui.add(
            egui::Button::new(RichText::new(text).color(theme::ON_COLOR).strong())
                .fill(color)
                .corner_radius(9),
        )
    }

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("Nuovo  (Ctrl+N)").clicked() {
                    if self.ask_unsaved(Action::NewImage, "Nuova immagine") {
                        self.new_image();
                    }
                    ui.close();
                }
                if ui.button("Apri…  (Ctrl+O)").clicked() {
                    if self.ask_unsaved(Action::OpenImage, "Apri immagine") {
                        self.pick_and_open();
                    }
                    ui.close();
                }
                if ui.button("Salva  (Ctrl+S)").clicked() {
                    self.save();
                    ui.close();
                }
                if ui.button("Salva con nome…").clicked() {
                    self.save_as();
                    ui.close();
                }
                ui.separator();
                if ui.button("Estrai tutto…").clicked() {
                    self.extract_all();
                    ui.close();
                }
                if ui.button("Proprietà…").clicked() {
                    self.dialog = Some(Dialog::Properties);
                    ui.close();
                }
                ui.separator();
                if ui.button("Esci").clicked() {
                    if self.ask_unsaved(Action::Quit, "Esci") {
                        self.quit_ok = true;
                    }
                    ui.close();
                }
            });
            ui.menu_button("Azioni", |ui| {
                if ui.button("Aggiungi file…").clicked() {
                    self.pick_files();
                    ui.close();
                }
                if ui.button("Aggiungi cartella…").clicked() {
                    self.pick_folder(false);
                    ui.close();
                }
                if ui.button("Aggiungi contenuto di una cartella…").clicked() {
                    self.pick_folder(true);
                    ui.close();
                }
                if ui.button("Nuova cartella…").clicked() {
                    self.dialog = Some(Dialog::NewFolder("Nuova cartella".into()));
                    ui.close();
                }
                ui.separator();
                if ui.button("Rinomina…  (F2)").clicked() {
                    self.begin_rename();
                    ui.close();
                }
                if ui.button("Elimina  (Canc)").clicked() {
                    self.ask_delete();
                    ui.close();
                }
                if ui.button("Estrai selezione…").clicked() {
                    self.extract_selection();
                    ui.close();
                }
                ui.separator();
                if ui.button("Seleziona tutto  (Ctrl+A)").clicked() {
                    self.select_all();
                    ui.close();
                }
            });
            ui.menu_button("Avvio", |ui| {
                if ui
                    .button("Imposta il file selezionato come avvio…")
                    .clicked()
                {
                    self.begin_boot();
                    ui.close();
                }
                if ui.button("Rimuovi l'avvio").clicked() {
                    self.image.clear_boot();
                    self.touch();
                    ui.close();
                }
            });
        });
    }

    fn pick_files(&mut self) {
        if let Some(files) = rfd::FileDialog::new()
            .set_title("Aggiungi file")
            .pick_files()
        {
            self.add_paths(&files);
        }
    }

    fn pick_folder(&mut self, contents: bool) {
        if let Some(d) = rfd::FileDialog::new()
            .set_title("Scegli la cartella")
            .pick_folder()
        {
            if contents {
                self.add_folder_contents(&d);
            } else {
                self.add_paths(&[d]);
            }
        }
    }

    fn begin_rename(&mut self) {
        if self.selection.len() == 1 {
            if let Some(n) = self.selection.iter().next().cloned() {
                self.dialog = Some(Dialog::Rename {
                    value: n.clone(),
                    old: n,
                });
            }
        } else {
            self.info("Rinomina", "Seleziona una sola voce.");
        }
    }

    fn ask_delete(&mut self) {
        if self.selection.is_empty() {
            self.info("Elimina", "Seleziona prima qualcosa.");
            return;
        }
        self.dialog = Some(Dialog::Ask {
            title: "Elimina".into(),
            text: format!(
                "Eliminare {} voci dall'immagine? I file originali sul disco non vengono toccati.",
                self.selection.len()
            ),
            action: Action::Delete,
        });
    }

    fn begin_boot(&mut self) {
        let one = (self.selection.len() == 1)
            .then(|| self.selection.iter().next().cloned())
            .flatten();
        match one {
            Some(n) => {
                self.dialog = Some(Dialog::Boot {
                    file: Some(n),
                    uefi: false,
                    sectors: 4,
                })
            }
            None => self.info(
                "Avvio",
                "Seleziona il file da usare come immagine di avvio.",
            ),
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if Self::button(ui, "Nuovo", theme::BTN_BLUE).clicked()
                && self.ask_unsaved(Action::NewImage, "Nuova immagine")
            {
                self.new_image();
            }
            if Self::button(ui, "Apri", theme::BTN_BLUE).clicked()
                && self.ask_unsaved(Action::OpenImage, "Apri immagine")
            {
                self.pick_and_open();
            }
            if Self::button(ui, "Salva", theme::BTN_MINT).clicked() {
                self.save();
            }
            if Self::button(ui, "Salva con nome", theme::BTN_MINT).clicked() {
                self.save_as();
            }
            ui.separator();
            if Self::button(ui, "Aggiungi file", theme::BTN_LILAC).clicked() {
                self.pick_files();
            }
            if Self::button(ui, "Aggiungi cartella", theme::BTN_LILAC).clicked() {
                self.pick_folder(false);
            }
            if Self::button(ui, "Nuova cartella", theme::BTN_LILAC).clicked() {
                self.dialog = Some(Dialog::NewFolder("Nuova cartella".into()));
            }
            ui.separator();
            if Self::button(ui, "Rinomina", theme::BTN_PEACH).clicked() {
                self.begin_rename();
            }
            if Self::button(ui, "Elimina", theme::BTN_PINK).clicked() {
                self.ask_delete();
            }
            ui.separator();
            if Self::button(ui, "Estrai selezione", theme::BTN_YELLOW).clicked() {
                self.extract_selection();
            }
            if Self::button(ui, "Estrai tutto", theme::BTN_YELLOW).clicked() {
                self.extract_all();
            }
            ui.separator();
            if Self::button(ui, "Avvio…", theme::BTN_PEACH).clicked() {
                self.begin_boot();
            }
        });
    }

    fn path_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Etichetta:");
            let r = ui.add(egui::TextEdit::singleline(&mut self.image.label).desired_width(200.0));
            if r.changed() {
                self.image.label = self.image.label.chars().take(32).collect();
                self.dirty = true;
            }
            ui.separator();
            if ui
                .add_enabled(!self.cwd.is_empty(), egui::Button::new("Su"))
                .clicked()
            {
                self.go_up();
            }
            let shown = format!("/{}", join_path(&self.cwd));
            ui.label(RichText::new(shown).strong());
        });
    }

    fn tree_node(&mut self, ui: &mut egui::Ui, path: Vec<String>, goto: &mut Option<Vec<String>>) {
        let (name, subs): (String, Vec<String>) = match self.image.root.find_dir(&path) {
            Some(d) => {
                let mut s: Vec<String> = d.dirs.iter().map(|x| x.name.clone()).collect();
                s.sort_by_key(|x| x.to_lowercase());
                let n = if path.is_empty() {
                    self.image.label.clone()
                } else {
                    d.name.clone()
                };
                (n, s)
            }
            None => return,
        };
        let id = ui.make_persistent_id(("albero", join_path(&path)));
        let selected = path == self.cwd;
        let text = RichText::new(name).color(theme::TEXT);
        let text = if selected { text.strong() } else { text };
        if subs.is_empty() {
            if ui.selectable_label(selected, text).clicked() {
                *goto = Some(path);
            }
        } else {
            egui::collapsing_header::CollapsingState::load_with_default_open(
                ui.ctx(),
                id,
                path.is_empty(),
            )
            .show_header(ui, |ui| {
                if ui.selectable_label(selected, text).clicked() {
                    *goto = Some(path.clone());
                }
            })
            .body(|ui| {
                for s in subs {
                    let mut p = path.clone();
                    p.push(s);
                    self.tree_node(ui, p, goto);
                }
            });
        }
    }

    fn file_list(&mut self, ui: &mut egui::Ui) {
        const ROW_H: f32 = 24.0;
        let rows = self.rows();
        let width = ui.available_width();
        let (c_size, c_type, c_date) = (96.0, 90.0, 140.0);
        let name_w = (width - c_size - c_type - c_date - 24.0).max(120.0);
        // Intestazione cliccabile.
        ui.horizontal(|ui| {
            let mut head = |ui: &mut egui::Ui, text: &str, w: f32, by: Option<SortBy>| {
                let arrow = match by {
                    Some(b) if b == self.sort_by => {
                        if self.ascending {
                            " (A-Z)"
                        } else {
                            " (Z-A)"
                        }
                    }
                    _ => "",
                };
                let r = ui.add_sized(
                    [w, 24.0],
                    egui::Button::new(RichText::new(format!("{text}{arrow}")).strong())
                        .fill(theme::PRIMARY_LIGHT),
                );
                if let (true, Some(b)) = (r.clicked(), by) {
                    if self.sort_by == b {
                        self.ascending = !self.ascending;
                    } else {
                        self.sort_by = b;
                        self.ascending = true;
                    }
                }
            };
            head(ui, "Nome", name_w, Some(SortBy::Name));
            head(ui, "Dimensione", c_size, Some(SortBy::Size));
            head(ui, "Tipo", c_type, None);
            head(ui, "Data (UTC)", c_date, Some(SortBy::Date));
        });
        let mut click: Option<(usize, bool, bool)> = None;
        let mut open: Option<String> = None;
        let height = ui.available_height();
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .max_height(height)
            .show_rows(ui, ROW_H, rows.len(), |ui, range| {
                for i in range {
                    let Some(r) = rows.get(i) else { continue };
                    let (rect, resp) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width().max(width - 16.0), ROW_H),
                        Sense::click(),
                    );
                    let selected = self.selection.contains(&r.name);
                    let bg = if selected {
                        Some(theme::PRIMARY_LIGHT)
                    } else if resp.hovered() {
                        Some(theme::STRIPE)
                    } else if i % 2 == 1 {
                        Some(theme::SURFACE)
                    } else {
                        None
                    };
                    if let Some(bg) = bg {
                        ui.painter().rect_filled(rect, 4.0, bg);
                    }
                    // Icona disegnata: cartella (pesca) o file (azzurro).
                    let ic = egui::Rect::from_min_size(
                        rect.left_center() + egui::vec2(6.0, -7.0),
                        egui::vec2(14.0, 14.0),
                    );
                    let col = if r.is_dir {
                        theme::BTN_PEACH
                    } else {
                        theme::BTN_BLUE
                    };
                    ui.painter().rect_filled(ic, 3.0, col);
                    ui.painter().rect_stroke(
                        ic,
                        3.0,
                        egui::Stroke::new(1.0, theme::PRIMARY),
                        egui::StrokeKind::Inside,
                    );
                    let p = ui.painter().with_clip_rect(rect);
                    let font = egui::FontId::proportional(14.0);
                    let cy = rect.center().y;
                    p.text(
                        egui::pos2(rect.left() + 28.0, cy),
                        egui::Align2::LEFT_CENTER,
                        &r.name,
                        font.clone(),
                        theme::TEXT,
                    );
                    let x1 = rect.left() + name_w + 8.0;
                    p.text(
                        egui::pos2(x1 + c_size, cy),
                        egui::Align2::RIGHT_CENTER,
                        fmt_size(r.size),
                        font.clone(),
                        theme::TEXT,
                    );
                    p.text(
                        egui::pos2(x1 + c_size + 12.0, cy),
                        egui::Align2::LEFT_CENTER,
                        if r.is_dir { "Cartella" } else { "File" },
                        font.clone(),
                        theme::MUTED,
                    );
                    p.text(
                        egui::pos2(x1 + c_size + c_type + 12.0, cy),
                        egui::Align2::LEFT_CENTER,
                        fmt_date(r.mtime),
                        font,
                        theme::MUTED,
                    );
                    if resp.clicked() {
                        let m = ui.input(|i| i.modifiers);
                        click = Some((i, m.command, m.shift));
                    }
                    if resp.double_clicked() && r.is_dir {
                        open = Some(r.name.clone());
                    }
                }
            });
        if let Some((i, c, s)) = click {
            self.click_row(i, c, s);
        }
        if let Some(n) = open {
            self.enter(&n);
        }
    }

    fn bottom_bar(&mut self, ui: &mut egui::Ui) {
        let (mname, cap) = MEDIA.get(self.media).copied().unwrap_or(MEDIA[1]);
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Supporto:");
            egui::ComboBox::from_id_salt("media")
                .selected_text(mname)
                .show_ui(ui, |ui| {
                    for (i, (n, _)) in MEDIA.iter().enumerate() {
                        ui.selectable_value(&mut self.media, i, *n);
                    }
                });
            let frac = (self.size_bytes as f64 / cap as f64).clamp(0.0, 1.0) as f32;
            let over = self.size_bytes > cap;
            let bar = egui::ProgressBar::new(frac)
                .desired_width((ui.available_width() - 330.0).max(120.0))
                .fill(if over {
                    theme::ERR
                } else {
                    theme::PLOT_DENSITY
                })
                .text(format!(
                    "{:.0}%",
                    self.size_bytes as f64 * 100.0 / cap as f64
                ));
            ui.add(bar);
            ui.label(
                RichText::new(format!(
                    "Totale {} su {}",
                    fmt_size(self.size_bytes),
                    fmt_size(cap)
                ))
                .color(if over { theme::ERR } else { theme::TEXT })
                .strong(),
            );
        });
        if let Some(e) = &self.size_error {
            ui.label(RichText::new(e).color(theme::ERR));
        }
        ui.horizontal(|ui| {
            let (f, d) = self.image.root.counts();
            let name = self
                .path
                .as_ref()
                .map_or("senza nome".to_string(), |p| p.display().to_string());
            ui.label(
                RichText::new(format!(
                    "{name}{}   |   {f} file, {d} cartelle   |   {}",
                    if self.dirty { " *" } else { "" },
                    self.status
                ))
                .color(theme::MUTED),
            );
        });
        ui.add_space(2.0);
    }

    fn task_window(&mut self, ctx: &egui::Context) {
        let Some(t) = &self.task else { return };
        let mut stop = false;
        egui::Window::new(&t.title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                let f = (t.done as f64 / t.total.max(1) as f64).clamp(0.0, 1.0) as f32;
                ui.add(
                    egui::ProgressBar::new(f)
                        .desired_width(360.0)
                        .show_percentage(),
                );
                ui.label(format!("{} di {}", fmt_size(t.done), fmt_size(t.total)));
                if Self::button(ui, "Ferma", theme::BTN_PINK).clicked() {
                    stop = true;
                }
            });
        if stop {
            t.cancel.store(true, Ordering::Relaxed);
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }

    fn dialog_ui(&mut self, ctx: &egui::Context) {
        let Some(d) = self.dialog.take() else { return };
        let mut keep: Option<Dialog> = None;
        let mut run: Option<Action> = None;
        let mut do_new: Option<String> = None;
        let mut do_rename: Option<(String, String)> = None;
        let mut do_boot: Option<(String, bool, u16)> = None;
        match d {
            Dialog::Info { title, text } => {
                let mut open = true;
                egui::Window::new(&title)
                    .collapsible(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        ui.set_max_width(480.0);
                        ui.label(&text);
                        if Self::button(ui, "OK", theme::BTN_BLUE).clicked() {
                            open = false;
                        }
                    });
                if open {
                    keep = Some(Dialog::Info { title, text });
                }
            }
            Dialog::Ask {
                title,
                text,
                action,
            } => {
                let mut open = true;
                let mut ok = false;
                egui::Window::new(&title)
                    .collapsible(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        ui.set_max_width(420.0);
                        ui.label(&text);
                        ui.horizontal(|ui| {
                            if Self::button(ui, "Sì", theme::BTN_MINT).clicked() {
                                ok = true;
                            }
                            if Self::button(ui, "No", theme::BTN_PINK).clicked() {
                                open = false;
                            }
                        });
                    });
                if ok {
                    run = Some(action);
                } else if open {
                    keep = Some(Dialog::Ask {
                        title,
                        text,
                        action,
                    });
                }
            }
            Dialog::NewFolder(mut name) => {
                let mut open = true;
                let mut ok = false;
                egui::Window::new("Nuova cartella")
                    .open(&mut open)
                    .collapsible(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        let r = ui.text_edit_singleline(&mut name);
                        r.request_focus();
                        ok = ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if Self::button(ui, "Crea", theme::BTN_MINT).clicked() {
                            ok = true;
                        }
                    });
                if ok {
                    do_new = Some(name);
                } else if open {
                    keep = Some(Dialog::NewFolder(name));
                }
            }
            Dialog::Rename { old, mut value } => {
                let mut open = true;
                let mut ok = false;
                egui::Window::new("Rinomina")
                    .open(&mut open)
                    .collapsible(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        let r = ui.text_edit_singleline(&mut value);
                        r.request_focus();
                        ok = ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if Self::button(ui, "Rinomina", theme::BTN_MINT).clicked() {
                            ok = true;
                        }
                    });
                if ok {
                    do_rename = Some((old, value));
                } else if open {
                    keep = Some(Dialog::Rename { old, value });
                }
            }
            Dialog::Boot {
                file,
                mut uefi,
                mut sectors,
            } => {
                let mut open = true;
                let mut ok = false;
                egui::Window::new("Immagine di avvio").open(&mut open).collapsible(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
                        ui.set_max_width(440.0);
                        ui.label(format!("File: {}", file.clone().unwrap_or_default()));
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut uefi, false, "BIOS (x86)");
                            ui.radio_value(&mut uefi, true, "UEFI");
                        });
                        ui.horizontal(|ui| {
                            ui.label("Settori da 512 byte da caricare:");
                            let mut s = u32::from(sectors);
                            ui.add(egui::DragValue::new(&mut s).range(1..=65535));
                            sectors = u16::try_from(s).unwrap_or(4);
                        });
                        ui.label(RichText::new("Per le ISO avviabili di Linux e Windows di solito 4 (BIOS) o 1 (UEFI). Senza emulazione.").color(theme::MUTED));
                        if Self::button(ui, "Imposta", theme::BTN_MINT).clicked() {
                            ok = true;
                        }
                    });
                match (ok, file.clone()) {
                    (true, Some(f)) => do_boot = Some((f, uefi, sectors)),
                    _ if open => {
                        keep = Some(Dialog::Boot {
                            file,
                            uefi,
                            sectors,
                        })
                    }
                    _ => {}
                }
            }
            Dialog::Properties => {
                let mut open = true;
                egui::Window::new("Proprietà")
                    .open(&mut open)
                    .collapsible(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        ui.set_max_width(520.0);
                        let (f, d) = self.image.root.counts();
                        ui.label(format!("Etichetta: {}", self.image.label));
                        ui.label(format!("File: {f}   Cartelle: {d}"));
                        ui.label(format!("Dati: {}", fmt_size(self.image.root.bytes())));
                        ui.label(format!(
                            "Dimensione dell'immagine: {}",
                            fmt_size(self.size_bytes)
                        ));
                        if self.image.boot.is_empty() {
                            ui.label("Avvio: nessuno");
                        }
                        for b in &self.image.boot {
                            let what = match &b.image {
                                BootImage::InTree(p) => p.clone(),
                                BootImage::Hidden(..) => "(blocco nascosto)".into(),
                            };
                            ui.label(format!(
                                "Avvio {}: {what}, {} settori",
                                if b.platform == 0xEF { "UEFI" } else { "BIOS" },
                                b.load_sectors
                            ));
                        }
                        if !self.notes.is_empty() {
                            ui.separator();
                            ui.label("Avvisi alla lettura:");
                            egui::ScrollArea::vertical()
                                .max_height(140.0)
                                .show(ui, |ui| {
                                    for n in self.notes.iter().take(50) {
                                        ui.label(RichText::new(n).color(theme::MUTED));
                                    }
                                });
                        }
                    });
                if open {
                    keep = Some(Dialog::Properties);
                }
            }
        }
        if let Some(a) = run {
            self.run_action(a);
        }
        if let Some(n) = do_new {
            self.new_folder(&n);
        }
        if let Some((o, n)) = do_rename {
            self.rename(&o, &n);
        }
        if let Some((f, u, s)) = do_boot {
            self.set_boot(&f, u, s);
        }
        // Un nuovo dialogo aperto durante l'azione ha la precedenza.
        if self.dialog.is_none() {
            self.dialog = keep;
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some() || self.task.is_some() {
            return;
        }
        let (cmd, del, f2, back) = ctx.input(|i| {
            (
                i.modifiers.command,
                i.key_pressed(egui::Key::Delete),
                i.key_pressed(egui::Key::F2),
                i.key_pressed(egui::Key::Backspace),
            )
        });
        let key = |k: egui::Key| cmd && ctx.input(|i| i.key_pressed(k));
        if key(egui::Key::S) {
            self.save();
        } else if key(egui::Key::O) {
            if self.ask_unsaved(Action::OpenImage, "Apri immagine") {
                self.pick_and_open();
            }
        } else if key(egui::Key::N) {
            if self.ask_unsaved(Action::NewImage, "Nuova immagine") {
                self.new_image();
            }
        } else if key(egui::Key::A) && !ctx.egui_wants_keyboard_input() {
            self.select_all();
        } else if del && !ctx.egui_wants_keyboard_input() {
            self.ask_delete();
        } else if f2 {
            self.begin_rename();
        } else if back && !ctx.egui_wants_keyboard_input() {
            self.go_up();
        }
    }
}

fn unique(used: &mut BTreeSet<String>, name: String) -> String {
    let mut cand = name.clone();
    let mut n = 1;
    while !used.insert(cand.to_lowercase()) {
        n += 1;
        cand = format!("{name} ({n})");
        if n > 100_000 {
            break;
        }
    }
    cand
}

impl eframe::App for App {
    fn clear_color(&self, _v: &egui::Visuals) -> [f32; 4] {
        theme::BG.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.pump();
        // Chiusura con modifiche non salvate.
        if ctx.input(|i| i.viewport().close_requested()) && !self.quit_ok && self.dirty {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.dialog = Some(Dialog::Ask {
                title: "Esci".into(),
                text: "L'immagine ha modifiche non salvate. Uscire e perderle?".into(),
                action: Action::Quit,
            });
        }
        if self.quit_ok {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        // Trascinamento di file e cartelle dal desktop.
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if !dropped.is_empty() && self.task.is_none() {
            self.add_paths(&dropped);
        }
        self.shortcuts(&ctx);
        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui));
        egui::Panel::top("strumenti").show(ui, |ui| {
            ui.add_space(4.0);
            self.toolbar(ui);
            ui.add_space(2.0);
            self.path_bar(ui);
            ui.add_space(4.0);
        });
        egui::Panel::bottom("capacita").show(ui, |ui| self.bottom_bar(ui));
        egui::Panel::left("albero")
            .default_size(220.0)
            .size_range(120.0..=500.0)
            .show(ui, |ui| {
                let mut goto: Option<Vec<String>> = None;
                egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                    self.tree_node(ui, Vec::new(), &mut goto);
                });
                if let Some(p) = goto {
                    self.go_to(p);
                }
            });
        egui::CentralPanel::default().show(ui, |ui| self.file_list(ui));
        self.task_window(&ctx);
        self.dialog_ui(&ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Content;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("isodesk-app-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn disk_tree(tag: &str) -> PathBuf {
        let d = temp(tag);
        std::fs::create_dir_all(d.join("src/inner")).unwrap();
        std::fs::write(d.join("a.txt"), b"alpha").unwrap();
        std::fs::write(d.join("b.bin"), vec![1u8; 5000]).unwrap();
        std::fs::write(d.join("src/inner/c.txt"), b"ccc").unwrap();
        d
    }

    #[test]
    fn sizes_and_dates_read_well() {
        assert_eq!(fmt_size(0), "0 B");
        assert_eq!(fmt_size(1536), "1,5 KB");
        assert_eq!(fmt_size(5 * 1024 * 1024), "5,0 MB");
        assert!(fmt_size(u64::MAX).contains("TB"));
        assert_eq!(fmt_date(0), "");
        assert_eq!(fmt_date(1_700_000_000), "14/11/2023 22:13");
    }

    #[test]
    fn rows_put_folders_first_and_sort() {
        let mut d = Dir::default();
        for (n, s) in [("b", 5u64), ("A", 50), ("c", 1)] {
            d.put_file(File {
                name: n.into(),
                size: s,
                mtime: s as i64,
                content: Content::Bytes(Arc::new(vec![])),
            })
            .unwrap();
        }
        d.ensure_dir("zeta", 0).unwrap();
        d.ensure_dir("alfa", 0).unwrap();
        let names = |by, asc| {
            rows_of(&d, by, asc)
                .into_iter()
                .map(|r| r.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(SortBy::Name, true), ["alfa", "zeta", "A", "b", "c"]);
        assert_eq!(names(SortBy::Size, true), ["alfa", "zeta", "c", "b", "A"]);
        assert_eq!(names(SortBy::Name, false), ["zeta", "alfa", "c", "b", "A"]);
    }

    #[test]
    fn adding_selecting_renaming_deleting() {
        let src = disk_tree("ops");
        let mut a = App::blank();
        assert!(!a.dirty);
        a.add_paths(&[src.join("a.txt"), src.join("src")]);
        assert!(a.dirty);
        assert_eq!(a.image.root.counts(), (2, 2));
        assert!(a.size_bytes > 0 && a.size_error.is_none());
        let rows = a.rows();
        assert_eq!(rows[0].name, "src");
        a.click_row(0, false, false);
        a.click_row(1, false, true);
        assert_eq!(a.selection.len(), 2); // da «src» ad «a.txt»
        a.select_all();
        assert_eq!(a.selection.len(), 2);
        a.click_row(0, true, false);
        assert_eq!(a.selection.len(), 1);
        a.enter("src");
        assert_eq!(a.cwd, ["src"]);
        a.enter("inner");
        a.go_up();
        a.go_up();
        assert!(a.cwd.is_empty());
        a.click_row(1, false, false);
        a.rename("a.txt", "z.txt");
        assert!(a.image.root.find_file(&["z.txt".into()]).is_some());
        a.rename("z.txt", "src");
        assert!(matches!(a.dialog, Some(Dialog::Info { .. })));
        a.dialog = None;
        a.selection.clear();
        a.selection.insert("src".into());
        a.delete_selected();
        assert_eq!(a.image.root.counts(), (1, 0));
        a.new_folder("Nuova");
        a.new_folder("nuova");
        assert!(matches!(a.dialog, Some(Dialog::Info { .. })));
        let _ = std::fs::remove_dir_all(&src);
    }

    #[test]
    fn save_reopen_and_extract_give_back_the_same_files() {
        let src = disk_tree("save");
        let out = temp("save-out");
        let mut a = App::blank();
        a.image.label = "Prova".into();
        a.add_paths(&[src.join("a.txt"), src.join("b.bin"), src.join("src")]);
        a.set_boot("b.bin", false, 4);
        assert_eq!(a.image.boot.len(), 1);
        let iso = out.join("prova.iso");
        let cancel = AtomicBool::new(false);
        let mut last = (0, 0);
        let parsed = do_save(&a.image, &iso, &cancel, &mut |d, t| last = (d, t)).unwrap();
        assert_eq!(last.0, last.1);
        assert_eq!(std::fs::metadata(&iso).unwrap().len(), a.size_bytes);
        assert!(!out.join("prova.iso.isodesk-tmp").exists());
        assert_eq!(parsed.image.label, "Prova");
        assert_eq!(parsed.image.boot.len(), 1);
        // Si salva anche sopra l'immagine già aperta (i file puntano all'immagine stessa).
        let again = do_save(&parsed.image, &iso, &cancel, &mut |_, _| {}).unwrap();
        assert_eq!(again.image.root.counts(), (3, 2));
        let dest = out.join("estratto");
        let mut done = 0;
        let mut rep = Extracted::default();
        let root = again.image.root.clone();
        for d in &root.dirs {
            extract_dir(
                d,
                &dest.join(&d.name),
                &mut done,
                1,
                &mut |_, _| true,
                &mut rep,
            )
            .unwrap();
        }
        for f in &root.files {
            extract_file(f, &dest.join(&f.name), &mut done, 1, &mut |_, _| true).unwrap();
        }
        assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(std::fs::read(dest.join("b.bin")).unwrap(), vec![1u8; 5000]);
        assert_eq!(std::fs::read(dest.join("src/inner/c.txt")).unwrap(), b"ccc");
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn cancelling_a_save_leaves_no_files_behind() {
        let src = disk_tree("cancel");
        let mut a = App::blank();
        a.add_paths(&[src.join("b.bin")]);
        let iso = src.join("x.iso");
        let cancel = AtomicBool::new(true);
        let r = do_save(&a.image, &iso, &cancel, &mut |_, _| {});
        assert!(matches!(r, Err(Error::Cancelled)));
        assert!(!iso.exists());
        assert!(!src.join("x.iso.isodesk-tmp").exists());
        let _ = std::fs::remove_dir_all(&src);
    }

    #[test]
    fn opening_garbage_shows_a_message_and_keeps_the_image() {
        let d = temp("garbage");
        let f = d.join("x.iso");
        std::fs::write(&f, vec![0u8; 50_000]).unwrap();
        let mut a = App::blank();
        a.new_folder("Resta");
        a.open_path(&f);
        assert!(matches!(a.dialog, Some(Dialog::Info { .. })));
        assert!(a.image.root.find_dir(&["Resta".into()]).is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn capacity_media_are_ordered() {
        assert!(MEDIA.windows(2).all(|w| w[0].1 < w[1].1));
        assert_eq!(crate::iso::SECTOR, 2048);
    }
}
