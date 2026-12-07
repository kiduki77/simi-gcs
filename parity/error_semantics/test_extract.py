"""Extractor behavior on small synthetic trees, and the shape of the checked-in files.

Only the `needs_old_repo` test reads the old repo. CI runs the rest.
"""

import ast
import collections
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


def test_refusals_carry_their_status_and_an_approval_is_not_a_refusal(tmp_path):
    found, _ = situations_of(
        tmp_path,
        """
        def gate(flag):
            TransferRefusal(401, "ticket_rejected")
            GroupRefused(422 if flag else 404, "group_too_small", {})
            ResumeBlocked("resume_vehicle_armed")
            MediaAuthDecision(False, "session_missing")
            MediaAuthDecision(True, "ok")
        """,
    )
    assert sorted(f[1:3] for f in found) == [
        ("group_too_small", "404"),
        ("group_too_small", "422"),
        ("resume_vehicle_armed", "dyn"),
        ("session_missing", "dyn"),
        ("ticket_rejected", "401"),
    ]


def test_error_subclasses_and_refusing_functions_are_domain_sources(tmp_path):
    found, _ = situations_of(
        tmp_path,
        """
        CODES: dict[int, tuple[str, str]] = {1: ("mission_denied", "거부")}

        class LibraryError(Error):
            pass

        def path_blocker(flag):
            if flag:
                return "resume_path_conflict"
            return None

        def capture_refusal():
            return "capture_unsupported", {}

        def envelope_plaintext():
            raise ValueError("envelope_too_large")

        def decode(result):
            LibraryError("bundle_unsigned", "")
            code, reason = CODES.get(result, ("mission_rejected", ""))
            Error(code, reason)
            Error("geofence_unknown" if result else "geofence_blocked", "")
        """,
    )
    assert sorted(f[1] for f in found) == [
        "bundle_unsigned",
        "capture_unsupported",
        "envelope_too_large",
        "geofence_blocked",
        "geofence_unknown",
        "mission_denied",
        "mission_rejected",
        "resume_path_conflict",
    ]


def test_a_helper_that_forwards_its_code_parameter_makes_its_callers_sites(tmp_path):
    found, _ = situations_of(
        tmp_path,
        """
        def _error(status, code, message=""):
            return fail(Error(code, message), status)

        def _refuse(code, message):
            return Err(Error(code, message))

        def upload(flag):
            raise _error(409, "restore_busy")
            raise _error(413 if flag else 422, "bundle_too_large")
            return _refuse("deploy_in_progress", "")
        """,
    )
    assert sorted(f[:3] for f in found if f[0] == "forwarded") == [
        ("forwarded", "bundle_too_large", "413"),
        ("forwarded", "bundle_too_large", "422"),
        ("forwarded", "deploy_in_progress", "dyn"),
        ("forwarded", "restore_busy", "409"),
    ]


def test_an_http_site_hides_a_domain_code_only_in_its_own_area(tmp_path):
    for path, source in {
        "backend/api/routers/vehicle_sim.py": 'def f():\n    api_error(409, "link_busy")\n',
        "backend/fleet/link.py": 'def g():\n    Error("link_busy", "")\n',
        "backend/comms/link.py": 'def h():\n    Error("link_busy", "")\n',
    }.items():
        (tmp_path / path).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / path).write_text(source, encoding="utf-8")
    found, _ = extract.extract(tmp_path)
    assert sorted((s.site.kind, s.area) for s in found) == [("api_error", "sim"), ("domain_error", "fleet"), ("domain_error", "ops")]


def test_test_fakes_are_not_read(tmp_path):
    found, _ = situations_of(tmp_path, 'def run():\n    Error("container_logs_failed", "")\n', path="backend/fleet/adapters/fake_runtime.py")
    assert found == []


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


LITERAL, FORWARDED, CODE_TABLE = "<literal>", "<forwarded>", "<code table>"
# A code the vehicle's companion agent sends. The old server relays it and never chooses it.
AGENT_WIRE = "<agent wire>"
# The exception handler rewrites an HTTP error raised elsewhere. Its code was a site there.
RESERIALIZED = "<reserialized>"
# An f-string is a message. It never has the shape of a code.
FREE_TEXT = "<free text>"

FUNCTION = (ast.FunctionDef, ast.AsyncFunctionDef)


def names_in(node):
    return {n.id for n in ast.walk(node) if isinstance(n, ast.Name)} if node is not None else set()


def unawait(node):
    return node.value if isinstance(node, ast.Await) else node


def assigned(func, name):
    """Values bound to `name` in `func`. Unpacking `a, b = value` yields `value` for both."""
    for node in ast.walk(func):
        if isinstance(node, ast.NamedExpr) and node.target.id == name:
            yield unawait(node.value)
        if isinstance(node, ast.Assign):
            for target in node.targets:
                if name in {n.id for n in ast.walk(target) if isinstance(n, ast.Name)}:
                    yield unawait(node.value)


