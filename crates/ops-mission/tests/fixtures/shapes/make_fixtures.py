"""Writes the boundary import fixtures and the CRS vectors from one set of WGS84 shapes.

pyproj is the reference: every projected coordinate in a fixture and every vector comes from it.
Run from anywhere with `python make_fixtures.py`; it needs `pyproj` and nothing else.
"""

import io
import json
import struct
import zipfile
from pathlib import Path

from pyproj import Transformer

HERE = Path(__file__).resolve().parent
GEO_VECTORS = HERE.parents[3] / "simi-geo" / "tests" / "fixtures" / "crs_pyproj.json"

# Clockwise in a north-up plane, the outer ring order a shapefile requires.
SHAPES = [
    {
        "name": "구역 A",
        "kind": "polygon",
        "points": [(127.3800, 36.3500), (127.3800, 36.3520), (127.3830, 36.3520), (127.3830, 36.3500)],
    },
    {
        "name": "선 1",
        "kind": "polyline",
        "points": [(127.3790, 36.3490), (127.3812, 36.3531), (127.3845, 36.3544)],
    },
    {"name": "점 1", "kind": "point", "points": [(127.3815, 36.3510)]},
]
KML_Z_M = 12.5


def to(epsg):
    return Transformer.from_crs("EPSG:4326", f"EPSG:{epsg}", always_xy=True)


def back(epsg):
    return Transformer.from_crs(f"EPSG:{epsg}", "EPSG:4326", always_xy=True)


def entry(name):
    """A zip entry with a fixed date, so the fixtures are byte-identical on every run."""
    info = zipfile.ZipInfo(name, date_time=(2026, 1, 1, 0, 0, 0))
    info.compress_type = zipfile.ZIP_DEFLATED
    return info


def closed(points):
    return points + points[:1]


def kml():
    placemarks = []
    for shape in SHAPES:
        coords = " ".join(f"{lon!r},{lat!r},{KML_Z_M}" for lon, lat in (
            closed(shape["points"]) if shape["kind"] == "polygon" else shape["points"]))
        geometry = {
            "polygon": f"<Polygon><outerBoundaryIs><LinearRing><coordinates>{coords}</coordinates>"
                       "</LinearRing></outerBoundaryIs></Polygon>",
            "polyline": f"<LineString><coordinates>{coords}</coordinates></LineString>",
            "point": f"<Point><coordinates>{coords}</coordinates></Point>",
        }[shape["kind"]]
        placemarks.append(
            f"<Placemark><name>{shape['name']}</name><ExtendedData>"
            f"<Data name=\"kind\"><value>{shape['kind']}</value></Data></ExtendedData>"
            f"{geometry}</Placemark>")
    return ("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"
            "<kml xmlns=\"http://www.opengis.net/kml/2.2\"><Document><Folder><name>사업 구역</name>"
            + "".join(placemarks) + "</Folder></Document></kml>\n")


def geojson():
    def geometry(shape):
        coords = [list(p) for p in shape["points"]]
        if shape["kind"] == "polygon":
            return {"type": "Polygon", "coordinates": [coords + coords[:1]]}
        if shape["kind"] == "polyline":
            return {"type": "LineString", "coordinates": coords}
        return {"type": "Point", "coordinates": coords[0]}

    return json.dumps({
        "type": "FeatureCollection",
        "features": [
            {"type": "Feature", "properties": {"name": s["name"], "kind": s["kind"]},
             "geometry": geometry(s)}
            for s in SHAPES
        ],
    }, ensure_ascii=False, indent=1) + "\n"


def dbf(records):
    """dBASE III with two character fields, name and kind."""
    fields = [("NAME", 40), ("KIND", 16)]
    header_len = 32 + 32 * len(fields) + 1
    record_len = 1 + sum(size for _, size in fields)
    out = struct.pack("<BBBBIHH20x", 3, 126, 12, 9, len(records), header_len, record_len)
    for name, size in fields:
        out += struct.pack("<11sc4xB15x", name.encode(), b"C", size)
    out += b"\r"
    for record in records:
        out += b" "
        for (_, size), value in zip(fields, record):
            raw = value.encode("utf-8")
            assert len(raw) <= size
            out += raw.ljust(size, b" ")
    return out + b"\x1a"


SHP_TYPE = {"polygon": 5, "polyline": 3, "point": 1}


