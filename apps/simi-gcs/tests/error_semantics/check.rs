//! The coverage checker over the raw table, spec and claim text.

use std::collections::{BTreeMap, HashMap, HashSet};

pub struct Inputs<'a> {
    pub table: &'a str,
    pub spec_index: &'a str,
    /// `(file name, text)` of each `docs/spec/parts` file.
    pub spec_parts: &'a [(&'a str, &'a str)],
    /// `simi-gcs error-situations` stdout.
    pub claims: &'a str,
    pub dispositions: &'a [Disposition],
}

#[derive(Debug, PartialEq)]
pub enum Problem {
    Uncovered {
        situation_id: String,
        area: String,
        source: String,
    },
    UnknownClaim {
        type_name: String,
        situation_id: String,
    },
    DuplicateClaim {
        type_name: String,
        situation_id: String,
    },
    ClaimedAndDisposed {
        situation_id: String,
    },
    WrongFeatureKind {
        feature: String,
        why: WhyKind,
    },
    UnknownFeature {
        feature: String,
    },
    QuoteNotFound {
        feature: String,
        quote: String,
    },
    StaleDisposition {
        key: String,
    },
    DisposedTwice {
        situation_id: String,
    },
    BadInput {
        what: String,
    },
}

#[derive(Debug, PartialEq)]
pub enum WhyKind {
    Studio,
    Retired,
    RemovedBySpec,
}

pub struct Disposition {
    pub key: Key,
    pub why: Why,
}

pub enum Key {
    /// `source` before `:line`, covering every row of that old file.
    File(&'static str),
    Situation(&'static str),
}

pub enum Why {
    Studio(&'static str),
    Retired(&'static str),
    RemovedBySpec {
        feature: &'static str,
        quote: &'static str,
    },
}

const TABLE_HEADER: &str = "situation_id\told_code\told_status\tarea\tsource";
const RETIRED: &str = "폐기";
const STUDIO: &str = "Studio";

struct Row<'a> {
    id: &'a str,
    area: &'a str,
    source: &'a str,
}

impl Row<'_> {
    fn file(&self) -> &str {
        self.source
            .rsplit_once(':')
            .map_or(self.source, |(file, _)| file)
    }
}

/// `제품` and `구분` of one `docs/spec/index.md` row.
struct Feature<'a> {
    product: &'a str,
    kind: &'a str,
}

pub fn check(inputs: &Inputs) -> Vec<Problem> {
    let mut problems = Vec::new();
    let rows = parse_table(inputs.table, &mut problems);
    let features = parse_index(inputs.spec_index, &mut problems);
    let claimed = parse_claims(inputs.claims, &rows, &mut problems);

    let mut disposed: HashMap<&str, usize> = HashMap::new();
    for disposition in inputs.dispositions {
        check_why(
            &disposition.why,
            &features,
            inputs.spec_parts,
            &mut problems,
        );
        let (key, matched): (&str, Vec<&Row>) = match disposition.key {
            Key::Situation(id) => (id, rows.iter().filter(|row| row.id == id).collect()),
            Key::File(file) => (file, rows.iter().filter(|row| row.file() == file).collect()),
        };
        if matched.is_empty() {
            problems.push(Problem::StaleDisposition { key: key.into() });
        }
        for row in matched {
            *disposed.entry(row.id).or_default() += 1;
        }
    }

    for row in &rows {
        let times_disposed = disposed.get(row.id).copied().unwrap_or(0);
        let is_claimed = claimed.contains(row.id);
        if times_disposed > 1 {
            problems.push(Problem::DisposedTwice {
                situation_id: row.id.into(),
            });
        }
        if is_claimed && times_disposed > 0 {
            problems.push(Problem::ClaimedAndDisposed {
                situation_id: row.id.into(),
            });
        }
        if !is_claimed && times_disposed == 0 {
            problems.push(Problem::Uncovered {
                situation_id: row.id.into(),
                area: row.area.into(),
                source: row.source.into(),
            });
        }
    }
    problems
}

fn bad(problems: &mut Vec<Problem>, what: String) {
    problems.push(Problem::BadInput { what });
}

fn parse_table<'a>(table: &'a str, problems: &mut Vec<Problem>) -> Vec<Row<'a>> {
    let mut lines = table.lines();
    if lines.next() != Some(TABLE_HEADER) {
        bad(
            problems,
            format!("table.tsv header is not `{TABLE_HEADER}`"),
        );
    }
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    for line in lines {
        let columns: Vec<&str> = line.split('\t').collect();
        let [id, _, _, area, source] = columns[..] else {
            bad(problems, format!("table row without 5 columns: {line:?}"));
            continue;
        };
        if !seen.insert(id) {
            bad(problems, format!("table id {id} appears twice"));
        }
        rows.push(Row { id, area, source });
    }
    if rows.is_empty() {
        bad(problems, "table.tsv has no rows".into());
    }
    rows
}

fn cells(line: &str) -> Vec<&str> {
    let inner = line.trim().trim_start_matches('|').trim_end_matches('|');
    inner.split('|').map(str::trim).collect()
}