def annotation(func, name):
    args = func.args
    return next((a.annotation for a in (*args.posonlyargs, *args.args, *args.kwonlyargs) if a.arg == name), None)


class CodeOrigins:
    """Follows a code that is not a literal back to the refusal type or function it came from."""

    def __init__(self, trees, consts, coded, forwarders):
        self.consts, self.forwarders = consts, forwarders
        self.tables = {
            path: extract.code_tables(tree, extract.FileVisitor(path, consts, coded, {}).code_of)
            for path, tree in trees.items()
        }
        self.parent = {}
        self.returns = collections.defaultdict(set)
        self.fields = collections.defaultdict(set)
        for tree in trees.values():
            for node in ast.walk(tree):
                for child in ast.iter_child_nodes(node):
                    self.parent[child] = node
                if isinstance(node, FUNCTION):
                    self.returns[node.name] |= names_in(node.returns)
                elif isinstance(node, ast.ClassDef):
                    self.fields[node.name] |= {s.target.id for s in node.body if isinstance(s, ast.AnnAssign)} | {
                        t.attr
                        for n in ast.walk(node)
                        if isinstance(n, ast.Assign)
                        for t in n.targets
                        if isinstance(t, ast.Attribute) and ast.unparse(t.value) == "self"
                    }

    def ancestors(self, node):
        while node in self.parent:
            child, node = node, self.parent[node]
            yield child, node

    def function_of(self, node):
        return next((a.name for _, a in self.ancestors(node) if isinstance(a, FUNCTION)), "<module>")

    def origins(self, path, expr, at):
        """A pseudo-origin in <angle brackets>, or the names of refusal types and refusing functions. Empty when lost."""
        expr = unawait(expr)
        if isinstance(expr, ast.Constant) or isinstance(expr, ast.Name) and self.consts.lookup(path, expr.id):
            return {LITERAL}
        table = expr.func.value if isinstance(expr, ast.Call) and isinstance(expr.func, ast.Attribute) else None
        if isinstance(expr, ast.Subscript):
            table = expr.value
        if isinstance(table, ast.Name) and table.id in self.tables[path]:
            fallback = expr.args[1:2] if isinstance(expr, ast.Call) else []
            return {CODE_TABLE}.union(*(self.origins(path, f, at) for f in fallback))
        if isinstance(expr, ast.JoinedStr):
            return {FREE_TEXT}
        if isinstance(expr, ast.IfExp):
            return self.origins(path, expr.body, at) | self.origins(path, expr.orelse, at)
        if isinstance(expr, ast.BoolOp):
            return set().union(*(self.origins(path, v, at) for v in expr.values))
        if isinstance(expr, ast.Name):
            return self.name_origins(path, expr.id, at)
        if isinstance(expr, ast.Attribute) and isinstance(expr.value, ast.Attribute) and expr.value.attr == "error":
            return {"Error"}  # `Err.error` is an `Error`
        if isinstance(expr, ast.Attribute) and isinstance(expr.value, ast.Name):
            return {t for t in self.types_of(expr.value.id, at) if expr.attr in self.fields[t]}
        if isinstance(expr, ast.Call):
            return {extract.call_name(expr)}
        return set()

    def name_origins(self, path, name, at):
        functions = [node for _, node in self.ancestors(at) if isinstance(node, FUNCTION)]
        for func in functions:
            if name in extract.parameters(func):
                forwards = func.name in self.forwarders[path] or func.name in extract.SINK_FUNCTIONS
                return {FORWARDED} if forwards else set()
        return set().union(*(self.origins(path, value, at) for value in assigned(functions[0], name)))

    def types_of(self, name, at):
        found = set()
        for child, node in self.ancestors(at):
            if isinstance(node, ast.If) and child in node.body:
                for test in ast.walk(node.test):
                    if isinstance(test, ast.Call) and extract.call_name(test) == "isinstance" and ast.unparse(test.args[0]) == name:
                        found |= names_in(test.args[1])
            elif isinstance(node, ast.ExceptHandler) and node.name == name:
                found |= names_in(node.type)
            elif isinstance(node, ast.ClassDef) and name == "self":
                found.add(node.name)
            elif isinstance(node, FUNCTION):
                found |= names_in(annotation(node, name))
                for value in assigned(node, name):
                    if isinstance(value, ast.Call):
                        found |= self.returns[extract.call_name(value)]
                    elif isinstance(value, ast.Attribute) and value.attr == "error":
                        found.add("Error")
        return found


