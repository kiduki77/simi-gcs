"""`--new`: `폐기` in a feature the spec keeps is allowed only for an operation the spec itself removes (A2)."""

from __future__ import annotations

from check_feature_map import check_new
from test_check_feature_map import _expected, _problems, _repo

GONE = "OPS-02\tGET\t/api/v1/gone\t폐기\t폐기"


def _table(phrase: str) -> dict[tuple[str, str], tuple[str, str]]:
    return {("OPS-02", "GET /api/v1/gone"): ("ops.md", phrase)}


def _spec_problems(root, table) -> list[str]:
    return _expected(*check_new(root, spec_removed=table).problems)


def test_spec_removed_operation_may_be_retired(tmp_path):
    root = _repo(tmp_path, [GONE])
    assert _spec_problems(root, _table("본문.")) == []


def test_retired_operation_outside_the_table_is_a_kind_mismatch(tmp_path):
    root = _repo(tmp_path, ["OPS-02\tGET\t/api/v1/not-listed\t폐기\t폐기"])
    assert _problems(root) == _expected({"code": "kind_mismatch", "feature": "OPS-02"})


def test_table_phrase_missing_from_the_spec_is_a_problem(tmp_path):
    root = _repo(tmp_path, [GONE])
    assert _spec_problems(root, _table("이 문장은 명세에 없다")) == _expected(
        {"code": "spec_removed_unconfirmed", "feature": "OPS-02", "op": "GET /api/v1/gone"})


def test_table_phrase_under_another_feature_does_not_count(tmp_path):
    root = _repo(tmp_path, [GONE])
    (root / "docs/spec/parts/ops.md").write_text(
        "#### OPS-01 기능\n\n옛 단계는 없다.\n\n#### OPS-02 기능\n\n본문.\n\n#### OPS-09 기능\n\n#### STU-01 기능\n",
        encoding="utf-8", newline="\n")
    assert _spec_problems(root, _table("옛 단계는 없다.")) == _expected(
        {"code": "spec_removed_unconfirmed", "feature": "OPS-02", "op": "GET /api/v1/gone"})