fn is_separator(line: &str) -> bool {
    let line = line.trim();
    line.starts_with('|')
        && cells(line)
            .iter()
            .all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':'))
}

/// Every feature row of the index, by `ID`. Each table's columns are found by header name.
fn parse_index<'a>(index: &'a str, problems: &mut Vec<Problem>) -> HashMap<&'a str, Feature<'a>> {
    let lines: Vec<&str> = index.lines().collect();
    let mut features = HashMap::new();
    let mut i = 0;
    while i + 1 < lines.len() {
        if !(lines[i].trim().starts_with('|') && is_separator(lines[i + 1])) {
            i += 1;
            continue;
        }
        let header = cells(lines[i]);
        let column = |name: &str| header.iter().position(|c| *c == name);
        let (Some(id), Some(product), Some(kind)) = (column("ID"), column("제품"), column("구분"))
        else {
            bad(
                problems,
                format!(
                    "index table without ID, 제품 and 구분 columns: {:?}",
                    lines[i]
                ),
            );
            i += 2;
            continue;
        };
        i += 2;
        while i < lines.len() && lines[i].trim().starts_with('|') {
            let row = cells(lines[i]);
            match (row.get(id), row.get(product), row.get(kind)) {
                (Some(id), Some(product), Some(kind)) => {
                    features.insert(*id, Feature { product, kind });
                }
                _ => bad(problems, format!("index row too short: {:?}", lines[i])),
            }
            i += 1;
        }
    }
    if features.is_empty() {
        bad(problems, "docs/spec/index.md has no feature rows".into());
    }
    features
}

/// The ids some registered type claims. Reports malformed lines, ids outside the table, and a
/// type that lists one id twice.
fn parse_claims<'a>(
    claims: &'a str,
    rows: &[Row],
    problems: &mut Vec<Problem>,
) -> HashSet<&'a str> {
    let ids: HashSet<&str> = rows.iter().map(|row| row.id).collect();
    let mut per_type: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    for line in claims.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        let [type_name, id] = fields[..] else {
            bad(
                problems,
                format!("claim line without exactly one tab: {line:?}"),
            );
            continue;
        };
        if type_name.is_empty() || id.is_empty() {
            bad(
                problems,
                format!("claim line with an empty field: {line:?}"),
            );
            continue;
        }
        *per_type.entry((type_name, id)).or_default() += 1;
    }
    let mut claimed = HashSet::new();
    for ((type_name, id), count) in per_type {
        if count > 1 {
            problems.push(Problem::DuplicateClaim {
                type_name: type_name.into(),
                situation_id: id.into(),
            });
        }
        if ids.contains(id) {
            claimed.insert(id);
        } else {
            problems.push(Problem::UnknownClaim {
                type_name: type_name.into(),
                situation_id: id.into(),
            });
        }
    }
    claimed
}

fn check_why(
    why: &Why,
    features: &HashMap<&str, Feature>,
    parts: &[(&str, &str)],
    problems: &mut Vec<Problem>,
) {
    let (feature, kind) = match why {
        Why::Studio(feature) => (*feature, WhyKind::Studio),
        Why::Retired(feature) => (*feature, WhyKind::Retired),
        Why::RemovedBySpec { feature, quote } => {
            if quote.trim().is_empty() {
                bad(
                    problems,
                    format!("RemovedBySpec({feature}) has an empty quote"),
                );
            }
            (*feature, WhyKind::RemovedBySpec)
        }
    };
    let Some(row) = features.get(feature) else {
        problems.push(Problem::UnknownFeature {
            feature: feature.into(),
        });
        return;
    };
    let fits = match kind {
        WhyKind::Studio => row.product == STUDIO,
        WhyKind::Retired => row.kind == RETIRED,
        WhyKind::RemovedBySpec => row.kind != RETIRED && row.product != STUDIO,
    };
    if !fits {
        problems.push(Problem::WrongFeatureKind {
            feature: feature.into(),
            why: kind,
        });
    }
    if let Why::RemovedBySpec { quote, .. } = why {
        let quote = quote.trim();
        let found = !quote.is_empty()
            && feature_sections(parts, feature)
                .iter()
                .flatten()
                .any(|line| line.trim().contains(quote));
        if !found {
            problems.push(Problem::QuoteNotFound {
                feature: feature.into(),
                quote: (*quote).into(),
            });
        }
    }
}

/// The lines of each `#### <feature>` section in the part files, heading excluded.
fn feature_sections<'a>(parts: &[(&str, &'a str)], feature: &str) -> Vec<Vec<&'a str>> {
    let heading = format!("#### {feature}");
    let opens = |line: &str| line == heading || line.starts_with(&format!("{heading} "));
    let closes = |line: &str| ["#### ", "### ", "## "].iter().any(|h| line.starts_with(h));
    let mut sections = Vec::new();
    for (_, text) in parts {
        let lines: Vec<&str> = text.lines().collect();
        for (at, _) in lines.iter().enumerate().filter(|(_, line)| opens(line)) {
            let body = &lines[at + 1..];
            let end = body
                .iter()
                .position(|line| closes(line))
                .unwrap_or(body.len());
            sections.push(body[..end].to_vec());
        }
    }
    sections
}
