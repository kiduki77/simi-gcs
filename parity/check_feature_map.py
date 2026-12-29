"""기존 API 연산이 기능 명세의 기능 하나에 정확히 대응되는지 검사한다.

사용: python parity/check_feature_map.py <old openapi.json>
feature_map/*.tsv(기능ID, 메서드, 경로)와 docs/spec/parts/*.md(#### 기능ID)를 대조한다.

사용: python parity/check_feature_map.py --new
기존 연산마다 새 연산(new_operation)과 그것을 만든 PR(pr)이 있는지 검사한다. 옛 저장소는 읽지 않는다.
"""

import json
import re
import sys
from collections import defaultdict
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
FEATURE_MAP = ROOT / "parity" / "feature_map"
HTTP_METHODS = {"get", "post", "put", "patch", "delete"}
EXTRA_METHODS = {"WS", "HOOK"}
NEW_CELLS = 5
RETIRED = "폐기"
STUDIO = "studio"
HOOK = "HOOK"
# An operation the spec removes from a feature it keeps: (feature, "<METHOD> <old_path>") -> (spec part, phrase).
# The phrase must stand under that feature's heading, so `폐기` there follows the spec, not the map.
SPEC_REMOVED = {
    ("DEP-01", "POST /api/v1/ai/models/{digest}/recheck"): ("dep.md", "비동기 등록 작업, 다시 검사, 설정 대기 초안은 없다"),
    ("PLT-23", "GET /api/v1/setup/restore"): ("plt.md", "단계 조회와 버리기(`GET /setup/restore`, `DELETE /setup/restore`)는 없다"),
    ("PLT-23", "DELETE /api/v1/setup/restore"): ("plt.md", "단계 조회와 버리기(`GET /setup/restore`, `DELETE /setup/restore`)는 없다"),
}


def openapi_operations(path: Path) -> set[tuple[str, str]]:
    spec = json.loads(path.read_text(encoding="utf-8"))
    return {
        (method.upper(), route)
        for route, ops in spec["paths"].items()
        for method in ops
        if method in HTTP_METHODS
    }


def mapped_operations(feature_map: Path = FEATURE_MAP) -> dict[tuple[str, str], list[str]]:
    owners: dict[tuple[str, str], list[str]] = defaultdict(list)
    for tsv in sorted(feature_map.glob("*.tsv")):
        for lineno, line in enumerate(tsv.read_text(encoding="utf-8").splitlines(), 1):
            if not line.strip():
                continue
            parts = line.split("\t")
            if len(parts) not in (3, NEW_CELLS):
                sys.exit(f"{tsv.name}:{lineno}: 탭으로 나뉜 3칸이나 {NEW_CELLS}칸이 아니다: {line!r}")
            feature_id, method, route = (p.strip() for p in parts[:3])
            owners[(method.upper(), route)].append(feature_id)
    return owners


def spec_feature_ids() -> set[str]:
    ids = set()
    for md in (ROOT / "docs" / "spec" / "parts").glob("*.md"):
        ids.update(re.findall(r"^#### ([A-Z]+-\d+)\b", md.read_text(encoding="utf-8"), re.M))
    return ids


@dataclass(frozen=True)
class NewReport:
    """What `--new` found. Each problem is `{"code": ..., **params}`."""

    rows: int
    problems: list[dict]


def _index(root: Path) -> dict[str, tuple[str, str]]:
    """Feature id -> (제품, 구분) from the spec index table."""
    features = {}
    header: list[str] | None = None
    for line in (root / "docs" / "spec" / "index.md").read_text(encoding="utf-8").splitlines():
        if not line.startswith("|"):
            header = None
            continue
        cells = [c.strip() for c in line.strip().strip("|").split("|")]
        if header is None:
            header = cells
        elif not set(cells[0]) <= {"-", " ", ":"}:
            row = dict(zip(header, cells))
            if "ID" in row and "제품" in row and "구분" in row:
                features[row["ID"]] = (row["제품"], row["구분"])
    return features


def _units(plan: Path) -> set[str]:
    return set(re.findall(r"^#### (\S+) ", plan.read_text(encoding="utf-8"), re.M))


def _new_operations(root: Path) -> set[str]:
    return {f"{method} {route}" for spec in (root / "web" / "packages").glob("*/openapi.json")
            for method, route in openapi_operations(spec)}


