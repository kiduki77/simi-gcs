"""Writes the PyTorch reference for row P16: the 16-photo pistachio request and its raw errors.

    python reference.py --work <dir> --archive <root>

`<root>/oblique/` holds the `public_pistachio_oblique` photos (Zenodo 7271542). The request goes
to `reference/pistachio_request.json` and the errors to `reference/pistachio_errors.json`.

The pipeline is the helper's (`src/run.rs`, `src/chunks.rs`, `src/photo.rs`) with base Pi3X and
the head in PyTorch fp32 on the CPU. The region features are OpenFlyScan's own functions
(`pack_source_supported_inputs`, `augment_current_inputs`), not a port, so P16 also checks the
helper's Rust port of them.
"""

import argparse
import json
import re
import tomllib
from pathlib import Path

import numpy as np
import torch
from PIL import Image

import pi3x_model
from common import CRATE, checkout, sha256

PATCH = 14
PHOTOS = [f"DJI_{n:04d}.JPG" for n in [*range(88, 96), *range(97, 105)]]
CELL_M = 5.0
MARGIN_M = 40.0
SURFACE_RADII = (0.5, 1.0, 2.0)
MIN_SURFACE_POINTS = 3
TABLE = CRATE.parent.parent / "crates/capture-quality/predictor@1.toml"
OUT = Path(__file__).resolve().parent / "reference"
WGS84_A = 6378137.0
WGS84_F = 1 / 298.257223563


def ecef(lat, lon, h):
    e2 = WGS84_F * (2 - WGS84_F)
    lat, lon = np.radians(lat), np.radians(lon)
    n = WGS84_A / np.sqrt(1 - e2 * np.sin(lat) ** 2)
    return np.array([(n + h) * np.cos(lat) * np.cos(lon), (n + h) * np.cos(lat) * np.sin(lon),
                     (n * (1 - e2) + h) * np.sin(lat)])


class Enu:
    def __init__(self, lat, lon, h):
        a, b = np.radians(lat), np.radians(lon)
        self.rotation = np.array([[-np.sin(b), np.cos(b), 0],
                                  [-np.sin(a) * np.cos(b), -np.sin(a) * np.sin(b), np.cos(a)],
                                  [np.cos(a) * np.cos(b), np.cos(a) * np.sin(b), np.sin(a)]])
        self.origin = ecef(lat, lon, h)

    def of(self, lat, lon, h):
        return self.rotation @ (ecef(lat, lon, h) - self.origin)


def exif_position(path):
    """Latitude, longitude, the EXIF altitude and DJI's height above take-off."""
    exif = Image.open(path).getexif().get_ifd(0x8825)

    def degrees(value, ref, positive):
        d = float(value[0]) + float(value[1]) / 60 + float(value[2]) / 3600
        return d if ref == positive else -d

    head = path.read_bytes()[:1 << 18]
    relative = float(re.search(rb'RelativeAltitude="([-+\d.]+)"', head).group(1))
    return degrees(exif[2], exif[1], "N"), degrees(exif[4], exif[3], "E"), float(exif[6]), relative


def record(name, digest, lat, lon, h, seq):
    return {
        "image": {"name": name, "sha256": digest},
        "sortie": {"device_id": "3-0000000000000001", "sortie_id": "3-20221024T120000Z",
                   "generation": 1},
        "seq": seq, "trigger": {"kind": "exif_only"}, "time": None,
        "position": {"lat_deg": lat, "lon_deg": lon, "h_ellipsoid_m": h, "alt_amsl_m": h,
                     "sigma_h_m": 2.0, "sigma_v_m": 3.0, "fix": "gnss3d"},
        "attitude": None, "camera": None,
        "exposure": {"shutter_s": None, "iso": None, "aperture": None, "focus_m": None},
        "motion": {"speed_mps": None, "est_blur_px": None, "distance_m": None,
                   "distance_basis": None},
        "profile": None, "plan_point": None,
        "confidence": {"table": 1, "pose": 1.0, "time": 1.0, "image": 1.0, "overall": 1.0,
                       "reasons": []},
    }


