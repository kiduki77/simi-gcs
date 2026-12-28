//! Range-and-end item 5: every situation of `parity/error_semantics/table.tsv` is claimed by an
//! error type the shipping binary registers, or disposed by a spec line the checker confirms.
//! Claims come from `simi-gcs error-situations`; the checker's own rules run on small inputs.

#[path = "error_semantics/check.rs"]
mod check;
#[path = "error_semantics/dispositions.rs"]
mod dispositions;

use std::path::Path;
use std::process::{Command, Output, Stdio};

use check::{Disposition, Inputs, Key, Problem, Why, WhyKind, check};

const TABLE: &str = "situation_id\told_code\told_status\tarea\tsource
acc_admin_exists\tadmin_exists\t409\taccounts\tbackend/api/routers/auth.py:30
acc_bad_password\tbad_password\t401\taccounts\tbackend/api/routers/auth.py:52
stu_part_missing\tpart_missing\t404\tdesign\tbackend/services/part_registry.py:10
stu_photo_too_big\tphoto_too_big\t413\tdesign\tbackend/services/part_photos.py:20
pg_unreachable\tpg_unreachable\t503\tplatform\tbackend/services/setup_storage.py:40
pg_schema_old\tschema_old\t409\tplatform\tbackend/services/setup_storage.py:41
rescan_busy\trescan_busy\t409\tdeploy\tbackend/api/routers/models.py:90
";

const ACCOUNTS: &str = "accounts::error::AccountsError";

const CLAIMS: &str = "accounts::error::AccountsError\tacc_admin_exists
accounts::error::AccountsError\tacc_bad_password
";

const INDEX: &str = "# 기능 색인

## 배포 (dep)

| ID | 기능 | 제품 | 사용자 | 구분 | 우선순위 |
| --- | --- | --- | --- | --- | --- |
| DEP-01 | 모델 올리기와 등록 검사 | GCS | 관리자 | 개선 | P0 |
| DEP-02 | 모델 목록과 버전 상세 | GCS | 관리자 | 개선 | P0 |

## 플랫폼 (plt)

| ID | 기능 | 제품 | 사용자 | 구분 | 우선순위 |
| --- | --- | --- | --- | --- | --- |
| PLT-17 | 외부 저장소(PG) 연결·스키마 올리기 | GCS | 관리자 | 폐기 | P2 |
| PLT-18 | 기존 PG 설치본 이관 | 없음 | 관리자 | 폐기 | P2 |

## Studio (stu)

| ID | 기능 | 제품 | 사용자 | 구분 | 우선순위 |
| --- | --- | --- | --- | --- | --- |
| STU-02 | 부품 목록과 상세 | Studio | 엔지니어 | 개선 | P0 |
| STU-06 | 부품 사진 | Studio | 엔지니어 | 유지 | P0 |
";

const DEP_PART: &str = "## 배포 (dep)

### 모델

#### DEP-01 모델 올리기와 등록 검사

- 올린 모델은 등록 때 한 번 검사한다.
    다시 검사는 없다.

### 다른 절

- 절 밖의 줄이다.

#### DEP-010 비슷한 번호

- 번호만 닮은 기능의 줄이다.

#### DEP-02 모델 목록과 버전 상세

- 목록은 이름순이다.
";

const PLT_PART: &str = "## 플랫폼 (plt)

#### PLT-17 외부 저장소(PG) 연결·스키마 올리기

- PG 연결은 없앴다.
";

const PARTS: &[(&str, &str)] = &[("dep.md", DEP_PART), ("plt.md", PLT_PART)];

fn base_dispositions() -> Vec<Disposition> {
    vec![
        Disposition {
            key: Key::File("backend/services/part_registry.py"),
            why: Why::Studio("STU-02"),
        },
        Disposition {
            key: Key::Situation("stu_photo_too_big"),
            why: Why::Studio("STU-06"),
        },
        Disposition {
            key: Key::File("backend/services/setup_storage.py"),
            why: Why::Retired("PLT-17"),
        },
        Disposition {
            key: Key::Situation("rescan_busy"),
            why: Why::RemovedBySpec {
                feature: "DEP-01",
                quote: "다시 검사는 없다.",
            },
        },
    ]
}

fn run(table: &str, index: &str, claims: &str, dispositions: &[Disposition]) -> Vec<Problem> {
    check(&Inputs {
        table,
        spec_index: index,
        spec_parts: PARTS,
        claims,
        dispositions,
    })
}

/// The fixture is clean, so any problem a test sees comes from its own change.
fn assert_base_clean() {
    assert_eq!(run(TABLE, INDEX, CLAIMS, &base_dispositions()), vec![]);
}

