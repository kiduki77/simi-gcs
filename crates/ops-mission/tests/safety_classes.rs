//! G4-22 revisions 6 and 7: every parameter name of every supported release is classified (Q29
//! to Q31), and every name fixture records where it came from (Q34).
//!
//! These tests read the fixtures only: no vehicle, no code table. The rules are the non-exempt
//! rows of `safety_table.tsv` (written or premise) and every row of `param_classes.tsv` (exempt
//! or out of scope, each with a reason). Every name of `<release>-params.txt` must match exactly
//! one rule.

use std::collections::{BTreeMap, BTreeSet};

const RELEASES: [&str; 4] = ["copter-4.5", "copter-4.6", "copter-4.7", "px4-1.18"];
const TABLE: &str = "safety_table.tsv";
const CLASSES: &str = "param_classes.tsv";
const TOOL: &str = "crates/ops-mission/tools/param_names.py";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Written,
    Premise,
    Exempt,
    OutOfScope,
}

/// Names and prefixes with their `{a..b}` or `{A..G}` range spelled out.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pattern {
    Exact(Vec<String>),
    Prefix(Vec<String>),
}

#[derive(Debug, Clone)]
struct Rule {
    file: &'static str,
    line: usize,
    releases: Vec<String>,
    pattern: Pattern,
    class: Class,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Failure {
    Unclassified {
        release: String,
        name: String,
    },
    Overlap {
        release: String,
        name: String,
        rules: Vec<(&'static str, usize)>,
    },
    AbsentName {
        release: String,
        rule: (&'static str, usize),
        name: String,
    },
    DeadPrefix {
        release: String,
        rule: (&'static str, usize),
        prefix: String,
    },
    ExemptNotCovered {
        release: String,
        table_line: usize,
        name: String,
    },
    BadRow {
        line: usize,
        why: String,
    },
}

fn fixture(file: &str) -> String {
    let path = format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

fn tool() -> String {
    let path = format!("{}/../../{TOOL}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

/// Lines without a trailing `\r` (a Windows checkout with autocrlf, review 7 D8).
fn lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.lines()
        .map(|line| line.trim_end_matches('\r'))
        .enumerate()
        .map(|(n, line)| (n + 1, line))
}

/// The data rows: neither blank nor `#` comments.
fn rows(text: &str) -> impl Iterator<Item = (usize, Vec<&str>)> {
    lines(text)
        .filter(|(_, line)| !line.trim().is_empty() && !line.starts_with('#'))
        .map(|(n, line)| (n, line.split('\t').collect()))
}

fn names_of(text: &str) -> BTreeSet<String> {
    lines(text)
        .map(|(_, line)| line.trim())
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

fn release_names() -> BTreeMap<String, BTreeSet<String>> {
    RELEASES
        .iter()
        .map(|release| {
            (
                (*release).to_owned(),
                names_of(&fixture(&format!("{release}-params.txt"))),
            )
        })
        .collect()
}

/// `RC{1..16}_MIN` as `RC1_MIN` to `RC16_MIN`, `BATT{A..G}_` as `BATTA_` to `BATTG_`.
fn spell_out(pattern: &str) -> Vec<String> {
    let (Some(open), Some(close)) = (pattern.find('{'), pattern.find('}')) else {
        return vec![pattern.to_owned()];
    };
    let (low, high) = pattern[open + 1..close]
        .split_once("..")
        .unwrap_or_else(|| panic!("a range in braces: {pattern}"));
    let items: Vec<String> = match (low.parse::<u32>(), high.parse::<u32>()) {
        (Ok(low), Ok(high)) => (low..=high).map(|n| n.to_string()).collect(),
        _ => {
            let (low, high) = (low.chars().next().unwrap(), high.chars().next().unwrap());
            (low..=high).map(String::from).collect()
        }
    };
    items
        .into_iter()
        .map(|item| format!("{}{item}{}", &pattern[..open], &pattern[close + 1..]))
        .collect()
}

fn pattern(text: &str) -> Pattern {
    match text.strip_suffix('*') {
        Some(prefix) => Pattern::Prefix(spell_out(prefix)),
        None => Pattern::Exact(spell_out(text)),
    }
}

fn matches(pattern: &Pattern, name: &str) -> bool {
    match pattern {
        Pattern::Exact(names) => names.iter().any(|exact| exact == name),
        Pattern::Prefix(prefixes) => prefixes.iter().any(|prefix| name.starts_with(prefix)),
    }
}

fn known_releases(cell: &str) -> Result<Vec<String>, String> {
    let releases: Vec<String> = cell.split(',').map(str::to_owned).collect();
    match releases
        .iter()
        .find(|release| !RELEASES.contains(&release.as_str()))
    {
        Some(unknown) => Err(format!("release {unknown:?}")),
        None => Ok(releases),
    }
}

/// table: safety_table.tsv, classes: param_classes.tsv, names: each release's fixture names.
fn classify(
    table: &str,
    classes: &str,
    names: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<Failure> {
    let mut failures = Vec::new();
    let mut rules = Vec::new();
    let mut table_exempt = Vec::new();
    for (line, cells) in rows(table) {
        let bad = |why: String| Failure::BadRow {
            line,
            why: format!("{TABLE}: {why}"),
        };
        if cells.len() != 4 {
            failures.push(bad(format!("{} cells", cells.len())));
            continue;
        }
        let releases = match known_releases(cells[0]) {
            Ok(releases) => releases,
            Err(why) => {
                failures.push(bad(why));
                continue;
            }
        };
        let kind = cells[2].split('/').next().unwrap_or_default();
        let class = match kind {
            "exempt" => {
                table_exempt.push((line, releases, spell_out(cells[1])));
                continue;
            }
            "write" => Class::Written,
            "premise" | "fence_stage" | "rally_stage" => Class::Premise,
            bits if bits.starts_with("bits(0b") => Class::Premise,
            other => {
                failures.push(bad(format!("kind {other:?}")));
                continue;
            }
        };
        rules.push(Rule {
            file: TABLE,
            line,
            releases,
            pattern: pattern(cells[1]),
            class,
        });
    }
    for (line, cells) in rows(classes) {
        let bad = |why: String| Failure::BadRow {
            line,
            why: format!("{CLASSES}: {why}"),
        };
        if cells.len() != 4 {
            failures.push(bad(format!("{} cells", cells.len())));
            continue;
        }
        let releases = match known_releases(cells[0]) {
            Ok(releases) => releases,
            Err(why) => {
                failures.push(bad(why));
                continue;
            }
        };
        let class = match cells[2] {
            "exempt" => Class::Exempt,
            "out_of_scope" => Class::OutOfScope,
            other => {
                failures.push(bad(format!("class {other:?}")));
                continue;
            }
        };
        if cells[3].trim().chars().count() < 10 {
            failures.push(bad(format!("reason {:?} is shorter than 10", cells[3])));
        }
        rules.push(Rule {
            file: CLASSES,
            line,
            releases,
            pattern: pattern(cells[1]),
            class,
        });
    }

    for (release, set) in names {
        let active: Vec<&Rule> = rules
            .iter()
            .filter(|rule| rule.releases.contains(release))
            .collect();
        for rule in &active {
            match &rule.pattern {
                Pattern::Exact(exact) => {
                    for name in exact.iter().filter(|name| !set.contains(*name)) {
                        failures.push(Failure::AbsentName {
                            release: release.clone(),
                            rule: (rule.file, rule.line),
                            name: name.clone(),
                        });
                    }
                }
                Pattern::Prefix(prefixes) => {
                    for prefix in prefixes {
                        if !set.iter().any(|name| name.starts_with(prefix.as_str())) {
                            failures.push(Failure::DeadPrefix {
                                release: release.clone(),
                                rule: (rule.file, rule.line),
                                prefix: prefix.clone(),
                            });
                        }
                    }
                }
            }
        }
        for name in set {
            let hits: Vec<(&'static str, usize)> = active
                .iter()
                .filter(|rule| matches(&rule.pattern, name))
                .map(|rule| (rule.file, rule.line))
                .collect();
            match hits.len() {
                0 => failures.push(Failure::Unclassified {
                    release: release.clone(),
                    name: name.clone(),
                }),
                1 => {}
                _ => failures.push(Failure::Overlap {
                    release: release.clone(),
                    name: name.clone(),
                    rules: hits,
                }),
            }
        }
        for (table_line, releases, exempt) in &table_exempt {
            if !releases.contains(release) {
                continue;
            }
            for name in exempt {
                let covered = active.iter().any(|rule| {
                    rule.file == CLASSES
                        && rule.class == Class::Exempt
                        && matches(&rule.pattern, name)
                });
                if !covered {
                    failures.push(Failure::ExemptNotCovered {
                        release: release.clone(),
                        table_line: *table_line,
                        name: name.clone(),
                    });
                }
            }
        }
    }
    failures
}

fn shown(failures: &[Failure]) -> String {
    let mut text: Vec<String> = failures.iter().take(50).map(|f| format!("{f:?}")).collect();
    if failures.len() > 50 {
        text.push(format!("... {} more", failures.len() - 50));
    }
    text.join("\n")
}

/// Q29, Q30.
#[test]
fn every_parameter_is_classified() {
    let names = release_names();
    for release in RELEASES {
        assert!(
            names[release].len() > 3000,
            "{release}: a complete name set, {} names",
            names[release].len()
        );
    }
    let failures = classify(&fixture(TABLE), &fixture(CLASSES), &names);
    assert!(
        failures.is_empty(),
        "{} classification failures:\n{}",
        failures.len(),
        shown(&failures)
    );
}

fn without_line(text: &str, keep: impl Fn(&str) -> bool) -> String {
    text.lines()
        .filter(|line| keep(line))
        .map(|line| format!("{line}\n"))
        .collect()
}

/// The classes text with the row for `name` rewritten by `change`.
fn with_row(text: &str, name: &str, change: impl Fn(&mut Vec<String>)) -> String {
    let mut found = 0;
    let out = text
        .lines()
        .map(|line| {
            let mut cells: Vec<String> = line.split('\t').map(str::to_owned).collect();
            if cells.len() == 4 && cells[1] == name {
                found += 1;
                change(&mut cells);
            }
            format!("{}\n", cells.join("\t"))
        })
        .collect();
    assert_eq!(found, 1, "one row for {name}");
    out
}

/// Q31: each seeded fault fails with the failure it seeds, and only with that one.
#[test]
fn classification_lever_catches_faults() {
    let table = fixture(TABLE);
    let classes = fixture(CLASSES);
    let names = release_names();
    assert!(
        classify(&table, &classes, &names).is_empty(),
        "the base is clean"
    );
    let unclassified = |release: &str, name: &str| Failure::Unclassified {
        release: release.to_owned(),
        name: name.to_owned(),
    };

    // 1. A premise row dropped: its name is unclassified (V3-B1).
    let got = classify(
        &without_line(&table, |line| !line.contains("\tCBRK_SUPPLY_CHK\t")),
        &classes,
        &names,
    );
    assert_eq!(got, vec![unclassified("px4-1.18", "CBRK_SUPPLY_CHK")]);

    // 2. The 4.7 fence frame row dropped (verification 2 V2-B2).
    let got = classify(
        &without_line(&table, |line| !line.contains("\tFENCE_ALT_MAX_TP\t")),
        &classes,
        &names,
    );
    assert_eq!(got, vec![unclassified("copter-4.7", "FENCE_ALT_MAX_TP")]);

    // 3. The 4.7 radius misspelt on the table side (review 5 R5-B1).
    let misspelt = table.replace("copter-4.7\tWP_RADIUS_M\t", "copter-4.7\tWPNAV_RADIUS_M\t");
    assert_ne!(misspelt, table);
    let got = classify(&misspelt, &classes, &names);
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(
        got.iter().any(|failure| matches!(failure,
            Failure::AbsentName { release, rule: (TABLE, _), name }
                if release == "copter-4.7" && name == "WPNAV_RADIUS_M")),
        "{got:?}"
    );
    assert!(
        got.contains(&unclassified("copter-4.7", "WP_RADIUS_M")),
        "{got:?}"
    );

    // 4. The Advanced Failsafe switch dropped (V3-B3).
    let got = classify(
        &without_line(&table, |line| !line.contains("\tAFS_ENABLE\t")),
        &classes,
        &names,
    );
    assert_eq!(
        got,
        ["copter-4.5", "copter-4.6", "copter-4.7"]
            .map(|release| unclassified(release, "AFS_ENABLE"))
            .to_vec()
    );

    // 5. A careless group that swallows premises: only overlaps.
    let got = classify(
        &table,
        &format!(
            "{classes}copter-4.5,copter-4.6,copter-4.7\tFENCE_*\tout_of_scope\tA careless group that swallows a premise.\n"
        ),
        &names,
    );
    assert!(!got.is_empty());
    assert!(
        got.iter()
            .all(|failure| matches!(failure, Failure::Overlap { .. })),
        "{got:?}"
    );
    assert!(
        got.iter().any(|failure| matches!(failure,
            Failure::Overlap { release, name, rules }
                if release == "copter-4.6" && name == "FENCE_ENABLE" && rules.len() == 2)),
        "{got:?}"
    );

    // 6. A new firmware name outside every rule.
    let mut grown = names.clone();
    grown
        .get_mut("copter-4.7")
        .unwrap()
        .insert("FENCE_NEW_LIMIT".to_owned());
    let got = classify(&table, &classes, &grown);
    assert_eq!(got, vec![unclassified("copter-4.7", "FENCE_NEW_LIMIT")]);

    // 7. A prefix that matches nothing in its release.
    let got = classify(
        &table,
        &format!(
            "{classes}px4-1.18\tNAV_TYPO_*\tout_of_scope\tA prefix that matches nothing in the release.\n"
        ),
        &names,
    );
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        matches!(&got[0], Failure::DeadPrefix { release, rule: (CLASSES, _), prefix }
            if release == "px4-1.18" && prefix == "NAV_TYPO_"),
        "{got:?}"
    );

    // 8. A reason too short (review 7 D6: alone).
    let short = with_row(&classes, "RTL_PLD_MD", |cells| cells[3] = "ok".to_owned());
    let got = classify(&table, &short, &names);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        matches!(&got[0], Failure::BadRow { why, .. } if why.contains("reason")),
        "{got:?}"
    );

    // 9. An exact rule for a name the release does not have (review 7 D6: alone).
    let got = classify(
        &table,
        &format!("{classes}px4-1.18\tGF_PREDICT_TYPO\texempt\tA name the release does not have.\n"),
        &names,
    );
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        matches!(&got[0], Failure::AbsentName { release, rule: (CLASSES, _), name }
            if release == "px4-1.18" && name == "GF_PREDICT_TYPO"),
        "{got:?}"
    );

    // 10. A table exempt row whose classes rule is not exempt (review 7 D6).
    let moved = with_row(&classes, "RTL_PLD_MD", |cells| {
        cells[2] = "out_of_scope".to_owned();
    });
    let got = classify(&table, &moved, &names);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        matches!(&got[0], Failure::ExemptNotCovered { release, name, .. }
            if release == "px4-1.18" && name == "RTL_PLD_MD"),
        "{got:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Q34: where each fixture came from.

/// What is missing or wrong in a fixture's provenance header. Empty when it is complete.
fn provenance(release: &str, text: &str, tool: &str) -> Vec<String> {
    let (firmware, kind, tag_prefix, origin) = match release {
        "copter-4.5" | "copter-4.6" | "copter-4.7" => (
            "ArduCopter",
            "copter",
            format!("Copter-{}.", &release["copter-".len()..]),
            "https://github.com/ArduPilot/ardupilot",
        ),
        "px4-1.18" => (
            "PX4",
            "px4",
            "v1.18.".to_owned(),
            "https://github.com/PX4/PX4-Autopilot",
        ),
        other => return vec![format!("unknown release {other}")],
    };
    let header: Vec<&str> = lines(text)
        .map(|(_, line)| line)
        .take_while(|line| line.starts_with('#'))
        .collect();
    let names: Vec<&str> = lines(text)
        .map(|(_, line)| line)
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .collect();
    let mut wrong = Vec::new();

    let first = header.first().copied().unwrap_or_default();
    let tag = first
        .strip_prefix(&format!("# {firmware} "))
        .and_then(|rest| rest.split_once(" (commit "))
        .and_then(|(tag, rest)| {
            let (sha, rest) = rest.split_once(") ")?;
            let sha_ok = sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit());
            (sha_ok && rest == "parameter names, one per line, sorted.").then_some(tag)
        });
    let Some(tag) = tag else {
        return vec![format!(
            "first line names no {firmware} tag and commit: {first:?}"
        )];
    };
    if !tag.starts_with(&tag_prefix) {
        wrong.push(format!("tag {tag} is not of {release}"));
    }
    let wanted = [
        format!("# Source: git clone --depth 1 --branch {tag} {origin}"),
        format!(
            "# Reproduce: python -X utf8 crates/ops-mission/tools/param_names.py {kind} <checkout> <this file>"
        ),
    ];
    for line in &wanted {
        if !header.contains(&line.as_str()) {
            wrong.push(format!("no line {line:?}"));
        }
    }
    if !header.iter().any(|line| line.starts_with("# Generator: ")) {
        wrong.push("no generator line".to_owned());
    }
    let tools = header
        .iter()
        .find_map(|line| line.strip_prefix("# Tools: Python 3."));
    match tools {
        None => wrong.push("no tool versions line".to_owned()),
        Some(rest) if kind == "px4" && !rest.contains(", PyYAML ") => {
            wrong.push("no PyYAML version".to_owned());
        }
        Some(_) => {}
    }
    let counted = format!("# {} names.", names.len());
    if !header.iter().any(|line| line.starts_with(&counted)) {
        wrong.push(format!("no line starting {counted:?}"));
    }
    if names.windows(2).any(|pair| pair[0] >= pair[1]) {
        wrong.push("names not sorted and unique".to_owned());
    }
    for written in [
        "# Source: git clone --depth 1 --branch ",
        "# Generator: ",
        "# Reproduce: python -X utf8 crates/ops-mission/tools/param_names.py ",
        "# Tools: ",
        " names. Read by every_parameter_is_classified",
    ] {
        if !tool.contains(written) {
            wrong.push(format!("{TOOL} does not write {written:?}"));
        }
    }
    wrong
}

/// Q34.
#[test]
fn fixtures_record_their_provenance() {
    let tool = tool();
    for release in RELEASES {
        let text = fixture(&format!("{release}-params.txt"));
        let wrong = provenance(release, &text, &tool);
        assert!(wrong.is_empty(), "{release}: {wrong:?}");

        // Each kind of header line is needed: drop it, and the check fails.
        let header: Vec<&str> = text
            .lines()
            .take_while(|line| line.starts_with('#'))
            .collect();
        assert!(header.len() >= 6, "{release}: {header:?}");
        let kind = |line: &str| match line.split_once(": ") {
            Some((key, _)) if key.len() < 14 => key.to_owned(),
            _ => line.to_owned(),
        };
        for dropped in header.iter().map(|line| kind(line)) {
            let without = without_line(&text, |line| kind(line) != dropped);
            assert!(
                !provenance(release, &without, &tool).is_empty(),
                "{release}: dropping {dropped:?} goes unnoticed"
            );
        }
        let miscounted = text.replacen(" names. Read by", "0 names. Read by", 1);
        assert!(
            !provenance(release, &miscounted, &tool).is_empty(),
            "{release}"
        );
        let other = if release == "px4-1.18" {
            "copter-4.6"
        } else {
            "px4-1.18"
        };
        assert!(
            !provenance(other, &text, &tool).is_empty(),
            "{release} as {other}"
        );
        assert!(
            !provenance(release, &text, "").is_empty(),
            "{release}: no tool"
        );
    }
}
