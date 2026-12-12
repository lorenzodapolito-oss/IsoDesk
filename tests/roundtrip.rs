#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::field_reassign_with_default
)]
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;

use isodesk::iso::read::{parse, ReadOptions};
use isodesk::iso::write::{estimate_size, write_image, Options};
use isodesk::model::{BootImage, Content, File, Image};

fn file(name: &str, data: &[u8]) -> File {
    File {
        name: name.into(),
        size: data.len() as u64,
        mtime: 1_700_000_000,
        content: Content::Bytes(Arc::new(data.to_vec())),
    }
}

fn sample() -> Image {
    let mut img = Image::default();
    img.label = "Il mio disco".into();
    img.root
        .put_file(file("Leggimi.txt", b"ciao mondo"))
        .unwrap();
    img.root.put_file(file("vuoto.bin", b"")).unwrap();
    let docs = img.root.ensure_dir("Documenti", 1_600_000_000).unwrap();
    docs.put_file(file("Relazione finale.docx", &vec![7u8; 5000]))
        .unwrap();
    docs.put_file(file("日本語.txt", b"unicode")).unwrap();
    let deep = docs
        .ensure_dir("Archivio", 0)
        .unwrap()
        .ensure_dir("2024", 0)
        .unwrap();
    deep.put_file(file("grande.dat", &vec![0xAB; 3 * 2048 + 17]))
        .unwrap();
    let boot = img.root.ensure_dir("BOOT", 0).unwrap();
    boot.put_file(file("boot.img", &vec![0x90; 2048])).unwrap();
    img
}

fn write(img: &Image, opts: Options) -> Vec<u8> {
    let mut out = Vec::new();
    let n = write_image(img, opts, &mut out, &mut |_, _| true).unwrap();
    assert_eq!(n as usize, out.len());
    out
}

fn read(bytes: Vec<u8>, use_joliet: bool) -> isodesk::iso::read::Parsed {
    // Il contenuto dei file letti rimanda al file: per i test si scrive su disco.
    let path = std::env::temp_dir().join(format!(
        "isodesk-rt-{}-{}-{}.iso",
        std::process::id(),
        bytes.len(),
        use_joliet
    ));
    std::fs::write(&path, &bytes).unwrap();
    let mut c = Cursor::new(bytes);
    parse(
        &mut c,
        Arc::new(path),
        ReadOptions {
            use_joliet,
            ..Default::default()
        },
    )
    .unwrap()
}

fn content_of(f: &File) -> Vec<u8> {
    match &f.content {
        Content::Image { path, offset, len } => {
            let all = std::fs::read(path.as_path()).unwrap();
            all[*offset as usize..(*offset + *len) as usize].to_vec()
        }
        Content::Multi { .. } => panic!("non atteso"),
        Content::Bytes(b) => b.to_vec(),
        Content::Disk(p) => std::fs::read(p.as_path()).unwrap(),
    }
}

#[test]
fn write_then_read_keeps_the_tree_and_the_bytes() {
    let img = sample();
    let bytes = write(&img, Options::default());
    assert_eq!(bytes.len() % 2048, 0);
    assert_eq!(
        bytes.len() as u64,
        estimate_size(&img, Options::default()).unwrap()
    );
    let p = read(bytes, true);
    assert!(p.used_joliet);
    assert!(p.notes.is_empty(), "{:?}", p.notes);
    assert_eq!(p.image.label, "Il mio disco");
    let r = &p.image.root;
    assert_eq!(r.counts(), img.root.counts());
    let f = r.find_file(&["Leggimi.txt".into()]).unwrap();
    assert_eq!(content_of(f), b"ciao mondo");
    assert_eq!(f.mtime, 1_700_000_000);
    let f = r
        .find_file(&["Documenti".into(), "日本語.txt".into()])
        .unwrap();
    assert_eq!(content_of(f), b"unicode");
    let f = r
        .find_file(&[
            "Documenti".into(),
            "Archivio".into(),
            "2024".into(),
            "grande.dat".into(),
        ])
        .unwrap();
    assert_eq!(f.size, 3 * 2048 + 17);
    assert!(content_of(f).iter().all(|&b| b == 0xAB));
    let f = r
        .find_file(&["Documenti".into(), "Relazione finale.docx".into()])
        .unwrap();
    assert_eq!(content_of(f), vec![7u8; 5000]);
    assert_eq!(r.find_file(&["vuoto.bin".into()]).unwrap().size, 0);
    assert_eq!(
        r.find_dir(&["Documenti".into()]).unwrap().mtime,
        1_600_000_000
    );
}

