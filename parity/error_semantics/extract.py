"""Extract the old server's error situations into parity/error_semantics/table.tsv.

Usage
  python parity/error_semantics/extract.py            check table.tsv and names.tsv are current
  python parity/error_semantics/extract.py --write    rewrite table.tsv from the old code
  python parity/error_semantics/extract.py --update-names
                                                      append proposed names for new situations
                                                      and drop names whose situation is gone
  python parity/error_semantics/extract.py --report   per-area counts, top codes, unresolved sites

The old repo is read with `ast` only and never imported. Its path comes from $OLD_GCS.
"""

from __future__ import annotations

import argparse
import ast
import collections
import os
import re
import sys
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
TABLE = HERE / "table.tsv"
NAMES = HERE / "names.tsv"

TAB = "\t"
DEFAULT_OLD_GCS = r"C:\workspace\01_company\gcs\old\dx-sky_gcs"
TABLE_HEADER = ("situation_id", "old_code", "old_status", "area", "source")
NAMES_HEADER = ("signature", "situation_id")

# Longest matching prefix wins. Paths are relative to the old repo root.
# `area` is the new domain whose error enum must cover the situation.
AREA_BY_PREFIX: dict[str, str] = {
    "backend/api/errors.py": "platform",
    "backend/api/exception_handlers.py": "platform",
    "backend/api/auth_dependencies.py": "accounts",
    "backend/api/frontend_dist_route.py": "platform",
    "backend/api/operation_audit.py": "platform",
    "backend/api/profile_registry_routes.py": "catalog",
    "backend/api/routers/": "platform",
    "backend/api/routers/ai_deploy.py": "deploy",
    "backend/api/routers/ai_fleet_status.py": "deploy",
    "backend/api/routers/ai_model": "fleet",
    "backend/api/routers/ai_settings.py": "fleet",
    "backend/api/routers/ai_task_profiles.py": "fleet",
    "backend/api/routers/ai_transfer.py": "deploy",
    "backend/api/routers/assistant": "assistant",
    "backend/api/routers/audit_events.py": "platform",
    "backend/api/routers/auth.py": "accounts",
    "backend/api/routers/basemap.py": "platform",
    "backend/api/routers/companion_": "fleet",
    "backend/api/routers/connection_setup_wizard.py": "fleet",
    "backend/api/routers/data_": "platform",
    "backend/api/routers/database_backups.py": "platform",
    "backend/api/routers/drone_release": "deploy",
    "backend/api/routers/fences.py": "ops",
    "backend/api/routers/fleet_survey.py": "fleet",
    "backend/api/routers/flight_": "records",
    "backend/api/routers/links.py": "ops",
    "backend/api/routers/media_server_auth.py": "ops",
    "backend/api/routers/mission": "mission",
    "backend/api/routers/part_": "catalog",
    "backend/api/routers/payload_registry.py": "fleet",
    "backend/api/routers/rtk_profile_registry.py": "fleet",
    "backend/api/routers/setup_": "platform",
    "backend/api/routers/sim_flight_check.py": "validation",
    "backend/api/routers/site_profile_registry.py": "fleet",
    "backend/api/routers/software_transfer.py": "deploy",
    "backend/api/routers/sortie_": "records",
    "backend/api/routers/terrain_grid.py": "mission",
    "backend/api/routers/vehicle_calibration.py": "fleet",
    "backend/api/routers/vehicle_commands.py": "ops",
    "backend/api/routers/vehicle_config.py": "fleet",
    "backend/api/routers/vehicle_diagnostics.py": "fleet",
    "backend/api/routers/vehicle_enrollment.py": "fleet",
    "backend/api/routers/vehicle_fences.py": "ops",
    "backend/api/routers/vehicle_link_signing.py": "fleet",
    "backend/api/routers/vehicle_management.py": "fleet",
    "backend/api/routers/vehicle_missions.py": "mission",
    "backend/api/routers/vehicle_parameters.py": "fleet",
    "backend/api/routers/vehicle_readiness.py": "ops",
    "backend/api/routers/vehicle_registry.py": "fleet",
    "backend/api/routers/vehicle_setup_wizard.py": "fleet",
    "backend/api/routers/vehicle_sim.py": "sim",
    "backend/api/routers/vehicle_software.py": "deploy",
    "backend/api/routers/vehicle_spec_": "design",
    "backend/api/routers/vehicle_teams.py": "fleet",
    "backend/api/routers/video.py": "ops",
    "backend/api/": "platform",
    "backend/accounts/": "accounts",
    "backend/assistant/": "assistant",
    "backend/commands/": "ops",
    "backend/comms/": "ops",
    "backend/fleet/": "fleet",
    "backend/flight_records/": "records",
    "backend/missions/": "mission",
    "backend/model_registry/": "fleet",
    "backend/platform/": "platform",
    "backend/spatial/": "ops",
    "backend/telemetry/": "ops",
    "backend/video/": "ops",
}

