"""Extractor behavior on small synthetic trees, and the shape of the checked-in files.

None of these need the old repo, so CI runs them.
"""

import re
import textwrap

import extract
import pytest

ROUTER = "backend/api/routers/sample.py"


def situations_of(tmp_path, source, path=ROUTER):
    file = tmp_path / path
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_text(textwrap.dedent(source), encoding="utf-8")
    found, unresolved = extract.extract(tmp_path)
    return [(s.site.kind, s.site.code, s.site.status, s.area) for s in found], unresolved


def test_status_map_entries_resolve_constants_and_skip_spreads_and_non_http_tables(tmp_path):
    found, _ = situations_of(
        tmp_path,
        """
        MISSING = "unknown_thing"
        BASE_STATUS = {"base_code": 409}
        _STATUS = {**BASE_STATUS, MISSING: 404, "storage_unavailable": 503}
        _LABEL_STATUS = {"running": "Running"}
        _MAG_STATUS_NAME = {0: "NOT_STARTED"}
        """,
    )
    assert sorted(found) == [
        ("status_map", "base_code", "409", "platform"),
        ("status_map", "storage_unavailable", "503", "platform"),
        ("status_map", "unknown_thing", "404", "platform"),
    ]


def test_status_fallback_table_maps_a_status_to_its_generic_code(tmp_path):
    found, _ = situations_of(tmp_path, 'FALLBACK_STATUS = {404: "not_found", 500: "internal_error"}\n')
    assert sorted(found) == [
        ("status_map", "internal_error", "500", "platform"),
        ("status_map", "not_found", "404", "platform"),
    ]


def test_api_error_resolves_literals_constants_both_branches_and_map_lookups(tmp_path):
    found, unresolved = situations_of(
        tmp_path,
        """
        STALE = "telemetry_stale"
        _STATUS = {"part_not_found": 404}

        def handler(flag, result, code):
            api_error(422, "invalid_account")
            api_error(409, STALE)
            api_error(409 if flag else 422, "sortie_busy")
            api_error(_STATUS["part_not_found"], "part_not_found")
            api_error(COMMAND_ERR_STATUS.get(result.code, 502), "fence_verification_failed")
            api_error(503, result.error.code)
            api_error(409, code)
        """,
    )
    api = sorted(f[1:3] for f in found if f[0] == "api_error")
    assert api == [
        ("fence_verification_failed", "dyn"),
        ("invalid_account", "422"),
        ("part_not_found", "404"),
        ("sortie_busy", "409"),
        ("sortie_busy", "422"),
        ("telemetry_stale", "409"),
    ]
    assert len(unresolved) == 2


def test_http_exception_reads_string_dict_and_constant_details(tmp_path):
    found, _ = situations_of(
        tmp_path,
        """
        NEEDS_CHANGE = "password_change_required"

        def guard():
            raise HTTPException(status_code=401, detail="unauthorized")
            raise HTTPException(status_code=403, detail={"code": NEEDS_CHANGE})
            raise HTTPException(status_code=503, detail="storage_unavailable")
        """,
    )
    assert sorted(f[1:3] for f in found) == [
        ("password_change_required", "403"),
        ("storage_unavailable", "503"),
        ("unauthorized", "401"),
    ]


def test_json_response_with_an_error_body_is_a_situation(tmp_path):
    found, _ = situations_of(
        tmp_path,
        """
        def serve():
            return JSONResponse(error_body("not_found"), status_code=404)
        """,
    )
    assert found == [("json_response", "not_found", "404", "platform")]


def test_domain_error_codes_are_sites_only_when_no_http_site_names_them(tmp_path):
    found, unresolved = situations_of(
        tmp_path,
        """
        BUSY = "link_busy"

        def plan(result):
            Error("route_conflict", "두 경로가 겹친다")
            Error(BUSY, "")
            AssistantError("assistant_unreachable", "timeout", reason="timeout")
            Error("unknown_vehicle", "")
            Error(result.error.code, "passed on")
            api_error(404, "unknown_vehicle")
        """,
    )
    assert sorted(f for f in found if f[0] == "domain_error") == [
        ("domain_error", "assistant_unreachable", "dyn", "platform"),
        ("domain_error", "link_busy", "dyn", "platform"),
        ("domain_error", "route_conflict", "dyn", "platform"),
    ]
    assert ("api_error", "unknown_vehicle", "404", "platform") in found
    assert unresolved == []


def test_identical_sites_in_one_function_get_distinct_signatures(tmp_path):
    file = tmp_path / ROUTER
    file.parent.mkdir(parents=True)
    file.write_text('def f():\n    api_error(404, "gone")\n    api_error(404, "gone")\n', encoding="utf-8")
    found, _ = extract.extract(tmp_path)
    assert len({s.signature for s in found}) == 2


def test_a_path_with_no_area_mapping_is_an_error(tmp_path):
    with pytest.raises(extract.ExtractError, match="AREA_BY_PREFIX"):
        situations_of(tmp_path, 'api_error(404, "gone")\n', path="backend/elsewhere/mod.py")


def test_a_situation_without_a_name_fails_extraction(tmp_path):
    file = tmp_path / ROUTER
    file.parent.mkdir(parents=True)
    file.write_text('def f():\n    api_error(404, "gone")\n', encoding="utf-8")
    found, _ = extract.extract(tmp_path)
    with pytest.raises(extract.ExtractError, match="no name"):
        extract.render_table(found, {})


def test_proposed_names_are_unique_snake_case_and_extend_taken_names(tmp_path):
    file = tmp_path / ROUTER
    file.parent.mkdir(parents=True)
    file.write_text('def f():\n    api_error(404, "gone")\n    api_error(404, "gone")\n', encoding="utf-8")
    found, _ = extract.extract(tmp_path)
    names = extract.propose_names(found, {"sample_f_gone"})
    assert sorted(names.values()) == ["sample_f_gone_2", "sample_f_gone_3"]


def test_checked_in_table_and_names_agree():
    table = extract.read_tsv(extract.TABLE, extract.TABLE_HEADER)
    names = extract.load_names()
    ids = [row[0] for row in table]
    assert len(ids) == len(set(ids)), "situation_id must be unique"
    assert sorted(ids) == sorted(names.values()), "every situation_id in table.tsv is named in names.tsv, and the reverse"
    for situation_id, code, status, area, source in table:
        assert re.fullmatch(r"[a-z][a-z0-9_]*", situation_id)
        assert extract.CODE_SHAPE.match(code)
        assert status == extract.DYNAMIC or 100 <= int(status) <= 599
        assert area in set(extract.AREA_BY_PREFIX.values()) | set(extract.AREA_BY_MAP.values())
        assert re.fullmatch(r"backend/.+\.py:\d+", source)
