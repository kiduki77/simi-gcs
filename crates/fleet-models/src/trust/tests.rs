use std::path::{Path, PathBuf};

use super::*;

const LOWER: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn colons(hex: &str) -> String {
    hex.as_bytes()
        .chunks(2)
        .map(|pair| std::str::from_utf8(pair).unwrap())
        .collect::<Vec<_>>()
        .join(":")
}

fn parsed(text: &str) -> Option<String> {
    RecordSignerFingerprint::parse(text).map(|fingerprint| fingerprint.as_str().to_owned())
}

#[test]
fn fingerprint_input_parses() {
    let upper = LOWER.to_uppercase();
    let mixed: String = LOWER
        .chars()
        .enumerate()
        .map(|(i, c)| {
            if i % 2 == 0 {
                c.to_ascii_uppercase()
            } else {
                c
            }
        })
        .collect();
    for (spelling, text) in [
        ("64 lowercase hex", LOWER.to_owned()),
        ("64 uppercase hex", upper.clone()),
        ("64 mixed case hex", mixed),
        ("32 lowercase pairs", colons(LOWER)),
        ("32 uppercase pairs", colons(&upper)),
        ("spaces around hex", format!("  {LOWER}  ")),
        (
            "spaces around uppercase pairs",
            format!("   {}  ", colons(&upper)),
        ),
    ] {
        assert_eq!(
            parsed(&text).as_deref(),
            Some(LOWER),
            "{spelling} parses to 64 lowercase hex"
        );
    }

    let sixty_three = &LOWER[..63];
    let sixty_five = format!("{LOWER}0");
    let mut non_hex = LOWER.to_owned();
    non_hex.replace_range(10..11, "g");
    let mut mixed_separators = colons(LOWER);
    mixed_separators.replace_range(2..3, "-");
    let mut half_pairs = colons(&LOWER[..62]);
    half_pairs.push_str(&LOWER[62..]);
    let mut single_digits = colons(LOWER);
    single_digits.replace_range(0..2, "a");
    for (case, text) in [
        ("63 hex", sixty_three.to_owned()),
        ("65 hex", sixty_five),
        ("a non-hex character", non_hex),
        ("0x prefix on 62 hex", format!("0x{}", &LOWER[..62])),
        ("full-width digits", "０".repeat(64)),
        ("colons mixed with a dash", mixed_separators),
        ("31 pairs", colons(&LOWER[..62])),
        ("33 pairs", colons(&format!("{LOWER}ab"))),
        ("a colon list with one joined pair", half_pairs),
        ("a pair of one digit", single_digits),
        ("a trailing colon", format!("{}:", colons(LOWER))),
        ("a leading colon", format!(":{}", colons(LOWER))),
        ("a doubled colon", colons(LOWER).replacen(':', "::", 1)),
        (
            "spaces inside the hex",
            format!("{} {}", &LOWER[..32], &LOWER[32..]),
        ),
        (
            "a newline inside the hex",
            format!("{}\n{}", &LOWER[..32], &LOWER[32..]),
        ),
        ("empty", String::new()),
        ("only spaces", "   ".to_owned()),
    ] {
        assert_eq!(parsed(&text), None, "{case} is refused: {text:?}");
    }
}

/// Source files under `dir`, as paths relative to `root` with forward slashes.
fn rust_files(dir: &Path, root: &Path, out: &mut Vec<(String, PathBuf)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, root, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.push((relative, path));
        }
    }
}

/// Lower-cased code with comment lines dropped, string continuations joined and every run of
/// whitespace made one space, so SQL split over lines reads as one statement.
fn flattened(text: &str) -> String {
    let code: String = text
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    let mut joined = String::with_capacity(code.len());
    let mut chars = code.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'\n') {
            while chars.peek().is_some_and(|next| next.is_whitespace()) {
                chars.next();
            }
        } else {
            joined.push(c);
        }
    }
    joined.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `text` holds SQL that inserts into, updates, replaces into or deletes from `table`.
fn writes_table(text: &str, table: &str) -> bool {
    let code = flattened(text);
    code.match_indices(table).any(|(at, _)| {
        let head = code[..at].trim_end();
        let tail: String = head
            .chars()
            .rev()
            .take(32)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        head.ends_with("update")
            || head.ends_with("delete from")
            || head.ends_with("replace into")
            || (head.ends_with(" into") && tail.contains("insert"))
            || tail.contains("update or ")
    })
}

fn is_test_file(relative: &str) -> bool {
    relative.ends_with("/tests.rs") || relative.contains("/tests/")
}

fn belongs_to(relative: &str, module: &str) -> bool {
    relative == format!("src/{module}.rs") || relative.starts_with(&format!("src/{module}/"))
}

#[test]
fn only_trust_and_settings_write_their_tables() {
    for sql in [
        "INSERT INTO model_record_signers (fingerprint) VALUES (?1)",
        "INSERT OR IGNORE INTO model_record_signers (fingerprint) VALUES (?1)",
        "\"INSERT INTO \\\n                 model_record_signers (fingerprint)\"",
        "UPDATE model_settings SET latency_ms = ?1",
        "update\n    model_settings set store_path = ?1",
        "DELETE FROM model_record_signers WHERE fingerprint = ?1",
        "REPLACE INTO model_settings (id) VALUES (1)",
    ] {
        assert!(
            writes_table(sql, "model_record_signers") || writes_table(sql, "model_settings"),
            "the scan sees a write in {sql:?}"
        );
    }
    for sql in [
        "SELECT name FROM model_record_signers WHERE fingerprint = ?1",
        "SELECT latency_ms FROM model_settings WHERE id = 1",
        "// UPDATE model_settings SET latency_ms = 1",
        "INSERT INTO model_evidence (model_sha256) VALUES (?1)",
    ] {
        assert!(
            !writes_table(sql, "model_record_signers") && !writes_table(sql, "model_settings"),
            "the scan ignores {sql:?}"
        );
    }

    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let root = src.parent().unwrap();
    let mut files = Vec::new();
    rust_files(&src, root, &mut files);
    assert!(
        files.iter().any(|(relative, _)| relative == "src/lib.rs"),
        "the scan reaches the crate's sources"
    );

    let mut elsewhere = Vec::new();
    let mut trust_writes = false;
    let mut settings_writes = false;
    for (relative, path) in files.iter().filter(|(relative, _)| !is_test_file(relative)) {
        let text = std::fs::read_to_string(path).unwrap();
        for table in ["model_record_signers", "model_settings"] {
            if !writes_table(&text, table) {
                continue;
            }
            match (
                table,
                belongs_to(relative, "trust"),
                belongs_to(relative, "settings"),
            ) {
                ("model_record_signers", true, _) => trust_writes = true,
                ("model_settings", _, true) => settings_writes = true,
                _ => elsewhere.push(format!("{relative} writes {table}")),
            }
        }
    }
    assert!(
        elsewhere.is_empty(),
        "only trust.rs writes model_record_signers and only settings.rs writes model_settings:\n{}",
        elsewhere.join("\n")
    );
    assert!(
        trust_writes,
        "trust.rs holds the SQL that adds and removes record signers"
    );
    assert!(
        settings_writes,
        "settings.rs holds the SQL that writes model_settings"
    );
}
