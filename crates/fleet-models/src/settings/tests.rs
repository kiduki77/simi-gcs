use super::*;

fn refusal(text: &str) -> Option<&'static str> {
    StorePath::parse(text).err()
}

fn assert_accepted(text: &str) {
    let parsed = StorePath::parse(text).unwrap_or_else(|reason| panic!("{text:?}: {reason}"));
    assert_eq!(parsed.as_path(), Path::new(text), "{text:?}");
}

fn assert_refused(reason: &str, texts: &[&str]) {
    for text in texts {
        assert_eq!(refusal(text), Some(reason), "{text:?}");
    }
}

#[test]
fn store_path_forms_are_an_allowlist() {
    assert_eq!(refusal(""), Some("empty"));

    #[cfg(unix)]
    {
        for text in ["/srv/simi/models", "/mnt/share/simi models", "/data/모델"] {
            assert_accepted(text);
        }
        let at_limit = format!("/{}", "a".repeat(1023));
        assert_eq!(at_limit.chars().count(), 1024);
        assert_accepted(&at_limit);
        assert_eq!(refusal(&format!("{at_limit}b")), Some("too_long"));
        assert_refused(
            "not_absolute",
            &[
                "models",
                "srv/models",
                "C:\\models",
                "\\\\server\\share\\models",
            ],
        );
        assert_refused(
            "dot_segments",
            &[
                "/srv/../models",
                "/srv/./models",
                "/srv/models/..",
                "/srv/models/.",
            ],
        );
        assert_refused(
            "bad_component",
            &["/srv/mo\u{1}dels", "/srv/models\n", "/srv/\u{7f}models"],
        );
    }

    #[cfg(windows)]
    {
        for text in [
            "D:\\models",
            "C:\\Users\\op\\simi models",
            "D:/models/simi",
            "\\\\server\\share\\models",
            "\\\\nas.local\\models$\\simi",
            "C:\\CONFIG\\models",
            "C:\\nul-models",
            "C:\\com10",
            "C:\\models\\console.txt",
            "C:\\데이터\\모델",
        ] {
            assert_accepted(text);
        }
        let at_limit = format!("C:\\{}", "a".repeat(1021));
        assert_eq!(at_limit.chars().count(), 1024);
        assert_accepted(&at_limit);
        assert_eq!(refusal(&format!("{at_limit}b")), Some("too_long"));
        assert_refused(
            "not_absolute",
            &["models", "models\\x", "C:models", "\\models"],
        );
        assert_refused(
            "unsupported_prefix",
            &[
                "\\\\?\\C:\\models",
                "\\\\?\\UNC\\server\\share\\models",
                "\\\\.\\C:\\models",
                "\\\\.\\PhysicalDrive0\\models",
            ],
        );
        assert_refused(
            "dot_segments",
            &[
                "C:\\models\\..\\x",
                "C:\\models\\.\\x",
                "C:/models/../x",
                "C:\\models\\..",
                "\\\\server\\share\\..\\x",
            ],
        );
        assert_refused(
            "bad_component",
            &[
                "C:\\models.",
                "C:\\models.\\x",
                "C:\\models \\x",
                "C:\\models ",
                "C:\\mo:dels",
                "C:\\models\\x:stream",
                "C:\\a<b",
                "C:\\a>b",
                "C:\\a\"b",
                "C:\\a|b",
                "C:\\a?b",
                "C:\\a*b",
                "C:\\mo\u{1}dels",
            ],
        );
        assert_refused(
            "reserved_name",
            &[
                "C:\\CON",
                "C:\\models\\nul.txt",
                "C:\\COM1",
                "C:\\LPT9\\x",
                "C:\\models\\aux",
                "C:\\prn.log",
                "C:\\models\\Com0",
                "C:\\lpt0",
            ],
        );
    }
}

#[test]
fn path_identity_folds_case_on_windows() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = dir.path().join("Store");
    std::fs::create_dir(&store).unwrap();
    let of = |path: PathBuf| PathIdentity::of(&path).unwrap();
    let base = of(store.clone());

    assert_eq!(of(dir.path().join("Store")), base, "the same text");
    assert!(base.is_within(&base), "a folder lies within itself");
    assert!(
        of(store.join("blobs")).is_within(&base),
        "an absent folder inside the store"
    );
    assert!(
        !of(dir.path().join("Store2")).is_within(&base),
        "components, not text, decide nesting"
    );
    assert!(!base.is_within(&of(store.join("blobs"))));

    #[cfg(windows)]
    {
        assert_eq!(of(dir.path().join("STORE")), base, "a case-only difference");
        assert_eq!(of(dir.path().join("store.")), base, "a trailing dot");
        assert_eq!(
            of(dir.path().join("Absent").join("Inner")),
            of(dir.path().join("ABSENT").join("inner")),
            "absent components fold case too"
        );
        assert_eq!(
            of(dir.path().join("Absent.")),
            of(dir.path().join("absent")),
            "an absent component's trailing dot"
        );
        assert!(of(dir.path().join("STORE").join("Blobs")).is_within(&base));
    }
    #[cfg(target_os = "linux")]
    {
        assert_ne!(of(dir.path().join("STORE")), base, "case differs on Linux");
        assert_ne!(of(dir.path().join("Absent")), of(dir.path().join("ABSENT")));
    }
}