#[test]
fn the_iso9660_tree_alone_is_readable_with_uppercase_names() {
    let img = sample();
    let bytes = write(&img, Options { joliet: false });
    let p = read(bytes, false);
    assert!(!p.used_joliet);
    let r = &p.image.root;
    assert!(r.find_file(&["LEGGIMI.TXT".into()]).is_some());
    assert!(r
        .find_dir(&["DOCUMENTI".into(), "ARCHIVIO".into(), "2024".into()])
        .is_some());
    // Anche leggendo solo l'albero ISO da un'immagine con Joliet.
    let both = read(write(&img, Options::default()), false);
    assert!(both.image.root.find_file(&["LEGGIMI.TXT".into()]).is_some());
}

#[test]
fn boot_entries_roundtrip_and_the_catalog_checksum_is_valid() {
    let mut img = sample();
    img.set_boot_file("BOOT/boot.img", 4).unwrap();
    let bytes = write(&img, Options::default());
    // Boot Record al settore 17, catalogo con checksum a zero.
    let br = &bytes[17 * 2048..18 * 2048];
    assert_eq!(&br[1..6], b"CD001");
    assert_eq!(&br[7..30], b"EL TORITO SPECIFICATION");
    let cat_lba = u32::from_le_bytes([br[71], br[72], br[73], br[74]]) as usize;
    let cat = &bytes[cat_lba * 2048..cat_lba * 2048 + 64];
    assert_eq!(cat[0], 1);
    assert_eq!((cat[30], cat[31]), (0x55, 0xAA));
    let sum: u32 = cat[..32]
        .chunks(2)
        .map(|w| u32::from(u16::from_le_bytes([w[0], w[1]])))
        .sum();
    assert_eq!(sum & 0xFFFF, 0);
    assert_eq!(cat[32], 0x88);
    let rba = u32::from_le_bytes([cat[40], cat[41], cat[42], cat[43]]) as usize;
    assert!(bytes[rba * 2048..rba * 2048 + 2048]
        .iter()
        .all(|&b| b == 0x90));
    let p = read(bytes, true);
    assert_eq!(p.image.boot.len(), 1);
    match &p.image.boot[0].image {
        BootImage::InTree(path) => assert_eq!(path, "BOOT/boot.img"),
        BootImage::Hidden(..) => panic!("atteso un file dell'albero"),
    }
    assert_eq!(p.image.boot[0].load_sectors, 4);
}

#[test]
fn two_boot_entries_use_a_section_header() {
    let mut img = sample();
    img.root
        .put_file(file("efi.img", &vec![1u8; 4096]))
        .unwrap();
    img.set_boot_file("BOOT/boot.img", 4).unwrap();
    img.boot.push(isodesk::model::BootEntry {
        platform: 0xEF,
        media: 0,
        load_sectors: 8,
        image: BootImage::InTree("efi.img".into()),
    });
    let p = read(write(&img, Options::default()), true);
    assert_eq!(p.image.boot.len(), 2);
    assert_eq!(p.image.boot[1].platform, 0xEF);
    assert_eq!(p.image.boot[1].load_sectors, 8);
}

#[test]
fn a_missing_boot_image_is_an_error() {
    let mut img = sample();
    img.boot.push(isodesk::model::BootEntry {
        platform: 0,
        media: 0,
        load_sectors: 4,
        image: BootImage::InTree("non/esiste".into()),
    });
    let mut out = Vec::new();
    assert!(write_image(&img, Options::default(), &mut out, &mut |_, _| true).is_err());
}

