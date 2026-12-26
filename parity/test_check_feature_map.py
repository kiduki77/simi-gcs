"""`check_feature_map.py --new`: every old operation names its new operation and the plan unit that built it.

The real map must hold no problem. Small fixture repos show each problem code on its own rows, and
the rows around them, which are all valid, must add no problem of their own.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

from check_feature_map import FEATURE_MAP, ROOT, check_new, mapped_operations

SCRIPT = ROOT / "parity" / "check_feature_map.py"
REAL_ROWS = 350

INDEX = """# 기능 색인

| ID | 기능 | 제품 | 사용자 | 구분 | 우선순위 |
| --- | --- | --- | --- | --- | --- |
| OPS-01 | 기체 상태 스트림 | GCS | 운용자 | 개선 | P0 |
| OPS-02 | 기체 상태 조회 | GCS | 운용자 | 신규 | P0 |
| OPS-09 | 옛 화면 | GCS | 운용자 | 폐기 | P2 |
| STU-01 | 부품 종류 | Studio | 엔지니어 | 신규 | P0 |
"""
PARTS = "".join(f"#### {fid} 기능\n\n본문.\n\n" for fid in ("OPS-01", "OPS-02", "OPS-09", "STU-01"))
GCS_PLAN = """# Simi GCS 계획

#### G2-13 기체 상태

### G2-15 단위가 아닌 제목

#### G2-14 백업
"""
STUDIO_PLAN = """# Simi Studio 계획