# errors.py holds the shared status maps of several domains, so the map decides the area there.
AREA_BY_MAP: dict[tuple[str, str], str] = {
    ("backend/api/errors.py", "COMMAND_ERR_STATUS"): "ops",
    ("backend/api/errors.py", "MISSION_ERR_STATUS"): "mission",
    ("backend/api/errors.py", "SIM_ERR_STATUS"): "sim",
}

# Domain refusals built as `Error(code, message)` or as a coded exception. Routers pass their
# `.code` through to HTTP unread (`api_error(503, result.error.code)`), so the status is `dyn`.
DOMAIN_ERROR_TYPES = frozenset({"Error", "AssistantError", "BackupError", "BundleError", "RestoreError", "StorageSwitchError"})

STATUS_MAP_NAME = re.compile(r"STATUS")
CODE_SHAPE = re.compile(r"^[a-z][a-z0-9_]*$")
DYNAMIC = "dyn"


class ExtractError(Exception):
    """A problem the person running the extractor can fix. The message says how."""


@dataclass(frozen=True)
class Site:
    """One place in the old code that fixes an error code together with an HTTP status."""

    kind: str  # status_map | api_error | http_exception | json_response | domain_error
    code: str
    status: str  # an HTTP status, or DYNAMIC when the code picks it at run time
    path: str  # relative to the old repo root, posix separators
    line: int
    scope: str  # enclosing function, or the status map's name

    @property
    def base_signature(self) -> str:
        return f"{self.kind}|{self.path}|{self.scope}|{self.code}|{self.status}"


@dataclass(frozen=True)
class Unresolved:
    kind: str
    path: str
    line: int
    scope: str
    text: str


@dataclass(frozen=True)
class Situation:
    site: Site
    signature: str  # base signature plus an ordinal among identical base signatures
    area: str


Scalar = str | int


def is_scalar(value: object) -> bool:
    return isinstance(value, (str, int)) and not isinstance(value, bool)


def module_constants(tree: ast.Module) -> dict[str, Scalar]:
    found: dict[str, Scalar] = {}
    for node in tree.body:
        target, value = None, None
        if isinstance(node, ast.Assign) and len(node.targets) == 1:
            target, value = node.targets[0], node.value
        elif isinstance(node, ast.AnnAssign) and node.value is not None:
            target, value = node.target, node.value
        if isinstance(target, ast.Name) and isinstance(value, ast.Constant) and is_scalar(value.value):
            found[target.id] = value.value
    return found


class Constants:
    """Module-level scalar constants; a name defined twice with different values is ambiguous."""

    def __init__(self, per_file: dict[str, dict[str, Scalar]]):
        self.per_file = per_file
        seen: dict[str, set[Scalar]] = collections.defaultdict(set)
        for consts in per_file.values():
            for name, value in consts.items():
                seen[name].add(value)
        self.unique = {n: next(iter(v)) for n, v in seen.items() if len(v) == 1}

    def lookup(self, path: str, name: str) -> Scalar | None:
        local = self.per_file.get(path, {})
        return local[name] if name in local else self.unique.get(name)


