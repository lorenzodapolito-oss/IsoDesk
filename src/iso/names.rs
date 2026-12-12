//! Nomi per l'albero ISO 9660 (maiuscolo, 8.3 allargato) e per Joliet (UCS-2, 64 caratteri).

use std::collections::HashSet;

const PRIMARY_BASE_MAX: usize = 24;
const PRIMARY_DIR_MAX: usize = 31;
const JOLIET_MAX: usize = 64;

fn d_char(c: char) -> char {
    if c.is_ascii_alphanumeric() {
        c.to_ascii_uppercase()
    } else {
        '_'
    }
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    }
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Identificatore ISO di un file: `NOME.EST;1`.
fn primary_file_id(base: &str, ext: &str, tag: Option<usize>) -> String {
    let base = match tag {
        None => clip(base, PRIMARY_BASE_MAX),
        Some(n) => {
            let suffix = format!("~{n}");
            let keep = PRIMARY_BASE_MAX.saturating_sub(suffix.chars().count());
            format!("{}{suffix}", clip(base, keep))
        }
    };
    format!("{base}.{ext};1")
}

fn primary_dir_id(base: &str, tag: Option<usize>) -> String {
    match tag {
        None => clip(base, PRIMARY_DIR_MAX),
        Some(n) => {
            let suffix = format!("~{n}");
            let keep = PRIMARY_DIR_MAX.saturating_sub(suffix.chars().count());
            format!("{}{suffix}", clip(base, keep))
        }
    }
}

/// Identificatori ISO unici per le voci di una cartella: `(nome, è_cartella)`.
pub fn primary_ids(entries: &[(String, bool)]) -> Vec<Vec<u8>> {
    let mut used: HashSet<String> = HashSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for (name, is_dir) in entries {
        let mut tag = None;
        let mut n = 0usize;
        let id = loop {
            let id = if *is_dir {
                let base: String = name.chars().map(d_char).collect();
                let base = if base.is_empty() { "_".into() } else { base };
                primary_dir_id(&base, tag)
            } else {
                let (b, e) = split_ext(name);
                let base: String = b.chars().map(d_char).collect();
                let base = if base.is_empty() { "_".into() } else { base };
                let ext: String = clip(&e.chars().map(d_char).collect::<String>(), 3);
                primary_file_id(&base, &ext, tag)
            };
            if used.insert(id.clone()) || n > 1_000_000 {
                break id;
            }
            n += 1;
            tag = Some(n);
        };
        out.push(id.into_bytes());
    }
    out
}

fn joliet_char(c: char) -> u16 {
    let bad = matches!(c, '*' | '/' | ':' | ';' | '?' | '\\') || c.is_control();
    match u16::try_from(u32::from(c)) {
        Ok(u) if !bad => u,
        _ => u16::from(b'_'),
    }
}

fn joliet_units(name: &str) -> Vec<u16> {
    name.chars().map(joliet_char).collect()
}

fn joliet_shorten(units: &[u16], tag: Option<usize>) -> Vec<u16> {
    let suffix: Vec<u16> = match tag {
        Some(n) => format!("~{n}").encode_utf16().collect(),
        None => Vec::new(),
    };
    if units.len() + suffix.len() <= JOLIET_MAX {
        let mut v = units.to_vec();
        v.extend(suffix);
        return v;
    }
    // Tiene l'estensione (fino a 10 caratteri) e accorcia il resto.
    let dot = units.iter().rposition(|&u| u == u16::from(b'.'));
    let (base, ext) = match dot {
        Some(i) if i > 0 && units.len() - i <= 11 => (&units[..i], &units[i..]),
        _ => (units, &units[units.len()..]),
    };
    let keep = JOLIET_MAX.saturating_sub(ext.len() + suffix.len());
    let mut v: Vec<u16> = base.iter().take(keep).copied().collect();
    v.extend(&suffix);
    v.extend(ext);
    v
}