def _rust_sources(root: Path) -> list[str]:
    return [rs.read_text(encoding="utf-8", errors="replace")
            for top in ("apps", "crates") for rs in sorted((root / top).rglob("*.rs"))]


def _feature_section(root: Path, part: str, feature: str) -> str:
    path = root / "docs" / "spec" / "parts" / part
    if not path.is_file():
        return ""
    match = re.search(rf"^#### {re.escape(feature)}\b.*?(?=^#{{1,4}} |\Z)", path.read_text(encoding="utf-8"), re.M | re.S)
    return match.group(0) if match else ""


def check_new(root: Path = ROOT, spec_removed: dict[tuple[str, str], tuple[str, str]] = SPEC_REMOVED) -> NewReport:
    index = _index(root)
    gcs_units = _units(root / "docs" / "plan" / "simi-gcs.md")
    studio_units = _units(root / "docs" / "plan" / "simi-studio.md")
    operations = _new_operations(root)
    sources: list[str] | None = None
    rows, problems = 0, []
    for tsv in sorted((root / "parity" / "feature_map").glob("*.tsv")):
        for lineno, line in enumerate(tsv.read_text(encoding="utf-8").splitlines(), 1):
            if not line.strip():
                continue
            rows += 1
            cells = [c.strip() for c in line.split("\t")]
            if len(cells) != NEW_CELLS or not cells[3] or not cells[4]:
                problems.append({"code": "blank", "file": tsv.name, "line": lineno})
                continue
            feature, old_method, old_path, new_operation, pr = cells
            product, kind = index.get(feature, ("", ""))
            retired, studio = new_operation == RETIRED, new_operation == STUDIO
            removed = spec_removed.get((feature, f"{old_method.upper()} {old_path}"))
            if retired and kind != RETIRED and removed and product != "Studio":
                part, phrase = removed
                if phrase not in _feature_section(root, part, feature):
                    problems.append({"code": "spec_removed_unconfirmed", "feature": feature,
                                     "op": f"{old_method.upper()} {old_path}"})
            elif retired != (kind == RETIRED) or studio != (product == "Studio"):
                problems.append({"code": "kind_mismatch", "feature": feature})
            if not (retired or studio):
                method, _, route = new_operation.partition(" ")
                if method == HOOK and route:
                    if sources is None:
                        sources = _rust_sources(root)
                    known = any(route in text for text in sources)
                else:
                    known = new_operation in operations
                if not known:
                    problems.append({"code": "unknown_new_operation", "feature": feature, "op": new_operation})
            units = studio_units if studio else gcs_units
            if not (pr in units or (retired and pr == RETIRED)):
                problems.append({"code": "unknown_pr", "feature": feature, "pr": pr})
    return NewReport(rows, problems)


def main_new() -> int:
    report = check_new()
    print(f"rows {report.rows}")
    print(f"problems {len(report.problems)}")
    for problem in report.problems:
        print("  " + json.dumps(problem, ensure_ascii=False))
    return 1 if report.problems else 0


def main() -> int:
    sys.stdout.reconfigure(encoding="utf-8")
    if sys.argv[1:] == ["--new"]:
        return main_new()
    expected = openapi_operations(Path(sys.argv[1]))
    owners = mapped_operations()
    features = spec_feature_ids()

    missing = sorted(expected - owners.keys())
    duplicated = sorted((op, ids) for op, ids in owners.items() if len(ids) > 1)
    unknown = sorted(op for op in owners if op not in expected and op[0] not in EXTRA_METHODS)
    undefined = sorted({fid for ids in owners.values() for fid in ids} - features)

    for title, rows in [
        ("기능에 대응되지 않은 연산", missing),
        ("기능 둘 이상에 대응된 연산", duplicated),
        ("openapi.json에 없는 연산", unknown),
        ("명세에 없는 기능ID", undefined),
    ]:
        print(f"{title}: {len(rows)}")
        for row in rows:
            print(f"  {row}")

    covered = len(expected & owners.keys())
    print(f"대응된 연산 {covered}/{len(expected)}, 명세 기능 {len(features)}개")
    return 1 if missing or duplicated or unknown or undefined else 0


if __name__ == "__main__":
    sys.exit(main())