def is_status_map_name(name: str) -> bool:
    return name.isupper() or name.lstrip("_").isupper()


class FileVisitor(ast.NodeVisitor):
    def __init__(self, path: str, consts: Constants):
        self.path = path
        self.consts = consts
        self.scope: list[str] = []
        self.sites: list[Site] = []
        self.unresolved: list[Unresolved] = []
        self.status_maps: dict[str, dict[str, int]] = {}

    @property
    def scope_name(self) -> str:
        return ".".join(self.scope) or "<module>"

    def scalar(self, node: ast.expr) -> Scalar | None:
        if isinstance(node, ast.Constant) and is_scalar(node.value):
            return node.value
        if isinstance(node, ast.Name):
            return self.consts.lookup(self.path, node.id)
        return None

    def skip(self, kind: str, node: ast.AST) -> None:
        self.unresolved.append(Unresolved(kind, self.path, node.lineno, self.scope_name, ast.unparse(node)[:100]))

    def add(self, kind: str, code: str, status: str, node: ast.AST, scope: str | None = None) -> None:
        self.sites.append(Site(kind, code, status, self.path, node.lineno, scope or self.scope_name))

    def visit_ClassDef(self, node: ast.ClassDef) -> None:
        self.scope.append(node.name)
        self.generic_visit(node)
        self.scope.pop()

    def visit_FunctionDef(self, node: ast.FunctionDef) -> None:
        self.scope.append(node.name)
        self.generic_visit(node)
        self.scope.pop()

    visit_AsyncFunctionDef = visit_FunctionDef  # type: ignore[assignment]

    def is_http_status(self, node: ast.expr | None) -> bool:
        value = self.scalar(node) if node is not None else None
        return isinstance(value, int) and 100 <= value <= 599

    def holds_statuses(self, table: ast.Dict) -> bool:
        """True when every entry maps a code to an HTTP status, or an HTTP status to a code."""
        entries = [(k, v) for k, v in zip(table.keys, table.values) if k is not None]
        return bool(entries) and (
            all(self.is_http_status(v) for _, v in entries) or all(self.is_http_status(k) for k, _ in entries)
        )

    def collect_status_map(self, name: str, table: ast.Dict) -> None:
        resolved: dict[str, int] = {}
        for key, value in zip(table.keys, table.values):
            if key is None:  # `**OTHER` spread, counted where OTHER is defined
                continue
            code, status = self.scalar(key), self.scalar(value)
            if isinstance(code, int) and isinstance(status, str):  # status -> fallback code
                code, status = status, code
            if isinstance(code, str) and isinstance(status, int):
                resolved[code] = status
                self.add("status_map", code, str(status), key, scope=name)
            else:
                self.skip("status_map", key)
        self.status_maps[name] = resolved

    def visit_Assign(self, node: ast.Assign) -> None:
        target = node.targets[0] if len(node.targets) == 1 else None
        self.visit_assignment(target, node.value)
        self.generic_visit(node)

    def visit_AnnAssign(self, node: ast.AnnAssign) -> None:
        self.visit_assignment(node.target, node.value)
        self.generic_visit(node)

    def visit_assignment(self, target: ast.expr | None, value: ast.expr | None) -> None:
        if self.scope or not isinstance(target, ast.Name) or not isinstance(value, ast.Dict):
            return
        if STATUS_MAP_NAME.search(target.id) and is_status_map_name(target.id) and self.holds_statuses(value):
            self.collect_status_map(target.id, value)

    def status_values(self, node: ast.expr) -> list[str]:
        """Possible statuses of a call's status argument. A run-time choice by code is `dyn`."""
        if isinstance(node, ast.IfExp):
            return self.status_values(node.body) + self.status_values(node.orelse)
        value = self.scalar(node)
        if isinstance(value, int):
            return [str(value)]
        if (
            isinstance(node, ast.Subscript)
            and isinstance(node.value, ast.Name)
            and node.value.id in self.status_maps
        ):
            key = self.scalar(node.slice)
            mapped = self.status_maps[node.value.id].get(key) if isinstance(key, str) else None
            if mapped is not None:
                return [str(mapped)]
        return [DYNAMIC]

    def code_of(self, node: ast.expr | None) -> str | None:
        value = self.scalar(node) if node is not None else None
        return value if isinstance(value, str) and CODE_SHAPE.match(value) else None

    def visit_Call(self, node: ast.Call) -> None:
        name = call_name(node)
        if name == "api_error":
            self.api_error(node)
        elif name == "HTTPException":
            self.http_exception(node)
        elif name == "JSONResponse":
            self.json_response(node)
        elif name == "fail":
            self.fail_inline_map(node)
        elif name in DOMAIN_ERROR_TYPES:
            self.domain_error(node)
        self.generic_visit(node)

    def api_error(self, node: ast.Call) -> None:
        if len(node.args) < 2:
            self.skip("api_error", node)
            return
        code = self.code_of(node.args[1])
        if code is None:
            self.skip("api_error", node)
            return
        for status in self.status_values(node.args[0]):
            self.add("api_error", code, status, node)

    def http_exception(self, node: ast.Call) -> None:
        status_arg = keyword(node, "status_code") or (node.args[0] if node.args else None)
        detail = keyword(node, "detail") or (node.args[1] if len(node.args) > 1 else None)
        if isinstance(detail, ast.Dict):
            detail = dict_get(detail, "code")
        code = self.code_of(detail)
        if status_arg is None or code is None:
            self.skip("http_exception", node)
            return
        for status in self.status_values(status_arg):
            self.add("http_exception", code, status, node)

    def json_response(self, node: ast.Call) -> None:
        status_arg = keyword(node, "status_code")
        if status_arg is None:
            return
        for inner in ast.walk(node):
            if isinstance(inner, ast.Call) and call_name(inner) in ("error_body", "error_detail") and inner.args:
                code = self.code_of(inner.args[0])
                if code is not None:
                    for status in self.status_values(status_arg):
                        self.add("json_response", code, status, inner)

    def domain_error(self, node: ast.Call) -> None:
        """A code that is not a literal here is another error's code passed on, so it is not a site."""
        code = self.code_of(node.args[0]) if node.args else None
        if code is not None:
            self.add("domain_error", code, DYNAMIC, node)

    def fail_inline_map(self, node: ast.Call) -> None:
        table = node.args[1] if len(node.args) > 1 else None
        if isinstance(table, ast.Dict) and self.holds_statuses(table):
            self.collect_status_map(f"{self.scope[-1] if self.scope else 'module'}.fail_map", table)


