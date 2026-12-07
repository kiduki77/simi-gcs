"""Dump floats with the bytes the drone's canonical JSON gives them (Python repr through json.dumps).

Needs only the standard library: the drone's rule is json.dumps itself (dxsky_common/canonical_json.py).

Usage: python parity/fixtures/dump/float_repr.py [--out DIR]
"""

from __future__ import annotations

import argparse
import json
import math
import random
import struct
import sys
from pathlib import Path
from typing import Any

from common import FIXTURES_DIR, write_fixture

SEED = 8785
COUNT = 2000

EDGES = (
    0.0,
    -0.0,
    1.0,
    -1.0,
    0.1,
    0.2,
    0.3,
    0.1 + 0.2,
    1 / 3,
    2 / 3,
    0.5,
    4.35,
    100.0,
    123.456,
    math.pi,
    math.e,
    1e15,
    9999999999999998.0,
    1e16,
    1.5e16,
    1e17,
    123456789012345680.0,
    1e21,
    1e22,
    1e23,
    1e100,
    1e308,
    0.001,
    1e-4,
    0.00012345,
    1e-5,
    0.000012345,
    1e-6,
    1e-7,
    1e-100,
    5e-324,
    -5e-324,
    1e-323,
    5e-310,
    2.2250738585072009e-308,  # largest subnormal
    2.2250738585072014e-308,  # smallest normal
    sys.float_info.max,
    -sys.float_info.max,
    float(2**53 - 1),
    float(2**53),
    float(2**53 + 2),
    float(2**63),
    float(2**64),
    9.007199254740993e15,
    127.5,
    38.0,
    37.5665,
    -90.0,
    180.0,
)


def _bits(value: float) -> int:
    return struct.unpack("<Q", struct.pack("<d", value))[0]


def _from_bits(bits: int) -> float:
    return struct.unpack("<d", struct.pack("<Q", bits))[0]


def _decade_neighbours() -> list[float]:
    """Every finite power of ten and both neighbours, where repr switches between fixed and exponent form."""
    out = []
    for exponent in range(-323, 309):
        value = float(f"1e{exponent}")
        out += [math.nextafter(value, 0.0), value, math.nextafter(value, math.inf)]
    return out


def _random(rng: random.Random) -> float:
    pick = rng.randrange(6)
    if pick == 0:
        while True:
            value = _from_bits(rng.getrandbits(64))
            if math.isfinite(value):
                return value
    if pick == 1:
        return _from_bits(rng.getrandbits(52)) * rng.choice((1.0, -1.0))
    if pick == 2:
        return round(rng.uniform(-1000.0, 1000.0), rng.randint(0, 12))
    if pick == 3:
        return round(rng.uniform(33.0, 38.7), 9) if rng.random() < 0.5 else round(rng.uniform(124.5, 131.9), 9)
    if pick == 4:
        return float(rng.randint(-(2**60), 2**60))
    return rng.uniform(0.0, 1.0) * 10.0 ** rng.randint(-30, 30)


def floats() -> list[float]:
    """COUNT distinct floats (by bit pattern): edge cases, decade neighbours, then seeded random values."""
    rng = random.Random(SEED)
    seen: set[int] = set()
    out: list[float] = []

    def add(value: float) -> None:
        bits = _bits(value)
        if math.isfinite(value) and bits not in seen and len(out) < COUNT:
            seen.add(bits)
            out.append(value)

    for value in EDGES:
        add(value)
    decades = _decade_neighbours()
    for value in rng.sample(decades, 600):
        add(value)
    while len(out) < COUNT:
        add(_random(rng))
    return out


def canonical(value: Any) -> str:
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False, allow_nan=False)


def cases() -> list[dict[str, Any]]:
    return [{"bits": f"{_bits(value):016x}", "repr": canonical(value)} for value in floats()]


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "wire")
    args = parser.parse_args()
    if sys.float_info.mant_dig != 53 or sys.float_repr_style != "short":
        raise SystemExit("needs IEEE 754 binary64 floats with the short repr")
    header = {
        "source": ["json.dumps"],
        "commit": None,
        "tolerance": "exact",
        "generated_by": {
            "rule": "json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=False, allow_nan=False)",
            "script": "parity/fixtures/dump/float_repr.py",
            "seed": SEED,
        },
    }
    write_fixture(args.out / "float_repr.json", header, cases())


if __name__ == "__main__":
    main()
