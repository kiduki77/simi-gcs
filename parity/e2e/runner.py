"""Run SITL scenarios under pytest and write JUnit XML.

    python parity/e2e/runner.py                     # every scenario
    python parity/e2e/runner.py harness_smoke --junit out/junit.xml

A scenario is one file in parity/e2e/scenarios/. Exit code is 0 only when every
collected test passed. A skip, xfail or xpass counts as a failure, because a
scenario that did not run proved nothing. SIMI_SITL_STACKS picks stacks.
"""

from __future__ import annotations

import argparse
import sys
import tempfile
from pathlib import Path

import pytest

E2E = Path(__file__).resolve().parent
REPO = E2E.parents[1]
SCENARIOS = E2E / "scenarios"


class NotRunCounter:
    """pytest plugin that records every test that skipped, xfailed or xpassed."""

    def __init__(self) -> None:
        self.not_run: list[str] = []
        self.deselected: list[str] = []

    def pytest_deselected(self, items: list[pytest.Item]) -> None:
        for item in items:
            callspec = getattr(item, "callspec", None)
            stack = callspec.params.get("name") if callspec else None
            self.deselected.append(f"{item.nodeid} (stack {stack})" if stack else item.nodeid)

    def pytest_collectreport(self, report: pytest.CollectReport) -> None:
        if report.skipped:
            self.not_run.append(f"{report.nodeid}: skipped at collection: {_reason(report)}")

    def pytest_runtest_logreport(self, report: pytest.TestReport) -> None:
        if hasattr(report, "wasxfail"):
            if report.skipped or report.when == "call":
                self.not_run.append(f"{report.nodeid}: xfail marker ({report.wasxfail or 'no reason'})")
        elif report.skipped:
            self.not_run.append(f"{report.nodeid}: skipped: {_reason(report)}")


def _reason(report: pytest.CollectReport | pytest.TestReport) -> str:
    longrepr = report.longrepr
    return longrepr[2] if isinstance(longrepr, tuple) else str(longrepr)


def scenario_paths(names: list[str]) -> list[Path]:
    if not names:
        return sorted(p for p in SCENARIOS.glob("*.py") if p.name != "conftest.py" and not p.name.startswith("_"))
    paths = []
    for name in names:
        path = Path(name) if name.endswith(".py") else SCENARIOS / f"{name}.py"
        if not path.is_file():
            raise SystemExit(f"error: no scenario {name!r} ({path})")
        paths.append(path.resolve())
    return paths


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="parity/e2e/runner.py", description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("scenarios", nargs="*", help="scenario names or .py paths (default: all)")
    parser.add_argument("--junit", type=Path, default=Path(tempfile.gettempdir()) / "simi-sitl-e2e" / "junit.xml")
    args, passthrough = parser.parse_known_args(argv)

    if str(REPO) not in sys.path:
        sys.path.insert(0, str(REPO))
    args.junit.parent.mkdir(parents=True, exist_ok=True)
    counter = NotRunCounter()
    code = pytest.main(
        [*map(str, scenario_paths(args.scenarios)), f"--junitxml={args.junit}", "--rootdir", str(E2E),
         "-p", "no:cacheprovider", "-o", "junit_family=xunit2", "-rA", *passthrough],
        plugins=[counter],
    )
    print(f"JUnit XML: {args.junit}")
    if counter.deselected:
        print("Deselected, did not run (SIMI_SITL_STACKS does not select their stack):")
        for line in counter.deselected:
            print(f"  {line}")
    if counter.not_run:
        print("Not run, counted as failure:")
        for line in counter.not_run:
            print(f"  {line}")
    return 0 if code == pytest.ExitCode.OK and not counter.not_run else 1


if __name__ == "__main__":
    sys.exit(main())