def call_name(node: ast.Call) -> str | None:
    func = node.func
    if isinstance(func, ast.Name):
        return func.id
    if isinstance(func, ast.Attribute):
        return func.attr
    return None


def keyword(node: ast.Call, name: str) -> ast.expr | None:
    return next((kw.value for kw in node.keywords if kw.arg == name), None)


def dict_get(table: ast.Dict, key: str) -> ast.expr | None:
    for k, v in zip(table.keys, table.values):
        if isinstance(k, ast.Constant) and k.value == key:
            return v
    return None


def area_of(path: str, scope: str) -> str:
    if (path, scope) in AREA_BY_MAP:
        return AREA_BY_MAP[(path, scope)]
    matches = [prefix for prefix in AREA_BY_PREFIX if path.startswith(prefix)]
    if not matches:
        raise ExtractError(f"{path}: no entry in AREA_BY_PREFIX. Add one to extract.py.")
    return AREA_BY_PREFIX[max(matches, key=len)]


def python_files(root: Path) -> list[Path]:
    backend = root / "backend"
    return sorted(p for p in backend.rglob("*.py") if "__pycache__" not in p.parts)


def relative(root: Path, path: Path) -> str:
    return path.relative_to(root).as_posix()


def extract(root: Path) -> tuple[list[Situation], list[Unresolved]]:
    trees = {
        relative(root, p): ast.parse(p.read_text(encoding="utf-8"), filename=str(p)) for p in python_files(root)
    }
    consts = Constants({path: module_constants(tree) for path, tree in trees.items()})
    sites: list[Site] = []
    unresolved: list[Unresolved] = []
    for path, tree in trees.items():
        visitor = FileVisitor(path, consts)
        visitor.visit(tree)
        sites.extend(visitor.sites)
        unresolved.extend(visitor.unresolved)

    # A domain code that an HTTP site already names is covered there; only the rest reach HTTP unseen.
    named = {s.code for s in sites if s.kind != "domain_error"}
    sites = [s for s in sites if s.kind != "domain_error" or s.code not in named]
    sites.sort(key=lambda s: (s.path, s.line, s.kind, s.code, s.status))
    ordinal: collections.Counter[str] = collections.Counter()
    situations = []
    for site in sites:
        ordinal[site.base_signature] += 1
        signature = f"{site.base_signature}|{ordinal[site.base_signature]}"
        situations.append(Situation(site, signature, area_of(site.path, site.scope)))
    return situations, unresolved