def shp(kind, rows):
    """A .shp and .shx with one shape type; rows are lists of projected (x, y)."""
    shape_type = SHP_TYPE[kind]
    contents = []
    for points in rows:
        if kind == "point":
            contents.append(struct.pack("<idd", shape_type, *points[0]))
            continue
        ring = closed(points) if kind == "polygon" else points
        xs = [p[0] for p in ring]
        ys = [p[1] for p in ring]
        body = struct.pack("<i4dii", shape_type, min(xs), min(ys), max(xs), max(ys), 1, len(ring))
        body += struct.pack("<i", 0)
        for x, y in ring:
            body += struct.pack("<dd", x, y)
        contents.append(body)
    all_points = [p for points in rows for p in points]
    bbox = (min(p[0] for p in all_points), min(p[1] for p in all_points),
            max(p[0] for p in all_points), max(p[1] for p in all_points))
    records = b""
    index = b""
    offset = 50
    for number, content in enumerate(contents, start=1):
        words = len(content) // 2
        records += struct.pack(">ii", number, words) + content
        index += struct.pack(">ii", offset, words)
        offset += 4 + words

    def header(length_words):
        return (struct.pack(">i5ii", 9994, 0, 0, 0, 0, 0, length_words)
                + struct.pack("<ii4d4d", 1000, shape_type, *bbox, 0, 0, 0, 0))

    shp_bytes = header(50 + len(records) // 2) + records
    shx_bytes = header(50 + len(index) // 2) + index
    return shp_bytes, shx_bytes


# ArcGIS writes the Korea 2000 belts this way, with no AUTHORITY node.
PRJ_5186 = (
    'PROJCS["Korea_2000_Korea_Central_Belt_2010",GEOGCS["GCS_Korea_2000",'
    'DATUM["D_Korea_2000",SPHEROID["GRS_1980",6378137.0,298.257222101]],'
    'PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]],'
    'PROJECTION["Transverse_Mercator"],PARAMETER["False_Easting",200000.0],'
    'PARAMETER["False_Northing",600000.0],PARAMETER["Central_Meridian",127.0],'
    'PARAMETER["Scale_Factor",1.0],PARAMETER["Latitude_Of_Origin",38.0],UNIT["Meter",1.0]]'
)


def shp_zip(epsg, prj):
    forward = to(epsg)
    buffer = io.BytesIO()
    projected = {}
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        for layer, kind in (("areas", "polygon"), ("lines", "polyline"), ("points", "point")):
            shapes = [s for s in SHAPES if s["kind"] == kind]
            rows = [[forward.transform(lon, lat) for lon, lat in s["points"]] for s in shapes]
            projected[kind] = rows
            shp_bytes, shx_bytes = shp(kind, rows)
            archive.writestr(entry(f"layers/{layer}.shp"), shp_bytes)
            archive.writestr(entry(f"layers/{layer}.shx"), shx_bytes)
            archive.writestr(entry(f"layers/{layer}.dbf"), dbf([(s["name"], s["kind"]) for s in shapes]))
            archive.writestr(entry(f"layers/{layer}.prj"), prj)
            archive.writestr(entry(f"layers/{layer}.cpg"), "UTF-8")
    inverse = back(epsg)
    pyproj_wgs84 = [
        [[lat, lon] for lon, lat in (inverse.transform(x, y) for x, y in row)]
        for kind in ("polygon", "polyline", "point") for row in projected[kind]
    ]
    return buffer.getvalue(), pyproj_wgs84


def dxf(epsg):
    forward = to(epsg)
    lines = ["0", "SECTION", "2", "HEADER", "9", "$ACADVER", "1", "AC1018", "0", "ENDSEC",
             "0", "SECTION", "2", "ENTITIES"]
    for shape in SHAPES:
        projected = [forward.transform(lon, lat) for lon, lat in shape["points"]]
        if shape["kind"] == "point":
            x, y = projected[0]
            lines += ["0", "POINT", "8", shape["name"], "10", repr(x), "20", repr(y), "30", "0.0"]
            continue
        lines += ["0", "LWPOLYLINE", "8", shape["name"], "90", str(len(projected)),
                  "70", "1" if shape["kind"] == "polygon" else "0"]
        for x, y in projected:
            lines += ["10", repr(x), "20", repr(y)]
    lines += ["0", "ENDSEC", "0", "EOF"]
    return "\n".join(lines) + "\n"


def kmz(doc):
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        archive.writestr(entry("doc.kml"), doc)
    return buffer.getvalue()


# Points inside each CRS's area of use, as lon/lat.
VECTOR_POINTS = {
    5179: [(124.6, 37.9), (126.978, 37.5665), (129.4, 35.5), (131.87, 37.24), (126.5, 33.25)],
    5185: [(124.6, 37.7), (125.0, 38.0), (125.9, 37.2)],
    5186: [(126.0, 34.8), (127.0, 38.0), (127.38, 36.35), (128.0, 37.9)],
    5187: [(128.1, 35.2), (129.0, 38.0), (129.6, 36.0)],
    5188: [(130.5, 37.5), (130.87, 37.5), (131.0, 38.0)],
}


def vectors():
    out = {}
    for epsg, points in VECTOR_POINTS.items():
        forward = to(epsg)
        out[str(epsg)] = [
            {"lon": lon, "lat": lat, "x": x, "y": y}
            for (lon, lat), (x, y) in ((p, forward.transform(*p)) for p in points)
        ]
    return out


def main():
    doc = kml()
    (HERE / "shapes.kml").write_text(doc, encoding="utf-8", newline="\n")
    (HERE / "shapes.kmz").write_bytes(kmz(doc))
    (HERE / "shapes.geojson").write_text(geojson(), encoding="utf-8", newline="\n")
    shp_bytes, shp_pyproj = shp_zip(5186, PRJ_5186)
    (HERE / "shapes_5186.zip").write_bytes(shp_bytes)
    (HERE / "shapes_5179.dxf").write_text(dxf(5179), encoding="utf-8", newline="\n")
    expected = {
        "shapes": [
            {"name": s["name"], "kind": s["kind"], "points": [[lat, lon] for lon, lat in s["points"]]}
            for s in SHAPES
        ],
        "dropped_z": {"shapes.kml": True, "shapes.kmz": True, "shapes.geojson": False,
                      "shapes_5186.zip": False, "shapes_5179.dxf": False},
        "crs": {"shapes.kml": 4326, "shapes.kmz": 4326, "shapes.geojson": 4326,
                "shapes_5186.zip": 5186, "shapes_5179.dxf": 5179},
        "shp_5186_pyproj": shp_pyproj,
    }
    (HERE / "expected.json").write_text(
        json.dumps(expected, ensure_ascii=False, indent=1) + "\n", encoding="utf-8", newline="\n")
    GEO_VECTORS.parent.mkdir(parents=True, exist_ok=True)
    GEO_VECTORS.write_text(json.dumps(vectors(), indent=1) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
