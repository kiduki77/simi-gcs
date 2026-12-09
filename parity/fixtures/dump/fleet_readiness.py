"""Dump the old backend's fleet readiness and team membership listing.

Each case is a registry, the vehicles the GCS hears, and teams, all from a seeded RNG. Two old functions answer it:
- `ReadinessProbe.fleet_readiness` over a stub container: which vehicles it lists, in what order, and each one's
  status with the ids of its failed and unjudged checks.
- `VehicleTeamService.list_teams` over stub stores: the sysids each team lists.

A heard vehicle is in one of four conditions, set through the facts the old checks read:
- `ready`: live link, fresh heartbeat, reachable agent, configuration `in_sync`.
- `unknown`: as `ready`, but configuration `pending`, which the old code cannot judge.
- `failed`: as `ready`, but configuration `drifted`.
- `offline`: link down and the last sample older than the stale limit.
A registered vehicle that is not heard has no telemetry state. Team members may name vehicles that are not registered,
as rows of deleted vehicles did.

Usage: python parity/fixtures/dump/fleet_readiness.py [--out DIR]
"""

from __future__ import annotations

import argparse
import asyncio
import random
import sys
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from uuid import UUID

from common import FIXTURES_DIR, source_of, use_old_backend, write_fixture

SEED = 1010
NOW = 1000.0
CONDITIONS = ("ready", "unknown", "failed", "offline")
SYSIDS = range(1, 11)
CASES = 80


def vehicle_uuid(sysid: int) -> UUID:
    return UUID(int=sysid)


def team_uuid(index: int) -> UUID:
    return UUID(int=0x1000 + index)


def random_case(rng: random.Random) -> dict[str, Any]:
    registered = sorted(rng.sample(SYSIDS, rng.randint(0, 8)))
    heard = {}
    for sysid in SYSIDS:
        roll = rng.random()
        if sysid in registered and roll < 0.8 or sysid not in registered and roll < 0.3:
            heard[sysid] = rng.choice(CONDITIONS)
    free = list(SYSIDS)
    rng.shuffle(free)
    teams = []
    for index in range(rng.randint(0, 3)):
        members = sorted(free[: rng.randint(0, 4)])
        free = free[len(members) :]
        teams.append({"id": str(team_uuid(index)), "name": f"team-{chr(ord('a') + index)}", "members": members})
    return {"registered": registered, "heard": {str(sysid): heard[sysid] for sysid in sorted(heard)}, "teams": teams}


class Agent:
    async def preview(self, _request: Any) -> Any:
        from backend.platform.result import Ok

        return Ok(SimpleNamespace(agent_version="1.0.0"))


class Companions:
    def __init__(self, heard: dict[int, str]) -> None:
        self._heard = heard
        self.identity_alerts = None

    def device(self, _sysid: int) -> None:
        return None

    def has(self, sysid: int) -> bool:
        return sysid in self._heard

    def get(self, sysid: int) -> Agent | None:
        return Agent() if sysid in self._heard else None


class ConfigPush:
    def __init__(self, heard: dict[int, str]) -> None:
        self._heard = heard

    async def recorded_status(self, sysid: int) -> str | None:
        condition = self._heard.get(sysid)
        return {"unknown": "pending", "failed": "drifted"}.get(condition, "in_sync") if condition else None


def state_of(sysid: int, condition: str, state_type: Any) -> Any:
    online = condition != "offline"
    return state_type(
        vehicle_id=sysid,
        last_update_mono=NOW if online else NOW - 60.0,
        link_connected=online,
        link_name="udp",
    )


def container(heard: dict[int, str], state_type: Any) -> Any:
    states = {sysid: state_of(sysid, condition, state_type) for sysid, condition in heard.items()}
    return SimpleNamespace(
        discovery=None,
        companion_agents=Companions(heard),
        telemetry=SimpleNamespace(get=states.get),
        effective=SimpleNamespace(rtk_required=False),
        storage=True,
        signed_links=SimpleNamespace(readiness=lambda _sysid: None),
        config_push=ConfigPush(heard),
    )


class TeamStore:
    def __init__(self, teams: list[Any]) -> None:
        self._teams = teams

    async def list_teams(self) -> Any:
        from backend.platform.result import Ok

        return Ok(self._teams)


class RegistryStore:
    def __init__(self, registered: list[int]) -> None:
        self._registered = registered

    async def list_vehicles(self) -> Any:
        from backend.platform.result import Ok

        return Ok([SimpleNamespace(asset_id=vehicle_uuid(sysid), sysid=sysid) for sysid in self._registered])


def run(case: dict[str, Any]) -> dict[str, Any]:
    from backend.api.vehicle_readiness import ReadinessProbe, RegistrySnapshot, SiteProfileSnapshot, VideoFacts
    from backend.fleet.vehicle_teams import VehicleTeamService
    from backend.fleet.vehicle_teams.vehicle_team import VehicleTeam
    from backend.telemetry import VehicleState

    heard = {int(sysid): condition for sysid, condition in case["heard"].items()}
    registry = RegistrySnapshot(
        "database",
        {sysid: SimpleNamespace(name=f"v{sysid}", site_profile_id=None) for sysid in case["registered"]},
    )
    probe = ReadinessProbe(container(heard, VehicleState), clock=lambda: NOW)
    listed = asyncio.run(
        probe.fleet_readiness(registry=registry, sites=SiteProfileSnapshot("database", {}), video=VideoFacts(False))
    )
    vehicles = [
        {
            "sysid": row["sysid"],
            "status": row["status"],
            "failed": [check["id"] for check in row["checks"] if check["ok"] is False],
            "unknown": [check["id"] for check in row["checks"] if check["ok"] is None],
        }
        for row in listed
    ]
    teams = [
        VehicleTeam(
            team_id=UUID(team["id"]),
            name=team["name"],
            color="blue",
            member_vehicle_ids=tuple(vehicle_uuid(sysid) for sysid in team["members"]),
        )
        for team in case["teams"]
    ]
    service = VehicleTeamService(TeamStore(teams), RegistryStore(case["registered"]))
    result = asyncio.run(service.list_teams())
    team_members = {str(team.team_id): sysids for team, sysids in result.value}
    return {**case, "vehicles": vehicles, "team_members": team_members}


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "fleet")
    args = parser.parse_args()
    commit = use_old_backend()

    from backend.api.vehicle_readiness import ReadinessProbe
    from backend.fleet.vehicle_teams import VehicleTeamService

    rng = random.Random(SEED)
    fixed = [
        {"registered": [], "heard": {"4": "ready"}, "teams": []},
        {"registered": [1, 2, 3], "heard": {}, "teams": [{"id": str(team_uuid(0)), "name": "team-a", "members": [1, 2]}]},
        {"registered": [1, 2, 3, 4], "heard": {"1": "ready", "2": "unknown", "3": "failed", "4": "offline"}, "teams": []},
    ]
    cases = [run(case) for case in [*fixed, *(random_case(rng) for _ in range(CASES))]]
    header = {
        "source": [source_of(ReadinessProbe.fleet_readiness), source_of(VehicleTeamService.list_teams)],
        "commit": commit,
        "tolerance": {"discrete": "exact"},
        "generated_by": {"script": "parity/fixtures/dump/fleet_readiness.py", "seed": SEED, "packages": {}},
    }
    write_fixture(args.out / "fleet_readiness.json", header, cases)
    print(f"wrote {len(cases)} cases to {args.out / 'fleet_readiness.json'}", file=sys.stderr)


if __name__ == "__main__":
    main()
