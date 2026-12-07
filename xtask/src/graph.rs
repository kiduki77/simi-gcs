use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use cargo_metadata::{DependencyKind, MetadataCommand};
use serde::Deserialize;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const USAGE: &str =
    "usage: cargo xtask graph [--manifest-path <Cargo.toml>] [--table <crate_graph.toml>]";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    allow: BTreeSet<String>,
    dev: BTreeSet<String>,
}

type Table = BTreeMap<String, Row>;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Normal,
    Dev,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Edge {
    from: String,
    to: String,
    kind: Kind,
}

struct Workspace {
    members: BTreeSet<String>,
    edges: BTreeSet<Edge>,
}

enum Violation {
    MemberNotListed {
        member: String,
    },
    UnknownCrateInTable {
        owner: String,
        name: String,
    },
    EdgeNotAllowed {
        edge: Edge,
        allowed: BTreeSet<String>,
    },
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MemberNotListed { member } => {
                write!(
                    f,
                    "{member} is a workspace member but has no entry in the table"
                )
            }
            Self::UnknownCrateInTable { owner, name } => {
                write!(
                    f,
                    "table entry {owner} names {name}, which has no entry of its own"
                )
            }
            Self::EdgeNotAllowed { edge, allowed } => {
                let kind = match edge.kind {
                    Kind::Normal => "",
                    Kind::Dev => " (dev-dependency)",
                };
                let allowed = if allowed.is_empty() {
                    "none".to_owned()
                } else {
                    allowed
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                write!(
                    f,
                    "{} -> {}{kind} is not allowed (allowed: {allowed})",
                    edge.from, edge.to
                )
            }
        }
    }
}

fn check(table: &Table, workspace: &Workspace) -> Vec<Violation> {
    let mut violations = Vec::new();

    for (owner, row) in table {
        for name in row.allow.iter().chain(&row.dev) {
            if !table.contains_key(name) {
                violations.push(Violation::UnknownCrateInTable {
                    owner: owner.clone(),
                    name: name.clone(),
                });
            }
        }
    }

    for member in &workspace.members {
        if !table.contains_key(member) {
            violations.push(Violation::MemberNotListed {
                member: member.clone(),
            });
        }
    }

    for edge in &workspace.edges {
        let Some(row) = table.get(&edge.from) else {
            continue;
        };
        let allowed: BTreeSet<String> = match edge.kind {
            Kind::Normal => row.allow.clone(),
            Kind::Dev => row.allow.union(&row.dev).cloned().collect(),
        };
        if !allowed.contains(&edge.to) {
            violations.push(Violation::EdgeNotAllowed {
                edge: Edge {
                    from: edge.from.clone(),
                    to: edge.to.clone(),
                    kind: edge.kind,
                },
                allowed,
            });
        }
    }

    violations
}

fn read_workspace(manifest_path: &Path) -> Result<Workspace> {
    let metadata = MetadataCommand::new()
        .manifest_path(manifest_path)
        .no_deps()
        .exec()?;

    let members: BTreeSet<String> = metadata
        .workspace_packages()
        .iter()
        .map(|package| package.name.to_string())
        .collect();

    let mut edges = BTreeSet::new();
    for package in metadata.workspace_packages() {
        for dependency in &package.dependencies {
            if !members.contains(&dependency.name) {
                continue;
            }
            let kind = match dependency.kind {
                DependencyKind::Development => Kind::Dev,
                _ => Kind::Normal,
            };
            edges.insert(Edge {
                from: package.name.to_string(),
                to: dependency.name.clone(),
                kind,
            });
        }
    }

    Ok(Workspace { members, edges })
}

struct Args {
    manifest_path: PathBuf,
    table: PathBuf,
}

impl Args {
    fn parse(args: &[String]) -> Option<Self> {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?;
        let mut parsed = Self {
            manifest_path: repo.join("Cargo.toml"),
            table: repo.join("parity/crate_graph.toml"),
        };
        let mut args = args.iter();
        while let Some(flag) = args.next() {
            let value = PathBuf::from(args.next()?);
            match flag.as_str() {
                "--manifest-path" => parsed.manifest_path = value,
                "--table" => parsed.table = value,
                _ => return None,
            }
        }
        Some(parsed)
    }
}

fn run_checked(args: &Args) -> Result<Vec<Violation>> {
    let text = std::fs::read_to_string(&args.table)
        .map_err(|error| format!("cannot read {}: {error}", args.table.display()))?;
    let table: Table = toml::from_str(&text)
        .map_err(|error| format!("cannot parse {}: {error}", args.table.display()))?;
    let workspace = read_workspace(&args.manifest_path)?;
    println!(
        "graph: {} workspace crates, {} edges between them",
        workspace.members.len(),
        workspace.edges.len()
    );
    Ok(check(&table, &workspace))
}

pub fn run(args: &[String]) -> ExitCode {
    let Some(args) = Args::parse(args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    match run_checked(&args) {
        Ok(violations) if violations.is_empty() => {
            println!("graph: ok");
            ExitCode::SUCCESS
        }
        Ok(violations) => {
            for violation in &violations {
                eprintln!("error: {violation}");
            }
            eprintln!(
                "graph: {} violation(s) against {}",
                violations.len(),
                args.table.display()
            );
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("graph: {error}");
            ExitCode::from(2)
        }
    }
}