# Codes the tracer cannot follow, traced by hand in the old code. (file, function, code expression) -> origin.
TRACED_BY_HAND = {
    # `inputs, flights = await asyncio.gather(judgment_inputs(...), reinspection_flights(...))`
    ("backend/api/routers/sortie_capture_check.py", "get_sortie_capture_check", "inputs"): "judgment_inputs",
    ("backend/api/routers/sortie_capture_check.py", "get_sortie_capture_check", "flights"): "reinspection_flights",
    # `code, vehicles = _vehicles_blocking_reset(...)`, which unpacks `vehicles_blocking_maintenance(...)`
    ("backend/api/routers/setup_wizard.py", "reset", "code"): "vehicles_blocking_maintenance",
    # `blocking = self._armed_vehicles()`, which returns `vehicles_blocking_maintenance(...)`
    ("backend/platform/storage/database_backup_service.py", "_arming_refusal", "code"): "vehicles_blocking_maintenance",
    # `backup = self._backup_gate()`, wired to `DatabaseBackupService.retention_gate` in app.py
    ("backend/platform/storage/database_retention_service.py", "_gate", "backup"): "retention_gate",
    # `decision = await run_db(authorizer.authorize, ...)`
    ("backend/api/routers/media_server_auth.py", "authorize_media_request", "decision.reason"): "MediaAuthDecision",
    # `probe = await asyncio.to_thread(self._probe, target)`
    ("backend/platform/storage/storage_switch.py", "_apply", "probe.code"): "StorageProbe",
    # `exc` is an `AgentFailure` after `if not isinstance(exc, AgentFailure): return ...`
    ("backend/fleet/adapters/http_vehicle_config_agent.py", "_failed", "exc.code"): "AgentFailure",
    # `except ValueError as exc` around `seal(...)`, which raises `envelope_plaintext`'s refusals
    ("backend/fleet/vehicle_config_push.py", "_seal_for", "str(exc)"): "envelope_plaintext",
    # The agent's own error word, read from its HTTP answer
    ("backend/fleet/adapters/http_companion_provisioning.py", "_send_query", "error_code(response.json())"): AGENT_WIRE,
    ("backend/fleet/adapters/signed_agent_transport.py", "send_signed_json", "error_code(response.json())"): AGENT_WIRE,
    # Only an answered `AgentReply` reaches here, and its `error` is the agent's `error_code(document)`
    ("backend/fleet/ai_deployment/ai_deployment_service.py", "_after_command", "reply.error or 'agent_rejected'"): AGENT_WIRE,
    ("backend/fleet/ai_deployment/ai_deployment_service.py", "rollback", "reply.error or 'agent_rejected'"): AGENT_WIRE,
    # `error_envelope` rewrites the detail of an HTTPException raised elsewhere
    ("backend/api/errors.py", "error_envelope", "code"): RESERIALIZED,
}


@pytest.mark.needs_old_repo
def test_every_code_passed_on_to_http_comes_from_a_recognized_source():
    """A refusal type the extractor does not know would reach HTTP here through a code that is not a literal."""
    try:
        root = extract.old_gcs_path()
    except extract.ExtractError as err:
        pytest.fail(f"cannot run: {err}", pytrace=False)
    trees = extract.parse_tree(root)
    consts = extract.Constants({path: extract.module_constants(tree) for path, tree in trees.items()})
    coded = extract.coded_types(trees)
    forwarders = extract.find_forwarders(trees, coded)
    recognized = set(coded) | extract.REFUSING_FUNCTIONS | {LITERAL, FORWARDED, CODE_TABLE, AGENT_WIRE, RESERIALIZED, FREE_TEXT}
    tracer = CodeOrigins(trees, consts, coded, forwarders)
    lost, unrecognized, used_by_hand = [], [], set()
    for path, tree in trees.items():
        for call in (n for n in ast.walk(tree) if isinstance(n, ast.Call)):
            for kind, code, _ in extract.code_sinks(call, coded, forwarders[path]):
                where = f"{path}:{call.lineno} {kind} {ast.unparse(code)}"
                key = (path, tracer.function_of(call), ast.unparse(code))
                if key in TRACED_BY_HAND:
                    origins = {TRACED_BY_HAND[key]}
                    used_by_hand.add(key)
                else:
                    origins = tracer.origins(path, code, call)
                if not origins:
                    lost.append(f"{where}  key={key}")
                unrecognized += [f"{where} <- {o}" for o in sorted(origins - recognized)]
    assert not lost, "trace these codes in the old code and add them to TRACED_BY_HAND:\n" + "\n".join(lost)
    assert not unrecognized, "teach extract.py these refusal sources:\n" + "\n".join(unrecognized)
    assert used_by_hand == set(TRACED_BY_HAND), f"stale TRACED_BY_HAND entries: {set(TRACED_BY_HAND) - used_by_hand}"