fn with(extra: Disposition) -> Vec<Disposition> {
    let mut dispositions = base_dispositions();
    dispositions.push(extra);
    dispositions
}

/// `base_dispositions` with the entry for `key` replaced by `why`.
fn replacing(key: &str, why: Why) -> Vec<Disposition> {
    let mut dispositions = base_dispositions();
    let entry = dispositions
        .iter_mut()
        .find(|d| match d.key {
            Key::File(k) | Key::Situation(k) => k == key,
        })
        .expect("the fixture has the key");
    entry.why = why;
    dispositions
}

fn assert_has(problems: &[Problem], expected: &Problem) {
    assert!(
        problems.contains(expected),
        "expected {expected:?} in {problems:?}"
    );
}

fn assert_bad_input(label: &str, problems: &[Problem]) {
    assert!(
        problems
            .iter()
            .any(|p| matches!(p, Problem::BadInput { .. })),
        "{label}: expected BadInput, got {problems:?}"
    );
}

fn bin() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_simi-gcs"));
    command.stdin(Stdio::null());
    command
}

fn error_situations(cwd: &Path, extra: &[&str]) -> Output {
    bin()
        .arg("error-situations")
        .args(extra)
        .current_dir(cwd)
        .output()
        .unwrap()
}

fn repo() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

#[test]
fn error_semantics_covered() {
    let scratch = tempfile::tempdir().unwrap();
    let output = error_situations(scratch.path(), &[]);
    assert!(
        output.status.success(),
        "simi-gcs error-situations failed: {output:?}"
    );
    let claims = String::from_utf8(output.stdout).unwrap();

    let read = |path: &Path| std::fs::read_to_string(path).unwrap();
    let table = read(&repo().join("parity/error_semantics/table.tsv"));
    let index = read(&repo().join("docs/spec/index.md"));
    let mut parts = Vec::new();
    for entry in std::fs::read_dir(repo().join("docs/spec/parts")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "md") {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            parts.push((name, read(&path)));
        }
    }
    let parts: Vec<(&str, &str)> = parts
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    assert!(!parts.is_empty(), "docs/spec/parts has part files");

    let problems = check(&Inputs {
        table: &table,
        spec_index: &index,
        spec_parts: &parts,
        claims: &claims,
        dispositions: dispositions::DISPOSITIONS,
    });
    assert!(
        problems.is_empty(),
        "{} problems, first ones: {:#?}",
        problems.len(),
        &problems[..problems.len().min(40)]
    );
}

#[test]
fn checker_reports_uncovered_row() {
    assert_base_clean();
    let claims = format!("{ACCOUNTS}\tacc_admin_exists\n");
    assert_eq!(
        run(TABLE, INDEX, &claims, &base_dispositions()),
        vec![Problem::Uncovered {
            situation_id: "acc_bad_password".into(),
            area: "accounts".into(),
            source: "backend/api/routers/auth.py:52".into(),
        }]
    );
}

#[test]
fn checker_rejects_claim_not_in_table() {
    assert_base_clean();
    let claims = format!("{CLAIMS}{ACCOUNTS}\tacc_admin_exist\n");
    assert_eq!(
        run(TABLE, INDEX, &claims, &base_dispositions()),
        vec![Problem::UnknownClaim {
            type_name: ACCOUNTS.into(),
            situation_id: "acc_admin_exist".into(),
        }]
    );
}

#[test]
fn checker_duplicate_claims() {
    assert_base_clean();
    let shared =
        format!("{CLAIMS}simi_gcs::assembly::platform::restore::RestoreError\tacc_admin_exists\n");
    assert_eq!(
        run(TABLE, INDEX, &shared, &base_dispositions()),
        vec![],
        "two types answering one row both claim it"
    );

    let twice = format!("{CLAIMS}{ACCOUNTS}\tacc_bad_password\n");
    assert_eq!(
        run(TABLE, INDEX, &twice, &base_dispositions()),
        vec![Problem::DuplicateClaim {
            type_name: ACCOUNTS.into(),
            situation_id: "acc_bad_password".into(),
        }]
    );
}

#[test]
fn checker_rejects_claimed_and_disposed_row() {
    assert_base_clean();
    let by_id = with(Disposition {
        key: Key::Situation("acc_admin_exists"),
        why: Why::Studio("STU-02"),
    });
    assert_eq!(
        run(TABLE, INDEX, CLAIMS, &by_id),
        vec![Problem::ClaimedAndDisposed {
            situation_id: "acc_admin_exists".into(),
        }]
    );

    let claims = format!("{CLAIMS}simi_gcs::assembly::platform::Storage\tpg_schema_old\n");
    assert_eq!(
        run(TABLE, INDEX, &claims, &base_dispositions()),
        vec![Problem::ClaimedAndDisposed {
            situation_id: "pg_schema_old".into(),
        }],
        "a File key disposes every row of that file"
    );
}