def snake(text: str) -> str:
    return re.sub(r"[^a-z0-9]+", "_", text.lower()).strip("_")


def propose_names(situations: list[Situation], taken: set[str]) -> dict[str, str]:
    """A first proposal from file, function (or status map) and code. A human may edit names.tsv after."""
    proposed: dict[str, str] = {}
    for s in situations:
        site = s.site
        if site.kind == "status_map":
            noise = {"status", "statuses", "err", "error", "fail", "map"}
            where = "_".join(t for t in snake(site.scope).split("_") if t not in noise)
        else:
            where = snake(site.scope.rsplit(".", 1)[-1])
        base = "_".join(part for part in (snake(Path(site.path).stem), where, site.code) if part)
        name = base
        for n in range(2, 1000):
            if name not in taken:
                break
            name = f"{base}_{n}"
        taken.add(name)
        proposed[s.signature] = name
    return proposed


def read_tsv(path: Path, header: tuple[str, ...]) -> list[tuple[str, ...]]:
    if not path.exists():
        return []
    lines = path.read_text(encoding="utf-8").splitlines()
    if not lines or tuple(lines[0].split("\t")) != header:
        raise ExtractError(f"{path.name}: the first line must be the header {TAB.join(header)!r}")
    rows = []
    for number, line in enumerate(lines[1:], 2):
        cells = tuple(line.split("\t"))
        if len(cells) != len(header):
            raise ExtractError(f"{path.name}:{number}: expected {len(header)} tab-separated cells")
        rows.append(cells)
    return rows


def write_tsv(path: Path, header: tuple[str, ...], rows: list[tuple[str, ...]]) -> None:
    text = "".join(TAB.join(r) + "\n" for r in (header, *rows))
    path.write_text(text, encoding="utf-8", newline="\n")


def load_names() -> dict[str, str]:
    names: dict[str, str] = {}
    for signature, situation_id in read_tsv(NAMES, NAMES_HEADER):
        if signature in names:
            raise ExtractError(f"names.tsv: duplicate signature {signature}")
        if not re.fullmatch(r"[a-z][a-z0-9_]*", situation_id):
            raise ExtractError(f"names.tsv: {situation_id!r} is not snake_case")
        names[signature] = situation_id
    duplicated = [n for n, c in collections.Counter(names.values()).items() if c > 1]
    if duplicated:
        raise ExtractError(f"names.tsv: situation_id used twice: {', '.join(sorted(duplicated))}")
    return names


