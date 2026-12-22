//! `cargo xtask guard-sites` (G5-30, spec appendix B): every `GuardSite` has a live `b_site_*`
//! test and a call in non-test product code, apart from the sites the exemption lists name.
//!
//! The sites come from the `guard_sites!` invocation in the `ops-api` package's `src/guard.rs`.
//! Every lib, bin and test target is walked from its root through `mod` items, honouring
//! `#[path]`. A reference is a `GuardSite::<Site>` path, in code or inside a macro's tokens, in a
//! lib or bin tree outside `#[cfg(test)]`. A live test is an `fn b_site_<site>` with a test
//! attribute and no `#[ignore]`, in any tree a target reaches.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use cargo_metadata::{MetadataCommand, TargetKind};
use proc_macro2::{Delimiter, Span, TokenStream, TokenTree};
use syn::visit::{self, Visit};
use syn::{Attribute, Ident, ImplItem, Item, ItemFn, ItemMod, Macro, Meta, TraitItem};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const USAGE: &str = "usage: cargo xtask guard-sites [--manifest-path <Cargo.toml>]";

/// Sites whose `b_site_*` test arrives with the unit named.
const PENDING_TESTS: &[(&str, &str)] = &[("ShellQuit", "G8-05"), ("Upgrade", "G8-06")];
/// Sites whose product caller arrives with the unit named.
const PENDING_CALLERS: &[(&str, &str)] = &[("ShellQuit", "G8-05"), ("Upgrade", "G8-06")];
/// Sites checked by a caller that receives the site from elsewhere, so no product code names
/// them: the assistant's card execution passes the site its card carries.
const DELEGATED: &[&str] = &["AssistantCardExecute"];

const GUARD_PACKAGE: &str = "ops-api";
const GUARD_FILE: &str = "src/guard.rs";
const GUARD_MACRO: &str = "guard_sites";
const GUARD_ENUM: &str = "GuardSite";
const TEST_PREFIX: &str = "b_site_";

struct Site {
    name: String,
    policy: String,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Location {
    file: String,
    line: usize,
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.file, self.line)
    }
}

/// What the walk found, each keyed by site name, the first location kept.
#[derive(Default)]
struct Found {
    tests: BTreeMap<String, Location>,
    callers: BTreeMap<String, Location>,
}

fn snake_case(site: &str) -> String {
    let mut snake = String::with_capacity(site.len() + 4);
    for (at, c) in site.chars().enumerate() {
        if c.is_ascii_uppercase() && at > 0 {
            snake.push('_');
        }
        snake.push(c.to_ascii_lowercase());
    }
    snake
}

/// The `guard_sites!` entries, `Site => policy,`, in declaration order.
fn read_sites(guard: &Path) -> Result<Vec<Site>> {
    let text = std::fs::read_to_string(guard)
        .map_err(|error| format!("cannot read {}: {error}", guard.display()))?;
    let file = syn::parse_file(&text)
        .map_err(|error| format!("cannot parse {}: {error}", guard.display()))?;
    let tokens = file
        .items
        .iter()
        .find_map(|item| match item {
            Item::Macro(item) if item.ident.is_none() && item.mac.path.is_ident(GUARD_MACRO) => {
                Some(item.mac.tokens.clone())
            }
            _ => None,
        })
        .ok_or_else(|| format!("no {GUARD_MACRO}! invocation in {}", guard.display()))?;

    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    tokens
        .split(|token| matches!(token, TokenTree::Punct(punct) if punct.as_char() == ','))
        .filter(|entry| !entry.is_empty())
        .map(|entry| site_entry(entry, guard))
        .collect()
}

fn site_entry(entry: &[TokenTree], guard: &Path) -> Result<Site> {
    let malformed = || {
        format!(
            "{GUARD_MACRO}! entry is not `Site => policy` in {}",
            guard.display()
        )
    };
    let [
        TokenTree::Ident(name),
        TokenTree::Punct(eq),
        TokenTree::Punct(gt),
        policy @ ..,
    ] = entry
    else {
        return Err(malformed().into());
    };
    if eq.as_char() != '=' || gt.as_char() != '>' || policy.is_empty() {
        return Err(malformed().into());
    }
    let policy: String = policy
        .iter()
        .cloned()
        .collect::<TokenStream>()
        .to_string()
        .split_whitespace()
        .collect();
    Ok(Site {
        name: name.to_string(),
        policy: policy
            .strip_prefix("GuardPolicy::")
            .unwrap_or(&policy)
            .to_owned(),
    })
}

