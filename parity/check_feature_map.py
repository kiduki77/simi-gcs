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
            if len(parts) != 3:
                sys.exit(f"{tsv.name}:{lineno}: 탭으로 나뉜 3칸이 아니다: {line!r}")
            feature_id, method, route = (p.strip() for p in parts)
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


def check_new(root: Path = ROOT) -> NewReport:
    raise NotImplementedError("G8-07: check_feature_map.py --new")


def main_new() -> int:
    raise NotImplementedError("G8-07: check_feature_map.py --new prints `problems <n>` and one line per problem")


def main() -> int:
    if sys.argv[1:] == ["--new"]:
        return main_new()
    sys.stdout.reconfigure(encoding="utf-8")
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