#[test]
fn checker_rejects_studio_citing_gcs_feature() {
    assert_base_clean();
    let gcs = replacing("stu_photo_too_big", Why::Studio("DEP-02"));
    assert_has(
        &run(TABLE, INDEX, CLAIMS, &gcs),
        &Problem::WrongFeatureKind {
            feature: "DEP-02".into(),
            why: WhyKind::Studio,
        },
    );

    let nobody = replacing("stu_photo_too_big", Why::Studio("PLT-18"));
    assert_has(
        &run(TABLE, INDEX, CLAIMS, &nobody),
        &Problem::WrongFeatureKind {
            feature: "PLT-18".into(),
            why: WhyKind::Studio,
        },
    );
}

#[test]
fn checker_rejects_wrong_retirement_kind() {
    assert_base_clean();
    let kept = replacing("backend/services/setup_storage.py", Why::Retired("DEP-02"));
    assert_has(
        &run(TABLE, INDEX, CLAIMS, &kept),
        &Problem::WrongFeatureKind {
            feature: "DEP-02".into(),
            why: WhyKind::Retired,
        },
    );

    let retired = replacing(
        "rescan_busy",
        Why::RemovedBySpec {
            feature: "PLT-17",
            quote: "PG 연결은 없앴다.",
        },
    );
    assert_has(
        &run(TABLE, INDEX, CLAIMS, &retired),
        &Problem::WrongFeatureKind {
            feature: "PLT-17".into(),
            why: WhyKind::RemovedBySpec,
        },
    );

    let studio = replacing(
        "rescan_busy",
        Why::RemovedBySpec {
            feature: "STU-02",
            quote: "다시 검사는 없다.",
        },
    );
    assert_has(
        &run(TABLE, INDEX, CLAIMS, &studio),
        &Problem::WrongFeatureKind {
            feature: "STU-02".into(),
            why: WhyKind::RemovedBySpec,
        },
    );
}

#[test]
fn checker_rejects_unknown_feature() {
    assert_base_clean();
    let cases = [
        ("stu_photo_too_big", Why::Studio("STU-99"), "STU-99"),
        (
            "backend/services/setup_storage.py",
            Why::Retired("PLT-99"),
            "PLT-99",
        ),
        (
            "rescan_busy",
            Why::RemovedBySpec {
                feature: "DEP-99",
                quote: "다시 검사는 없다.",
            },
            "DEP-99",
        ),
        (
            "rescan_busy",
            Why::RemovedBySpec {
                feature: "DEP-010",
                quote: "번호만 닮은 기능의 줄이다.",
            },
            "DEP-010",
        ),
    ];
    for (key, why, feature) in cases {
        assert_has(
            &run(TABLE, INDEX, CLAIMS, &replacing(key, why)),
            &Problem::UnknownFeature {
                feature: feature.into(),
            },
        );
    }
}

#[test]
fn checker_rejects_quote_outside_feature_section() {
    assert_base_clean();
    let removed = |quote: &'static str| {
        replacing(
            "rescan_busy",
            Why::RemovedBySpec {
                feature: "DEP-01",
                quote,
            },
        )
    };

    for quote in ["  다시 검사는 없다.  ", "다시 검사는", "등록 때 한 번"] {
        assert_eq!(
            run(TABLE, INDEX, CLAIMS, &removed(quote)),
            vec![],
            "{quote:?} is a trimmed substring of one line of the DEP-01 section"
        );
    }

    let outside = [
        "목록은 이름순이다.",
        "절 밖의 줄이다.",
        "번호만 닮은 기능의 줄이다.",
        "검사한다. 다시 검사는 없다.",
        "PG 연결은 없앴다.",
        "등록 검사를 다시 한다.",
    ];
    for quote in outside {
        assert_has(
            &run(TABLE, INDEX, CLAIMS, &removed(quote)),
            &Problem::QuoteNotFound {
                feature: "DEP-01".into(),
                quote: quote.into(),
            },
        );
    }
}