def build_request(archive, table):
    """The photos as exif-only records, and a grid of cells over and ahead of the cameras.

    The EXIF altitude stands for the ellipsoid height of cameras and ground alike: a common
    offset only moves the run's frame."""
    images, positions, grounds = [], [], []
    for seq, name in enumerate(PHOTOS, 1):
        path = archive / "oblique" / name
        lat, lon, h, relative = exif_position(path)
        rel = f"oblique/{name}"
        images.append({"path": rel, "record": record(rel, sha256(path), lat, lon, h, seq)})
        positions.append((lat, lon))
        grounds.append(h - relative)
    lat0, lon0 = np.mean(positions, axis=0)
    dlat = CELL_M / 111_132.0
    dlon = CELL_M / (111_320.0 * np.cos(np.radians(lat0)))
    lats, lons = np.array(positions).T
    margin_lat, margin_lon = MARGIN_M / CELL_M * dlat, MARGIN_M / CELL_M * dlon
    ground = float(np.mean(grounds))
    regions = []
    for lat in np.arange(lats.min() - margin_lat, lats.max() + margin_lat, dlat):
        for lon in np.arange(lons.min() - margin_lon, lons.max() + margin_lon, dlon):
            regions.append({"id": len(regions), "at": {"lat": round(float(lat), 9),
                                                       "lon": round(float(lon), 9)},
                            "ground_h_ellipsoid_m": round(ground, 3), "size_m": CELL_M})
    return {"version": 1, "attempt": 1, "models": table["models"], "level": table["levels"][0],
            "images": images, "regions": regions}


def chunks(xy, size):
    """`src/chunks.rs`."""
    leaves = []

    def split(indices):
        if len(indices) <= size:
            leaves.append(indices)
            return
        d = np.array([xy[i] for i in indices]) - np.mean([xy[i] for i in indices], axis=0)
        angle = 0.5 * np.arctan2(2 * (d[:, 0] * d[:, 1]).sum(), (d[:, 0] ** 2).sum() - (d[:, 1] ** 2).sum())
        axis = np.array([np.cos(angle), np.sin(angle)])
        indices = sorted(indices, key=lambda i: float(np.dot(xy[i], axis)))
        half = len(indices) // 2
        split(indices[:half])
        split(indices[half:])

    split(list(range(len(xy))))
    result = []
    for core in leaves:
        mean = np.mean([xy[i] for i in core], axis=0)
        nearby = sorted(range(len(xy)), key=lambda i: np.hypot(*(np.asarray(xy[i]) - mean)))
        views = list(core)
        for i in nearby[:min(3 * size, len(xy))]:
            if len(views) >= size:
                break
            if i not in core:
                views.append(i)
        result.append((core, views))
    return result


def chunk_of(parts, xy, at):
    nearest = min(range(len(xy)), key=lambda i: np.hypot(xy[i][0] - at[0], xy[i][1] - at[1]))
    return next((c for c, (core, _) in enumerate(parts) if nearest in core), None)


def area_weights(src, dst):
    scale = src / dst
    weights = np.zeros((dst, src))
    for i in range(dst):
        start, end = i * scale, (i + 1) * scale
        for j in range(int(np.floor(start)), min(int(np.ceil(end)), src)):
            overlap = min(end, j + 1) - max(start, j)
            if overlap > 0:
                weights[i, j] = overlap / scale
    return weights