#### S1-02 부품
"""
OPENAPI = {
    "api-ops": {"/api/ops/v1/vehicles": {"get": {}}, "/api/gcs/v1/stream": {"get": {}}},
    "api-platform": {"/api/platform/v1/backups": {"get": {}, "post": {}}},
}
SOURCES = {
    "crates/ops-hooks/src/lib.rs": 'pub const ARDUPILOT: &str = "/hooks/v1/ardupilot";\n',
    "apps/simi-gcs/src/main.rs": "fn main() {}\n",
    "crates/ops-hooks/README.md": "`/hooks/v1/docs-only` is described here only.\n",
    "xtask/src/main.rs": 'const ELSEWHERE: &str = "/hooks/v1/elsewhere";\n',
}
VALID_OPS = [
    "OPS-01\tWS\t/api/v1/vehicles/stream\tGET /api/gcs/v1/stream\tG2-13",
    "OPS-02\tGET\t/api/v1/vehicles\tGET /api/ops/v1/vehicles\tG2-13",
    "OPS-02\tPOST\t/api/v1/backups\tPOST /api/platform/v1/backups\tG2-14",
    "OPS-02\tHOOK\t/hooks/ardupilot\tHOOK /hooks/v1/ardupilot\tG2-14",
    "OPS-09\tGET\t/api/v1/old-screen\t폐기\t폐기",
    "",
]
VALID_STU = ["STU-01\tGET\t/api/v1/part-kinds\tstudio\tS1-02"]


def _repo(tmp_path: Path, ops: list[str], stu: list[str] = ()) -> Path:
    files = {
        "docs/spec/index.md": INDEX,
        "docs/spec/parts/ops.md": PARTS,
        "docs/plan/simi-gcs.md": GCS_PLAN,
        "docs/plan/simi-studio.md": STUDIO_PLAN,
        "parity/feature_map/ops.tsv": "\n".join([*VALID_OPS, *ops]) + "\n",
        "parity/feature_map/stu.tsv": "\n".join([*VALID_STU, *stu]) + "\n",
        **{f"web/packages/{name}/openapi.json": json.dumps({"openapi": "3.1.0", "paths": paths})
           for name, paths in OPENAPI.items()},
        **SOURCES,
    }
    for relative, text in files.items():
        path = tmp_path / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8", newline="\n")
    return tmp_path


def _problems(root: Path) -> list[str]:
    return sorted(json.dumps(problem, ensure_ascii=False, sort_keys=True) for problem in check_new(root).problems)


def _expected(*problems: dict) -> list[str]:
    return sorted(json.dumps(problem, ensure_ascii=False, sort_keys=True) for problem in problems)


def test_real_map_has_no_blank():
    proc = subprocess.run([sys.executable, str(SCRIPT), "--new"], capture_output=True, encoding="utf-8",
                          errors="replace", cwd=ROOT, check=False)
    assert proc.returncode == 0, proc.stdout + proc.stderr
    assert "problems 0" in proc.stdout.splitlines(), proc.stdout
    report = check_new(ROOT)
    assert report.problems == [], report.problems
    assert report.rows == REAL_ROWS, report.rows


def test_blank_cells_fail(tmp_path):
    root = _repo(tmp_path, [
        "OPS-02\tGET\t/api/v1/four-cells\tGET /api/ops/v1/vehicles",
        "OPS-02\tGET\t/api/v1/six-cells\tGET /api/ops/v1/vehicles\tG2-13\textra",
        "OPS-02\tGET\t/api/v1/no-new-operation\t\tG2-13",
        "OPS-02\tGET\t/api/v1/no-pr\tGET /api/ops/v1/vehicles\t",
        "OPS-02\tGET\t/api/v1/spaces\t   \tG2-13",
    ])
    assert _problems(root) == _expected(*({"code": "blank", "file": "ops.tsv", "line": line} for line in range(7, 12)))


def test_new_operation_must_exist(tmp_path):
    root = _repo(tmp_path, [
        "OPS-02\tGET\t/api/v1/other-method\tPOST /api/ops/v1/vehicles\tG2-13",
        "OPS-02\tGET\t/api/v1/other-path\tGET /api/ops/v1/nowhere\tG2-13",
        "OPS-02\tGET\t/api/v1/no-path\tGET\tG2-13",
        "OPS-02\tHOOK\t/hooks/nowhere\tHOOK /hooks/v1/nowhere\tG2-14",
        "OPS-02\tHOOK\t/hooks/docs-only\tHOOK /hooks/v1/docs-only\tG2-14",
        "OPS-02\tHOOK\t/hooks/elsewhere\tHOOK /hooks/v1/elsewhere\tG2-14",
    ])
    assert _problems(root) == _expected(*({"code": "unknown_new_operation", "feature": "OPS-02", "op": op} for op in (
        "POST /api/ops/v1/vehicles",
        "GET /api/ops/v1/nowhere",
        "GET",
        "HOOK /hooks/v1/nowhere",
        "HOOK /hooks/v1/docs-only",
        "HOOK /hooks/v1/elsewhere",
    )))


def test_retired_and_studio_rows_match_the_index(tmp_path):
    root = _repo(tmp_path, [
        "OPS-01\tGET\t/api/v1/retired-but-improved\t폐기\t폐기",
        "OPS-09\tGET\t/api/v1/retired-with-operation\tGET /api/ops/v1/vehicles\tG2-13",
        "OPS-02\tGET\t/api/v1/gcs-as-studio\tstudio\tS1-02",
    ], [
        "STU-01\tPOST\t/api/v1/studio-as-gcs\tGET /api/ops/v1/vehicles\tG2-13",
    ])
    assert _problems(root) == _expected(*({"code": "kind_mismatch", "feature": feature}
                                          for feature in ("OPS-01", "OPS-09", "OPS-02", "STU-01")))


def test_pr_names_a_plan_unit(tmp_path):
    root = _repo(tmp_path, [
        "OPS-02\tGET\t/api/v1/no-heading\tGET /api/ops/v1/vehicles\tG9-99",
        "OPS-02\tGET\t/api/v1/studio-unit\tGET /api/ops/v1/vehicles\tS1-02",
        "OPS-02\tGET\t/api/v1/prefix\tGET /api/ops/v1/vehicles\tG2-1",
        "OPS-02\tGET\t/api/v1/level-three\tGET /api/ops/v1/vehicles\tG2-15",
    ], [
        "STU-01\tGET\t/api/v1/parts\tstudio\tG2-13",
    ])
    assert _problems(root) == _expected(
        {"code": "unknown_pr", "feature": "OPS-02", "pr": "G9-99"},
        {"code": "unknown_pr", "feature": "OPS-02", "pr": "S1-02"},
        {"code": "unknown_pr", "feature": "OPS-02", "pr": "G2-1"},
        {"code": "unknown_pr", "feature": "OPS-02", "pr": "G2-15"},
        {"code": "unknown_pr", "feature": "STU-01", "pr": "G2-13"},
    )


def test_old_mode_reads_wide_rows(tmp_path):
    feature_map = tmp_path / "feature_map"
    feature_map.mkdir()
    (feature_map / "ops.tsv").write_text("\n".join(VALID_OPS) + "\n", encoding="utf-8", newline="\n")
    assert mapped_operations(feature_map) == {
        ("WS", "/api/v1/vehicles/stream"): ["OPS-01"],
        ("GET", "/api/v1/vehicles"): ["OPS-02"],
        ("POST", "/api/v1/backups"): ["OPS-02"],
        ("HOOK", "/hooks/ardupilot"): ["OPS-02"],
        ("GET", "/api/v1/old-screen"): ["OPS-09"],
    }

    paths: dict[str, dict] = {}
    for (method, route) in mapped_operations(FEATURE_MAP):
        if method not in ("WS", "HOOK"):
            paths.setdefault(route, {})[method.lower()] = {}
    old_openapi = tmp_path / "old-openapi.json"
    old_openapi.write_text(json.dumps({"paths": paths}), encoding="utf-8")
    proc = subprocess.run([sys.executable, str(SCRIPT), str(old_openapi)], capture_output=True, encoding="utf-8",
                          errors="replace", cwd=ROOT, check=False)
    assert proc.returncode == 0, proc.stdout + proc.stderr
    operations = sum(len(ops) for ops in paths.values())
    assert f"대응된 연산 {operations}/{operations}," in proc.stdout, proc.stdout