def render_table(situations: list[Situation], names: dict[str, str]) -> list[tuple[str, ...]]:
    missing = [s.signature for s in situations if s.signature not in names]
    if missing:
        shown = "\n  ".join(missing[:10])
        raise ExtractError(
            f"{len(missing)} situations have no name in names.tsv, for example:\n  {shown}\n"
            "Run with --update-names to append proposals, then review them."
        )
    rows = [
        (names[s.signature], s.site.code, s.site.status, s.area, f"{s.site.path}:{s.site.line}")
        for s in situations
    ]
    return sorted(rows, key=lambda r: (r[3], r[0]))


def update_names(situations: list[Situation]) -> tuple[int, int]:
    names = load_names()
    live = {s.signature for s in situations}
    kept = {sig: sid for sig, sid in names.items() if sig in live}
    fresh = [s for s in situations if s.signature not in kept]
    kept.update(propose_names(fresh, set(kept.values())))
    write_tsv(NAMES, NAMES_HEADER, sorted(kept.items()))
    return len(fresh), len(names) - (len(kept) - len(fresh))


def old_gcs_path() -> Path:
    path = Path(os.environ.get("OLD_GCS", DEFAULT_OLD_GCS))
    if not (path / "backend").is_dir():
        raise ExtractError(
            f"The old repo is not at {path}. Set OLD_GCS to the dx-sky_gcs checkout (the folder that holds backend/)."
        )
    return path


def report(situations: list[Situation], unresolved: list[Unresolved]) -> str:
    by_area = collections.Counter(s.area for s in situations)
    by_code = collections.Counter(s.site.code for s in situations)
    by_kind = collections.Counter(s.site.kind for s in situations)
    lines = [f"situations: {len(situations)}", "", "per area"]
    lines += [f"  {area:<12}{n}" for area, n in sorted(by_area.items(), key=lambda kv: (-kv[1], kv[0]))]
    lines += ["", "per source kind"]
    lines += [f"  {kind:<16}{n}" for kind, n in sorted(by_kind.items())]
    lines += ["", "10 most frequent codes"]
    lines += [f"  {code:<36}{n}" for code, n in by_code.most_common(10)]
    lines += ["", f"unresolved sites (code or status not a literal): {len(unresolved)}"]
    lines += [f"  {u.path}:{u.line} {u.kind} {u.text}" for u in unresolved]
    return "\n".join(lines)


def diff_against_table(rows: list[tuple[str, ...]]) -> list[str]:
    """Lines only in table.tsv start with `-`, lines only in the fresh extraction with `+`."""
    current = read_tsv(TABLE, TABLE_HEADER)
    return [f"- {TAB.join(r)}" for r in current if r not in rows] + [
        f"+ {TAB.join(r)}" for r in rows if r not in current
    ]


def fresh_rows() -> list[tuple[str, ...]]:
    situations, _ = extract(old_gcs_path())
    return render_table(situations, load_names())


def run(args: argparse.Namespace) -> int:
    situations, unresolved = extract(old_gcs_path())
    if args.report:
        print(report(situations, unresolved))
    if args.update_names:
        added, dropped = update_names(situations)
        print(f"names.tsv: {added} added, {dropped} dropped")
        return 0
    rows = render_table(situations, load_names())
    if args.write:
        write_tsv(TABLE, TABLE_HEADER, rows)
        print(f"table.tsv: {len(rows)} rows")
        return 0
    live = {s.signature for s in situations}
    stale = [r for r in read_tsv(NAMES, NAMES_HEADER) if r[0] not in live]
    if stale:
        print(f"names.tsv has {len(stale)} signatures with no situation. Run --update-names.", file=sys.stderr)
        return 1
    changes = diff_against_table(rows)
    if changes:
        print("table.tsv differs from the old code. Run with --write.", *changes[:40], sep="\n", file=sys.stderr)
        return 1
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--write", action="store_true", help="rewrite table.tsv")
    parser.add_argument("--update-names", action="store_true", help="append proposed names, drop stale ones")
    parser.add_argument("--report", action="store_true", help="print counts and unresolved sites")
    try:
        return run(parser.parse_args(argv))
    except ExtractError as err:
        print(err, file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