/// `a/./b/../c` as `a/c`, so a `#[path = "../x.rs"]` file prints and dedups by one name.
fn normalize(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normal.pop();
            }
            other => normal.push(other),
        }
    }
    normal
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Tree {
    /// A lib or bin target: its non-test code is product code.
    Product,
    Test,
}

/// Where a module's `mod` items find their files, as rustc decides it: `dir` is the module's
/// directory, and `relative` the file stem a non-`mod.rs` file adds for its children.
#[derive(Clone)]
struct ModDir {
    dir: PathBuf,
    relative: Option<String>,
}

impl ModDir {
    /// A crate root, a `mod.rs`, or a file a `#[path]` named.
    fn owning(file: &Path) -> ModDir {
        ModDir {
            dir: file.parent().map(Path::to_path_buf).unwrap_or_default(),
            relative: None,
        }
    }

    fn children(&self) -> PathBuf {
        match &self.relative {
            Some(relative) => self.dir.join(relative),
            None => self.dir.clone(),
        }
    }
}

fn is_cfg_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let Meta::List(list) = &attr.meta else {
            return false;
        };
        cfg_needs_test(list.tokens.clone())
    })
}

/// `test`, or `all(..)` with `test` among its terms.
fn cfg_needs_test(tokens: TokenStream) -> bool {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    match tokens.as_slice() {
        [TokenTree::Ident(ident)] => ident == "test",
        [TokenTree::Ident(ident), TokenTree::Group(group)]
            if ident == "all" && group.delimiter() == Delimiter::Parenthesis =>
        {
            group
                .stream()
                .into_iter()
                .any(|token| matches!(&token, TokenTree::Ident(ident) if ident == "test"))
        }
        _ => false,
    }
}

fn path_attr(attrs: &[Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| {
        if !attr.path().is_ident("path") {
            return None;
        }
        match &attr.meta {
            Meta::NameValue(value) => match &value.value {
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(path),
                    ..
                }) => Some(path.value()),
                _ => None,
            },
            _ => None,
        }
    })
}

fn last_segment_is(attr: &Attribute, name: &str) -> bool {
    attr.path()
        .segments
        .last()
        .is_some_and(|segment| segment.ident == name)
}

fn is_live_test(item: &ItemFn) -> bool {
    item.attrs.iter().any(|attr| last_segment_is(attr, "test"))
        && !item
            .attrs
            .iter()
            .any(|attr| last_segment_is(attr, "ignore"))
}

fn line(span: Span) -> usize {
    span.start().line
}

/// One module file to walk.
struct Pending {
    file: PathBuf,
    dirs: ModDir,
    cfg_test: bool,
}

struct Walk<'a> {
    root: &'a Path,
    sites: &'a BTreeSet<String>,
    tests: BTreeMap<String, String>,
    found: Found,
    walked: HashSet<(PathBuf, Tree, bool)>,
}

impl Walk<'_> {
    fn shown(&self, file: &Path) -> String {
        file.strip_prefix(self.root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/")
    }

    fn target(&mut self, root: &Path, tree: Tree) -> Result<()> {
        let mut queue = vec![Pending {
            file: normalize(root),
            dirs: ModDir::owning(root),
            cfg_test: false,
        }];
        while let Some(pending) = queue.pop() {
            if !self
                .walked
                .insert((pending.file.clone(), tree, pending.cfg_test))
            {
                continue;
            }
            let text = std::fs::read_to_string(&pending.file)
                .map_err(|error| format!("cannot read {}: {error}", pending.file.display()))?;
            let file = syn::parse_file(&text)
                .map_err(|error| format!("cannot parse {}: {error}", pending.file.display()))?;
            let shown = self.shown(&pending.file);
            let mut visitor = FileVisitor {
                walk: self,
                file: shown,
                tree,
                cfg_test: pending.cfg_test || is_cfg_test(&file.attrs),
                dirs: pending.dirs,
                queue: Vec::new(),
            };
            visitor.visit_file(&file);
            queue.append(&mut visitor.queue);
        }
        Ok(())
    }
}