#[test]
fn checker_rejects_stale_or_double_disposition() {
    assert_base_clean();
    let stale_id = with(Disposition {
        key: Key::Situation("no_such_row"),
        why: Why::Studio("STU-02"),
    });
    assert_eq!(
        run(TABLE, INDEX, CLAIMS, &stale_id),
        vec![Problem::StaleDisposition {
            key: "no_such_row".into(),
        }]
    );

    let stale_file = with(Disposition {
        key: Key::File("backend/services/gone.py"),
        why: Why::Studio("STU-02"),
    });
    assert_eq!(
        run(TABLE, INDEX, CLAIMS, &stale_file),
        vec![Problem::StaleDisposition {
            key: "backend/services/gone.py".into(),
        }]
    );

    let mut prefix = base_dispositions();
    prefix[2].key = Key::File("backend/services/setup_storage");
    let problems = run(TABLE, INDEX, CLAIMS, &prefix);
    assert_has(
        &problems,
        &Problem::StaleDisposition {
            key: "backend/services/setup_storage".into(),
        },
    );
    assert_has(
        &problems,
        &Problem::Uncovered {
            situation_id: "pg_unreachable".into(),
            area: "platform".into(),
            source: "backend/services/setup_storage.py:40".into(),
        },
    );

    let twice = with(Disposition {
        key: Key::File("backend/services/part_photos.py"),
        why: Why::Studio("STU-06"),
    });
    assert_eq!(
        run(TABLE, INDEX, CLAIMS, &twice),
        vec![Problem::DisposedTwice {
            situation_id: "stu_photo_too_big".into(),
        }]
    );
}

#[test]
fn checker_rejects_malformed_inputs() {
    assert_base_clean();
    let header = TABLE.lines().next().unwrap();
    let base = base_dispositions();

    assert_bad_input("empty table", &run("", INDEX, "", &[]));
    assert_bad_input("header only", &run(&format!("{header}\n"), INDEX, "", &[]));

    let short_row = format!("{TABLE}acc_short\tshort\t400\taccounts\n");
    assert_bad_input("four columns", &run(&short_row, INDEX, CLAIMS, &base));
    let long_row = format!("{TABLE}acc_long\tlong\t400\taccounts\tauth.py:1\textra\n");
    assert_bad_input("six columns", &run(&long_row, INDEX, CLAIMS, &base));
    let duplicate = format!("{TABLE}acc_admin_exists\tother\t400\taccounts\tauth.py:9\n");
    assert_bad_input("duplicate id", &run(&duplicate, INDEX, CLAIMS, &base));

    for (column, renamed) in [
        ("| ID |", "| 번호 |"),
        ("| 제품 |", "| 대상 |"),
        ("| 구분 |", "| 종류 |"),
    ] {
        let index = INDEX.replace(column, renamed);
        assert_bad_input(column, &run(TABLE, &index, CLAIMS, &base));
    }

    let no_tab = format!("{CLAIMS}{ACCOUNTS} acc_admin_exists\n");
    assert_bad_input("claim without a tab", &run(TABLE, INDEX, &no_tab, &base));
    let two_tabs = format!("{CLAIMS}{ACCOUNTS}\tacc_admin_exists\textra\n");
    assert_bad_input("claim with two tabs", &run(TABLE, INDEX, &two_tabs, &base));

    for quote in ["", "   "] {
        let empty = replacing(
            "rescan_busy",
            Why::RemovedBySpec {
                feature: "DEP-01",
                quote,
            },
        );
        assert_bad_input("empty quote", &run(TABLE, INDEX, CLAIMS, &empty));
    }
}

#[test]
fn error_situations_cli_lists_registered_types() {
    let scratch = tempfile::tempdir().unwrap();
    let output = error_situations(scratch.path(), &[]);
    assert!(output.status.success(), "exit 0: {output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(!lines.is_empty(), "the binary registers claims");

    let mut sorted = lines.clone();
    sorted.sort_unstable();
    assert_eq!(lines, sorted, "lines are sorted");

    let mut types = Vec::new();
    for line in &lines {
        let fields: Vec<&str> = line.split('\t').collect();
        assert!(
            fields.len() == 2 && fields.iter().all(|f| !f.is_empty() && f.trim() == *f),
            "`<type>\\t<situation_id>`: {line:?}"
        );
        types.push(fields[0]);
    }
    assert!(
        types.iter().any(|t| t.ends_with("::HttpError")),
        "simi-http's own type is registered"
    );
    assert!(
        types.iter().any(|t| t.starts_with("simi_gcs::assembly::")),
        "an assembly type is registered"
    );
}

#[test]
fn error_situations_cli_needs_no_root_and_rejects_extra_args() {
    let cwd = tempfile::tempdir().unwrap();
    let output = error_situations(cwd.path(), &[]);
    assert!(output.status.success(), "exit 0: {output:?}");
    let left: Vec<_> = std::fs::read_dir(cwd.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(
        left.is_empty(),
        "no store, lock or log in the cwd: {left:?}"
    );

    let output = error_situations(cwd.path(), &["extra"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("usage: simi-gcs"), "{stderr}");
    assert!(
        stderr.contains("simi-gcs error-situations"),
        "USAGE names the command: {stderr}"
    );
    assert!(output.stdout.is_empty(), "no claims printed on misuse");
}
