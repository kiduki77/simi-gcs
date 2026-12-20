"""Cuts the EGM2008 geoid undulation over Korea into egm2008_kr_2_5min.bin.

The grid covers 32..40 N and 123..132 E at 2.5 arc-minute steps: 193 rows from south to north,
217 columns from west to east, each N as a little-endian i16 in centimetres. The values come from
the NGA EGM2008 2.5' grid as PROJ publishes it (us_nga_egm08_25.tif on cdn.proj.org), read at
each grid node, so no interpolation happens here.

Run with pyproj 3.7 or later and network access:
    python cut_geoid.py
"""

import struct
from pathlib import Path

import pyproj
from pyproj import Transformer

SOUTH, NORTH, WEST, EAST = 32, 40, 123, 132
STEPS_PER_DEGREE = 24


def main() -> None:
    pyproj.network.set_network_enabled(True)
    to_geoid = Transformer.from_pipeline(
        "+proj=vgridshift +grids=us_nga_egm08_25.tif +multiplier=1"
    )
    rows = (NORTH - SOUTH) * STEPS_PER_DEGREE + 1
    cols = (EAST - WEST) * STEPS_PER_DEGREE + 1
    out = bytearray()
    for row in range(rows):
        lat = SOUTH + row / STEPS_PER_DEGREE
        for col in range(cols):
            lon = WEST + col / STEPS_PER_DEGREE
            _, _, n = to_geoid.transform(lon, lat, 0.0, errcheck=True)
            out += struct.pack("<h", round(n * 100))
    Path(__file__).with_name("egm2008_kr_2_5min.bin").write_bytes(bytes(out))


if __name__ == "__main__":
    main()