struct FileVisitor<'w, 'a> {
    walk: &'w mut Walk<'a>,
    file: String,
    tree: Tree,
    /// Inside `#[cfg(test)]` code, where no reference counts as a product caller.
    cfg_test: bool,
    dirs: ModDir,
    queue: Vec<Pending>,
}

impl FileVisitor<'_, '_> {
    fn reference(&mut self, site: &Ident) {
        let name = site.to_string();
        if self.tree != Tree::Product || self.cfg_test || !self.walk.sites.contains(&name) {
            return;
        }
        let location = Location {
            file: self.file.clone(),
            line: line(site.span()),
        };
        self.walk.found.callers.entry(name).or_insert(location);
    }

    /// `GuardSite :: Site` anywhere in a macro's tokens.
    fn macro_tokens(&mut self, tokens: TokenStream) {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        for (at, token) in tokens.iter().enumerate() {
            match token {
                TokenTree::Group(group) => self.macro_tokens(group.stream()),
                TokenTree::Ident(ident) if ident == GUARD_ENUM => {
                    if let [
                        TokenTree::Punct(first),
                        TokenTree::Punct(second),
                        TokenTree::Ident(site),
                        ..,
                    ] = &tokens[at + 1..]
                        && first.as_char() == ':'
                        && second.as_char() == ':'
                    {
                        self.reference(site);
                    }
                }
                _ => {}
            }
        }
    }

    fn scoped(&mut self, attrs: &[Attribute], visit: impl FnOnce(&mut Self)) {
        let outer = self.cfg_test;
        self.cfg_test |= is_cfg_test(attrs);
        visit(self);
        self.cfg_test = outer;
    }

    fn out_of_line(&self, item: &ItemMod) -> Option<Pending> {
        let cfg_test = self.cfg_test || is_cfg_test(&item.attrs);
        if let Some(path) = path_attr(&item.attrs) {
            let file = normalize(&self.dirs.dir.join(path));
            return file.is_file().then(|| Pending {
                dirs: ModDir::owning(&file),
                file,
                cfg_test,
            });
        }
        let name = item.ident.to_string();
        let children = self.dirs.children();
        let flat = children.join(format!("{name}.rs"));
        if flat.is_file() {
            return Some(Pending {
                dirs: ModDir {
                    dir: children,
                    relative: Some(name),
                },
                file: normalize(&flat),
                cfg_test,
            });
        }
        let nested = children.join(&name).join("mod.rs");
        nested.is_file().then(|| Pending {
            dirs: ModDir::owning(&nested),
            file: normalize(&nested),
            cfg_test,
        })
    }
}

impl<'ast> Visit<'ast> for FileVisitor<'_, '_> {
    fn visit_item(&mut self, item: &'ast Item) {
        let attrs: &[Attribute] = match item {
            Item::Const(item) => &item.attrs,
            Item::Enum(item) => &item.attrs,
            Item::Fn(item) => &item.attrs,
            Item::Impl(item) => &item.attrs,
            Item::Macro(item) => &item.attrs,
            Item::Static(item) => &item.attrs,
            Item::Struct(item) => &item.attrs,
            Item::Trait(item) => &item.attrs,
            Item::Type(item) => &item.attrs,
            Item::Use(item) => &item.attrs,
            _ => &[],
        };
        self.scoped(attrs, |this| visit::visit_item(this, item));
    }

    fn visit_impl_item(&mut self, item: &'ast ImplItem) {
        let attrs: &[Attribute] = match item {
            ImplItem::Const(item) => &item.attrs,
            ImplItem::Fn(item) => &item.attrs,
            ImplItem::Type(item) => &item.attrs,
            ImplItem::Macro(item) => &item.attrs,
            _ => &[],
        };
        self.scoped(attrs, |this| visit::visit_impl_item(this, item));
    }

    fn visit_trait_item(&mut self, item: &'ast TraitItem) {
        let attrs: &[Attribute] = match item {
            TraitItem::Const(item) => &item.attrs,
            TraitItem::Fn(item) => &item.attrs,
            TraitItem::Type(item) => &item.attrs,
            TraitItem::Macro(item) => &item.attrs,
            _ => &[],
        };
        self.scoped(attrs, |this| visit::visit_trait_item(this, item));
    }