#[test]
fn stopping_the_write_returns_cancelled() {
    let img = sample();
    let mut out = Vec::new();
    let r = write_image(&img, Options::default(), &mut out, &mut |_, _| false);
    assert!(matches!(r, Err(isodesk::error::Error::Cancelled)));
}

#[test]
fn a_file_over_4_gib_is_planned_as_several_extents() {
    let mut img = sample();
    let mut big = file("enorme.bin", b"");
    big.size = 5 << 30;
    img.root.put_file(big).unwrap();
    let n = estimate_size(&img, Options::default()).unwrap();
    assert!(n > (5 << 30) && n < (5 << 30) + (4 << 20), "{n}");
    // Oltre il limite di sicurezza si rifiuta.
    let mut huge = file("immenso.bin", b"");
    huge.size = 1 << 44;
    img.root.put_file(huge).unwrap();
    assert!(estimate_size(&img, Options::default()).is_err());
}

#[test]
fn a_changed_source_file_is_reported() {
    let dir = std::env::temp_dir().join(format!("isodesk-chg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("a.txt");
    std::fs::write(&p, b"12345").unwrap();
    let mut img = Image::default();
    img.add_disk_file(&[], &p).unwrap();
    std::fs::write(&p, b"12").unwrap();
    let mut out = Vec::new();
    assert!(write_image(&img, Options::default(), &mut out, &mut |_, _| true).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn many_files_in_one_folder_span_several_sectors() {
    let mut img = Image::default();
    for i in 0..300 {
        img.root
            .put_file(file(
                &format!("file numero {i:04} con nome piuttosto lungo.txt"),
                b"x",
            ))
            .unwrap();
    }
    let p = read(write(&img, Options::default()), true);
    assert_eq!(p.image.root.files.len(), 300);
    assert!(p.notes.is_empty(), "{:?}", p.notes);
    let p = read(write(&img, Options::default()), false);
    assert_eq!(p.image.root.files.len(), 300);
}

/// Un piccolo generatore deterministico: nessuna dipendenza.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

#[test]
fn damaged_images_never_panic() {
    let mut img = sample();
    img.set_boot_file("BOOT/boot.img", 4).unwrap();
    let good = write(&img, Options::default());
    let mut rng = Lcg(42);
    for round in 0..400 {
        let mut b = good.clone();
        let hits = 1 + (rng.next() % 12) as usize;
        for _ in 0..hits {
            // Si colpiscono soprattutto i settori dei descrittori e delle cartelle.
            let span = if round % 2 == 0 { 40 * 2048 } else { b.len() };
            let at = (rng.next() as usize) % span.min(b.len());
            b[at] = (rng.next() & 0xFF) as u8;
        }
        if round % 7 == 0 {
            let keep = (rng.next() as usize) % b.len();
            b.truncate(keep);
        }
        for joliet in [true, false] {
            let mut c = Cursor::new(b.clone());
            let _ = parse(
                &mut c,
                Arc::new(PathBuf::from("x.iso")),
                ReadOptions {
                    use_joliet: joliet,
                    ..Default::default()
                },
            );
        }
    }
}

#[test]
fn a_directory_that_points_to_itself_does_not_loop() {
    let img = sample();
    let mut b = write(&img, Options { joliet: false });
    // Il record «Documenti» della radice punta ora alla radice stessa.
    let root_lba = u32::from_le_bytes([
        b[16 * 2048 + 158],
        b[16 * 2048 + 159],
        b[16 * 2048 + 160],
        b[16 * 2048 + 161],
    ]) as usize;
    let base = root_lba * 2048;
    let mut at = base;
    let mut patched = false;
    while at < base + 2048 {
        let rl = b[at] as usize;
        if rl == 0 {
            break;
        }
        if b[at + 25] & 2 != 0 && b[at + 32] > 1 {
            for i in 0..4 {
                b[at + 2 + i] = b[base + 2 + i];
                b[at + 9 - i] = b[base + 9 - i];
            }
            patched = true;
        }
        at += rl;
    }
    assert!(patched);
    let mut c = Cursor::new(b);
    let p = parse(
        &mut c,
        Arc::new(PathBuf::from("x.iso")),
        ReadOptions {
            use_joliet: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!p.notes.is_empty());
}