def run_size(w0, h0, long_edge):
    scale = long_edge / max(w0, h0)
    return tuple(int(np.floor(edge * scale + 0.5)) // PATCH * PATCH for edge in (w0, h0))


def load_photo(path, width, height):
    """`src/photo.rs`: area-averaged to cover the run's size, cut about the centre."""
    pixels = np.asarray(Image.open(path).convert("RGB"), np.float64)
    h0, w0 = pixels.shape[:2]
    scale = max(width / w0, height / h0)
    wr = max(int(np.floor(w0 * scale + 0.5)), width)
    hr = max(int(np.floor(h0 * scale + 0.5)), height)
    left, top = (wr - width) // 2, (hr - height) // 2
    columns = area_weights(w0, wr)[left:left + width]
    rows = area_weights(h0, hr)[top:top + height]
    tall = (rows @ pixels.reshape(h0, -1)).reshape(height, w0, 3)
    scaled = np.einsum("ywc,xw->cyx", tall, columns, optimize=True)
    return (scaled / 255.0).astype(np.float32)


def umeyama(source, target):
    """`src/geometry.rs` `umeyama`: `None` for fewer than three pairs or targets on one line."""
    n = len(source)
    if n < 3:
        return None
    mu_s, mu_t = source.mean(0), target.mean(0)
    x, y = source - mu_s, target - mu_t
    covariance = y.T @ x / n
    variance = (x * x).sum() / n
    axes = np.sort(np.linalg.eigvalsh(y.T @ y))[::-1]
    if variance <= 1e-12 or axes[0] <= 0 or np.sqrt(max(axes[1], 0) / axes[0]) < 0.05:
        return None
    u, singular, vt = np.linalg.svd(covariance)
    signs = np.ones(3)
    if np.linalg.det(u) * np.linalg.det(vt) < 0:
        signs[np.argmin(singular)] = -1
    rotation = u @ np.diag(signs) @ vt
    scale = singular @ signs / variance
    if not (np.isfinite(scale) and scale > 0):
        return None
    return scale, rotation, mu_t - scale * rotation @ mu_s


def line_fit(pairs):
    if len(pairs) < 2:
        return None
    a, u = np.asarray(pairs).T
    var = ((a - a.mean()) ** 2).sum()
    if var <= 1e-18:
        return None
    focal = ((a - a.mean()) * (u - u.mean())).sum() / var
    return (focal, u.mean() - focal * a.mean()) if np.isfinite(focal) and focal > 0 else None


def place(local, conf, rotation, translation, targets):
    """`src/run.rs` `place`: the chunk on the recorded camera centres, intrinsics from rays."""
    views, rows, columns = local.shape[:3]
    rotations = pi3x_model.orthogonalize(rotation)
    centres = translation.astype(np.float64)
    similarity = umeyama(centres, targets)
    if similarity is None:
        return None
    s, r, t = similarity
    local = local.astype(np.float64)
    world = s * np.einsum("ij,vjk,vyxk->vyxi", r, rotations, local) + (s * centres @ r.T + t)[:, None, None]
    world[~np.isfinite(world).all(-1)] = np.nan
    poses = np.tile(np.eye(4), (views, 1, 1))
    intrinsics = np.tile(np.eye(3), (views, 1, 1))
    for v in range(views):
        rays_x, rays_y = [], []
        for y in range(rows):
            for x in range(columns):
                p = local[v, y, x]
                if p[2] > 1e-6 and np.isfinite(p).all():
                    rays_x.append((p[0] / p[2], x * PATCH + PATCH // 2))
                    rays_y.append((p[1] / p[2], y * PATCH + PATCH // 2))
        fit_x, fit_y = line_fit(rays_x), line_fit(rays_y)
        if fit_x is None or fit_y is None:
            return None
        intrinsics[v][0, 0], intrinsics[v][0, 2] = fit_x
        intrinsics[v][1, 1], intrinsics[v][1, 2] = fit_y
        poses[v, :3, :3] = r @ rotations[v]
        poses[v, :3, 3] = s * r @ centres[v] + t
    return dict(maps=world, conf=conf.astype(np.float64), camera_poses=poses,
                intrinsics=intrinsics, sample_stride=PATCH)


def proposal(cloud):
    """Upstream `propose_current_regions` with no confidence cut: origin, cell size, points."""
    maps, conf = cloud["maps"], cloud["conf"]
    valid = np.isfinite(maps).all(-1) & np.isfinite(conf)
    points = maps[valid]
    if not len(points):
        return None
    distances = np.linalg.norm(np.diff(maps, axis=2), axis=-1)
    distances = distances[np.isfinite(distances) & (distances > 1e-6)]
    size = max(2 * float(np.median(distances)) if len(distances) else 0.0, 1e-5)
    return dict(origin=np.median(points, axis=0), cell_size=size, valid_points=points)


def surface(cloud, centre, size_m):
    flat = cloud["maps"].reshape(-1, 3)
    flat = flat[np.isfinite(flat).all(1)]
    across = np.hypot(flat[:, 0] - centre[0], flat[:, 1] - centre[1])
    for factor in SURFACE_RADII:
        near = flat[across <= factor * size_m]
        if len(near) >= MIN_SURFACE_POINTS:
            return np.array([centre[0], centre[1], np.median(near[:, 2])])
    return centre


def score_region(head, cloud, base, centre, tokens):
    from openflyscan.quality_predictor.geometry_evidence import augment_current_inputs
    from openflyscan.quality_predictor.view_supervision import pack_source_supported_inputs

    region = dict(base, centers=centre[None])
    try:
        inputs = pack_source_supported_inputs(cloud, region, *tokens)
        inputs, _ = augment_current_inputs(inputs, cloud, region)
    except ValueError:
        return None
    mask = inputs.view_mask[0]
    if not bool(mask.any()):
        return None
    checked = [inputs.query_features[0], inputs.pose_geometry_features[0][mask],
               inputs.quality_geometry_features[0][mask]]
    if not all(bool(torch.isfinite(values).all()) for values in checked):
        return None
    total = float(head(inputs)["total"][0])
    return total if np.isfinite(total) else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--work", required=True)
    parser.add_argument("--archive", required=True, type=Path)
    args = parser.parse_args()
    root = checkout("openflyscan", args.work)
    from openflyscan.inference import load_predictor

    table = tomllib.loads(TABLE.read_text(encoding="utf-8"))
    request = build_request(args.archive, table)
    OUT.mkdir(exist_ok=True)
    (OUT / "pistachio_request.json").write_text(json.dumps(request, indent=1) + "\n", newline="\n")

    torch.set_grad_enabled(False)
    model = pi3x_model.load(args.work, "cpu", half=False)
    dino, backbone = pi3x_model.Dino(model), pi3x_model.Backbone(model)
    head = load_predictor(root / "weights/quality_predictor.pt").eval()

    positions = [img["record"]["position"] for img in request["images"]]
    enu = Enu(*(np.mean([[p["lat_deg"], p["lon_deg"], p["h_ellipsoid_m"]] for p in positions], 0)))
    placed = [enu.of(p["lat_deg"], p["lon_deg"], p["h_ellipsoid_m"]) for p in positions]
    xy = [p[:2] for p in placed]
    level = request["level"]
    parts = chunks(xy, level["views_per_chunk"])
    first = Image.open(args.archive / request["images"][0]["path"])
    width, height = run_size(*first.size, level["long_edge_px"])
    centres = [enu.of(r["at"]["lat"], r["at"]["lon"], r["ground_h_ellipsoid_m"])
               for r in request["regions"]]
    errors = [None] * len(centres)
    for c, (_, views) in enumerate(parts):
        mine = [i for i, centre in enumerate(centres) if chunk_of(parts, xy, centre[:2]) == c]
        if not mine:
            continue
        images = torch.as_tensor(np.stack([load_photo(args.archive / request["images"][v]["path"],
                                                      width, height) for v in views]))
        tokens, rgb = dino(images)
        point, confidence, local, conf, rotation, translation, _ = backbone(tokens)
        cloud = place(local.numpy(), conf.numpy(), rotation.numpy(), translation.numpy(),
                      np.array([placed[v] for v in views]))
        base = proposal(cloud) if cloud is not None else None
        if base is None:
            continue
        for i in mine:
            centre = surface(cloud, centres[i], request["regions"][i]["size_m"])
            errors[i] = score_region(head, cloud, base, centre, (point, confidence, tokens, rgb))
        print(f"chunk {c}: {sum(errors[i] is not None for i in mine)} of {len(mine)} regions scored")
    rows = [{"id": r["id"], "error": e} for r, e in zip(request["regions"], errors)]
    (OUT / "pistachio_errors.json").write_text(json.dumps(rows, indent=1) + "\n", newline="\n")
    print(f"wrote {OUT}: {sum(e is not None for e in errors)} of {len(rows)} regions scored")


if __name__ == "__main__":
    main()