    fn visit_item_mod(&mut self, item: &'ast ItemMod) {
        let Some((_, items)) = &item.content else {
            if let Some(pending) = self.out_of_line(item) {
                self.queue.push(pending);
            }
            return;
        };
        let inline = match path_attr(&item.attrs) {
            Some(path) => self.dirs.dir.join(path),
            None => self.dirs.children().join(item.ident.to_string()),
        };
        let outer = std::mem::replace(
            &mut self.dirs,
            ModDir {
                dir: inline,
                relative: None,
            },
        );
        self.scoped(&item.attrs, |this| {
            for item in items {
                this.visit_item(item);
            }
        });
        self.dirs = outer;
    }

    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        let name = item.sig.ident.to_string();
        if let Some(snake) = name.strip_prefix(TEST_PREFIX)
            && is_live_test(item)
            && let Some(site) = self.walk.tests.get(snake).cloned()
        {
            let location = Location {
                file: self.file.clone(),
                line: line(item.sig.ident.span()),
            };
            self.walk.found.tests.entry(site).or_insert(location);
        }
        visit::visit_item_fn(self, item);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        for pair in path.segments.iter().collect::<Vec<_>>().windows(2) {
            if pair[0].ident == GUARD_ENUM {
                self.reference(&pair[1].ident);
            }
        }
        visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        self.macro_tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }
}

fn walk(manifest_path: &Path) -> Result<(Vec<Site>, Found)> {
    let metadata = MetadataCommand::new()
        .manifest_path(manifest_path)
        .no_deps()
        .exec()?;
    let root = normalize(metadata.workspace_root.as_std_path());
    let packages = metadata.workspace_packages();
    let guard_package = packages
        .iter()
        .find(|package| package.name.as_str() == GUARD_PACKAGE)
        .ok_or_else(|| format!("no {GUARD_PACKAGE} package in the workspace"))?;
    let guard = guard_package
        .manifest_path
        .parent()
        .ok_or("the guard package has no directory")?
        .as_std_path()
        .join(GUARD_FILE);
    let sites = read_sites(&guard)?;
    let names: BTreeSet<String> = sites.iter().map(|site| site.name.clone()).collect();

    let mut walk = Walk {
        root: &root,
        sites: &names,
        tests: names
            .iter()
            .map(|name| (snake_case(name), name.clone()))
            .collect(),
        found: Found::default(),
        walked: HashSet::new(),
    };
    for package in packages {
        for target in &package.targets {
            let tree = if target.kind.contains(&TargetKind::Test) {
                Tree::Test
            } else if target.kind.iter().any(|kind| {
                matches!(
                    kind,
                    TargetKind::Lib
                        | TargetKind::RLib
                        | TargetKind::DyLib
                        | TargetKind::CDyLib
                        | TargetKind::StaticLib
                        | TargetKind::ProcMacro
                        | TargetKind::Bin
                )
            }) {
                Tree::Product
            } else {
                continue;
            };
            walk.target(target.src_path.as_std_path(), tree)?;
        }
    }
    Ok((sites, walk.found))
}

