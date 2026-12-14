//! The diagnostic catalogue is the single source of truth for codes:
//! constants and the explanation table live in `src/diag.rs`, and
//! emission sites reference the constants. This scan test keeps it
//! that way — a reintroduced string-literal code anywhere under
//! `src/` (outside the catalogue definition itself) fails here.

use std::collections::BTreeSet;
use std::path::PathBuf;

fn code_literals(text: &str) -> BTreeSet<String> {
    let bytes = text.as_bytes();
    let mut found = BTreeSet::new();
    let mut i = 0;
    while i + 6 < bytes.len() {
        if bytes[i] == b'"'
            && (bytes[i + 1] == b'E' || bytes[i + 1] == b'W')
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3].is_ascii_digit()
            && bytes[i + 4].is_ascii_digit()
            && bytes[i + 5].is_ascii_digit()
            && bytes[i + 6] == b'"'
        {
            found.insert(text[i + 1..i + 6].to_string());
            i += 7;
        } else {
            i += 1;
        }
    }
    found
}

fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn catalogue_is_the_only_home_for_code_literals() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let catalogue: BTreeSet<&str> = magilingua::diag::ALL_CODES.iter().copied().collect();

    let diag_text = std::fs::read_to_string(root.join("diag.rs")).unwrap();
    assert_eq!(
        code_literals(&diag_text),
        catalogue.iter().map(|c| c.to_string()).collect(),
        "diag.rs code literals must be exactly ALL_CODES (the constants)"
    );

    let mut files = Vec::new();
    collect_rs_files(&root, &mut files);
    let mut emission_text = String::new();
    for path in &files {
        if path.file_name().is_some_and(|n| n == "diag.rs") {
            continue;
        }
        let text = std::fs::read_to_string(path).unwrap();
        let literals = code_literals(&text);
        assert!(
            literals.is_empty(),
            "{} reintroduces string-literal codes {:?}; reference the diag constants instead",
            path.display(),
            literals
        );
        emission_text.push_str(&text);
    }

    // The other drift direction: a catalogue entry nothing emits is
    // dead weight that will rot. Every code must be referenced by at
    // least one non-catalogue source file. (Dynamically assembled
    // codes like format!("E{}", 606) evade any source scan; that is
    // inherent and accepted — conventions plus review cover it.)
    for code in &catalogue {
        assert!(
            emission_text.contains(code),
            "{code} is in the catalogue but never emitted outside diag.rs"
        );
    }
}