/// Nomi Joliet (UCS-2 big endian) unici per le voci di una cartella.
pub fn joliet_ids(names: &[String]) -> Vec<Vec<u8>> {
    let mut used: HashSet<Vec<u16>> = HashSet::new();
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let units = joliet_units(name);
        let mut tag = None;
        let mut n = 0usize;
        let id = loop {
            let cand = joliet_shorten(&units, tag);
            let key: Vec<u16> = cand
                .iter()
                .map(|&u| {
                    char::from_u32(u32::from(u)).map_or(u, |c| {
                        c.to_lowercase()
                            .next()
                            .map_or(u, |l| u16::try_from(u32::from(l)).unwrap_or(u))
                    })
                })
                .collect();
            if used.insert(key) || n > 1_000_000 {
                break cand;
            }
            n += 1;
            tag = Some(n);
        };
        out.push(id.iter().flat_map(|u| u.to_be_bytes()).collect());
    }
    out
}

/// Etichetta del volume per il campo ISO (solo A-Z, 0-9, `_`; massimo 32).
pub fn primary_label(label: &str) -> String {
    clip(&label.chars().map(d_char).collect::<String>(), 32)
}

/// Etichetta Joliet (massimo 16 caratteri UCS-2).
pub fn joliet_label(label: &str) -> Vec<u16> {
    joliet_units(label).into_iter().take(16).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(entries: &[(&str, bool)]) -> Vec<String> {
        let v: Vec<(String, bool)> = entries.iter().map(|(n, d)| (n.to_string(), *d)).collect();
        primary_ids(&v)
            .into_iter()
            .map(|b| String::from_utf8(b).unwrap())
            .collect()
    }

    #[test]
    fn primary_names_are_uppercase_and_clean() {
        assert_eq!(
            ids(&[
                ("readme.txt", false),
                ("Relazione finale.docx", false),
                (".bashrc", false),
                ("noext", false),
                ("Foto vacanze", true),
                ("a.b.c", true),
            ]),
            vec![
                "README.TXT;1",
                "RELAZIONE_FINALE.DOC;1",
                "_BASHRC.;1",
                "NOEXT.;1",
                "FOTO_VACANZE",
                "A_B_C"
            ]
        );
    }

    #[test]
    fn colliding_primary_names_get_a_tilde_number() {
        let r = ids(&[
            ("documento.html", false),
            ("documento.htm", false),
            ("DOCUMENTO.HTM", false),
        ]);
        let set: HashSet<_> = r.iter().collect();
        assert_eq!(set.len(), 3);
        assert!(r.iter().all(|s| s.len() <= 31), "{r:?}");
        let long = "x".repeat(60);
        let r = ids(&[(&long, true), (&format!("{long}y"), true)]);
        assert_ne!(r[0], r[1]);
        assert!(r.iter().all(|s| s.len() <= 31));
    }

    #[test]
    fn joliet_keeps_unicode_and_replaces_forbidden_characters() {
        let r = joliet_ids(&[
            "à:b*c.txt".to_string(),
            "日本".to_string(),
            "😀".to_string(),
        ]);
        let text = |b: &Vec<u8>| -> String {
            let u: Vec<u16> = b
                .chunks(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&u)
        };
        assert_eq!(text(&r[0]), "à_b_c.txt");
        assert_eq!(text(&r[1]), "日本");
        assert_eq!(text(&r[2]), "_");
    }

    #[test]
    fn long_joliet_names_keep_the_extension_and_stay_unique() {
        let a = format!("{}.mkv", "a".repeat(100));
        let b = format!("{}.mkv", "a".repeat(101));
        let r = joliet_ids(&[a, b]);
        assert!(r.iter().all(|x| x.len() <= 128));
        assert_ne!(r[0], r[1]);
        let t: Vec<u16> = r[0]
            .chunks(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        assert!(String::from_utf16_lossy(&t).ends_with(".mkv"));
        // Maiuscole e minuscole contano come uguali.
        let r = joliet_ids(&["A".to_string(), "a".to_string()]);
        assert_ne!(r[0], r[1]);
    }

    #[test]
    fn labels_are_limited() {
        assert_eq!(primary_label("Il mio disco!"), "IL_MIO_DISCO_");
        assert_eq!(primary_label(&"a".repeat(50)).len(), 32);
        assert_eq!(joliet_label(&"é".repeat(40)).len(), 16);
    }
}