fn pending(list: &[(&str, &'static str)], site: &str) -> Option<&'static str> {
    list.iter()
        .find(|(name, _)| *name == site)
        .map(|(_, unit)| *unit)
}

/// One line per site for stdout, and the problems for stderr.
fn judge(sites: &[Site], found: &Found) -> (Vec<String>, Vec<String>) {
    let mut lines = Vec::new();
    let mut problems = Vec::new();
    for site in sites {
        let name = site.name.as_str();
        let test = match (found.tests.get(name), pending(PENDING_TESTS, name)) {
            (Some(location), Some(_)) => {
                problems.push(format!("remove {name} from PENDING_TESTS"));
                location.to_string()
            }
            (Some(location), None) => location.to_string(),
            (None, Some(unit)) => format!("pending {unit}"),
            (None, None) => {
                problems.push(format!(
                    "{name} has no live test: no `fn {TEST_PREFIX}{}` with a test attribute \
                     and no #[ignore] in any target",
                    snake_case(name)
                ));
                "missing".to_owned()
            }
        };
        let delegated = DELEGATED.contains(&name);
        let caller = match (found.callers.get(name), pending(PENDING_CALLERS, name)) {
            (Some(location), Some(_)) => {
                problems.push(format!("remove {name} from PENDING_CALLERS"));
                location.to_string()
            }
            (Some(location), None) if delegated => {
                problems.push(format!("remove {name} from DELEGATED"));
                location.to_string()
            }
            (Some(location), None) => location.to_string(),
            (None, Some(unit)) => format!("pending {unit}"),
            (None, None) if delegated => "delegated".to_owned(),
            (None, None) => {
                problems.push(format!(
                    "{name} has no product caller: no `{GUARD_ENUM}::{name}` outside \
                     #[cfg(test)] in any lib or bin target"
                ));
                "missing".to_owned()
            }
        };
        lines.push(format!(
            "{name:<24} {:<36} test {test:<64} caller {caller}",
            site.policy
        ));
    }

    let declared: BTreeSet<&str> = sites.iter().map(|site| site.name.as_str()).collect();
    let lists: [(&str, Vec<&str>); 3] = [
        (
            "PENDING_TESTS",
            PENDING_TESTS.iter().map(|(name, _)| *name).collect(),
        ),
        (
            "PENDING_CALLERS",
            PENDING_CALLERS.iter().map(|(name, _)| *name).collect(),
        ),
        ("DELEGATED", DELEGATED.to_vec()),
    ];
    for (list, names) in lists {
        for name in names {
            if !declared.contains(name) {
                problems.push(format!("remove {name} from {list}: no such site"));
            }
        }
    }
    (lines, problems)
}

fn parse_args(args: &[String]) -> Option<PathBuf> {
    let mut manifest_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()?
        .join("Cargo.toml");
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--manifest-path" => manifest_path = PathBuf::from(args.next()?),
            _ => return None,
        }
    }
    Some(manifest_path)
}

pub fn run(args: &[String]) -> ExitCode {
    let Some(manifest_path) = parse_args(args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let (sites, found) = match walk(&manifest_path) {
        Ok(walked) => walked,
        Err(error) => {
            eprintln!("guard-sites: {error}");
            return ExitCode::from(2);
        }
    };
    let (lines, problems) = judge(&sites, &found);
    for line in &lines {
        println!("{line}");
    }
    if problems.is_empty() {
        eprintln!("guard-sites: {} sites ok", sites.len());
        return ExitCode::SUCCESS;
    }
    for problem in &problems {
        eprintln!("error: {problem}");
    }
    eprintln!("guard-sites: {} problem(s)", problems.len());
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn callers(source: &str) -> BTreeSet<String> {
        let root = PathBuf::new();
        let sites = BTreeSet::from(["FenceUpload".to_owned(), "ParamWrite".to_owned()]);
        let mut walk = Walk {
            root: &root,
            sites: &sites,
            tests: BTreeMap::new(),
            found: Found::default(),
            walked: HashSet::new(),
        };
        let file = syn::parse_file(source).unwrap();
        let mut visitor = FileVisitor {
            walk: &mut walk,
            file: "lib.rs".to_owned(),
            tree: Tree::Product,
            cfg_test: false,
            dirs: ModDir::owning(Path::new("lib.rs")),
            queue: Vec::new(),
        };
        visitor.visit_file(&file);
        walk.found.callers.into_keys().collect()
    }

    #[test]
    fn a_site_inside_a_macro_is_a_reference() {
        let source = "fn guarded(site: GuardSite) -> bool {
            matches!(site, GuardSite::ParamWrite | ops_api::guard::GuardSite::FenceUpload)
        }";
        assert_eq!(
            callers(source),
            BTreeSet::from(["FenceUpload".to_owned(), "ParamWrite".to_owned()])
        );
        assert!(callers("macro_rules! all { ($s:ident) => { GuardSite::$s }; }").is_empty());
    }

    #[test]
    fn only_test_configurations_are_test_code() {
        let test_only = "#[cfg(all(test, unix))]
            fn site() -> GuardSite { GuardSite::ParamWrite }";
        assert!(callers(test_only).is_empty());
        let product = "#[cfg(not(test))]
            fn site() -> GuardSite { GuardSite::ParamWrite }";
        assert_eq!(callers(product), BTreeSet::from(["ParamWrite".to_owned()]));
    }

    #[test]
    fn a_site_name_becomes_its_test_name() {
        assert_eq!(snake_case("AiProfileApply"), "ai_profile_apply");
        assert_eq!(snake_case("Ota"), "ota");
    }
}
