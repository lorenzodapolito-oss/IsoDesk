#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;

use isodesk::iso::read::{parse, ReadOptions};
use isodesk::model::{Content, File};

fn fixture() -> (PathBuf, Vec<u8>) {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/udf-bridge.iso");
    let b = std::fs::read(&p).unwrap();
    (p, b)
}

fn content_of(f: &File) -> Vec<u8> {
    match &f.content {
        Content::Image { path, offset, len } => {
            let all = std::fs::read(path.as_path()).unwrap();
            all[*offset as usize..(*offset + *len) as usize].to_vec()
        }
        Content::Bytes(b) => b.to_vec(),
        _ => panic!("non atteso"),
    }
}

#[test]
fn a_windows_style_image_shows_the_udf_files_not_just_the_readme() {
    let (p, b) = fixture();
    let mut c = Cursor::new(b);
    let parsed = parse(&mut c, Arc::new(p), ReadOptions::default()).unwrap();
    assert!(parsed.used_udf);
    assert_eq!(parsed.image.label, "WINTEST");
    let r = &parsed.image.root;
    assert_eq!(r.counts(), (5, 2));
    assert_eq!(
        content_of(r.find_file(&["Leggimi.txt".into()]).unwrap()),
        b"ciao udf"
    );
    assert_eq!(r.find_file(&["vuoto.bin".into()]).unwrap().size, 0);
    let f = r
        .find_file(&["Documenti".into(), "日本語.txt".into()])
        .unwrap();
    assert_eq!(content_of(f), b"unicode");
    let f = r
        .find_file(&["Documenti".into(), "Relazione finale.docx".into()])
        .unwrap();
    assert_eq!(content_of(f), vec![7u8; 5000]);
    let f = r
        .find_file(&["sources".into(), "grande.dat".into()])
        .unwrap();
    assert_eq!(f.size, 3 * 2048 + 17);
    assert!(content_of(f).iter().all(|&x| x == 0xAB));
}

#[test]
fn without_udf_only_the_placeholder_is_visible() {
    let (p, b) = fixture();
    let mut c = Cursor::new(b);
    let opts = ReadOptions {
        use_udf: false,
        ..ReadOptions::default()
    };
    let parsed = parse(&mut c, Arc::new(p), opts).unwrap();
    assert!(!parsed.used_udf);
    assert_eq!(parsed.image.root.counts(), (1, 0));
    assert!(parsed
        .image
        .root
        .find_file(&["README.TXT".into()])
        .is_some());
}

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
fn damaged_udf_images_never_panic() {
    let (p, good) = fixture();
    let mut rng = Lcg(7);
    for round in 0..600 {
        let mut b = good.clone();
        for _ in 0..(1 + rng.next() % 10) {
            // Si colpiscono soprattutto i descrittori: ancora a 256, sequenza e cartelle.
            let at = if round % 3 == 0 {
                (rng.next() as usize) % b.len()
            } else {
                (256 * 2048 + (rng.next() as usize) % (40 * 2048)).min(b.len() - 1)
            };
            b[at] = (rng.next() & 0xFF) as u8;
        }
        if round % 11 == 0 {
            let keep = (rng.next() as usize) % b.len();
            b.truncate(keep);
        }
        let mut c = Cursor::new(b);
        let _ = parse(&mut c, Arc::new(p.clone()), ReadOptions::default());
    }
}
