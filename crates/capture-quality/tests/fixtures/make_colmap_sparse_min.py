"""Writes tests/fixtures/colmap_sparse_min/ with COLMAP's own writer (pycolmap 4.x) and
colmap_sparse_min.expected.json from what pycolmap reads back. Run from this folder:

    python -m pip install "pycolmap>=4,<5"
    python make_colmap_sparse_min.py
"""

import json
from pathlib import Path

import numpy as np
import pycolmap

OUT = Path(__file__).resolve().parent / "colmap_sparse_min"

DOWN = np.array([[1.0, 0.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, -1.0]])


def looking_down(centre):
    t = -DOWN @ np.asarray(centre, float)
    return pycolmap.Rigid3d(pycolmap.Rotation3d(DOWN), t)


def main():
    rec = pycolmap.Reconstruction()
    rec.add_camera_with_trivial_rig(
        pycolmap.Camera(camera_id=1, model="PINHOLE", width=400, height=300,
                        params=[300.0, 310.0, 200.0, 150.0]))
    rec.add_camera_with_trivial_rig(
        pycolmap.Camera(camera_id=2, model="SIMPLE_RADIAL", width=640, height=480,
                        params=[500.0, 320.0, 240.0, 0.01]))
    centres = {1: (0.0, 0.0, 10.0), 2: (2.0, 0.0, 10.0), 3: (4.0, 0.0, 10.0), 4: (2.0, 3.0, 12.0)}
    cameras = {1: 1, 2: 1, 3: 1, 4: 2}
    for image_id, centre in centres.items():
        image = pycolmap.Image(name=f"sortie_a/IMG_{image_id:04d}.JPG",
                               camera_id=cameras[image_id], image_id=image_id)
        rec.add_image_with_trivial_frame(image, looking_down(centre))
    # A fifth photo of the capture is never registered: COLMAP leaves it out of images.bin.

    points = [(0.5, 0.2, 0.0), (1.5, -0.4, 0.3), (2.5, 0.6, -0.2), (3.0, 1.0, 0.1),
              (1.0, 1.5, 0.0), (2.2, -1.0, 0.4)]
    rng = np.random.default_rng(7)
    keypoints = {image_id: [] for image_id in centres}
    tracks = []
    for xyz in points:
        seen = []
        for image_id in centres:
            image = rec.image(image_id)
            camera = rec.camera(image.camera_id)
            uv = camera.img_from_cam(image.cam_from_world() * np.asarray(xyz, float))
            if uv is None or not (0 <= uv[0] < camera.width and 0 <= uv[1] < camera.height):
                continue
            noisy = uv + rng.normal(0.0, 0.4, 2)
            seen.append((image_id, len(keypoints[image_id])))
            keypoints[image_id].append(noisy)
        tracks.append(seen)
    for image_id, kps in keypoints.items():
        rec.image(image_id).points2D = pycolmap.Point2DList(
            [pycolmap.Point2D(np.asarray(k)) for k in kps])
    for xyz, seen in zip(points, tracks):
        track = pycolmap.Track()
        for image_id, idx in seen:
            track.add_element(image_id, idx)
        point_id = rec.add_point3D(np.asarray(xyz, float), track, np.array([10, 20, 30], np.uint8))
        for image_id, idx in seen:
            rec.image(image_id).points2D[idx].point3D_id = point_id
    rec.update_point_3d_errors()

    OUT.mkdir(exist_ok=True)
    rec.write_binary(str(OUT))
    rec = pycolmap.Reconstruction(str(OUT))
    expected = {
        "pycolmap": pycolmap.__version__,
        "cameras": [
            {"id": cid, "model": cam.model.name, "width": cam.width, "height": cam.height,
             "params": [float(p) for p in cam.params]}
            for cid, cam in sorted(rec.cameras.items())
        ],
        "images": [
            {"id": iid, "name": img.name, "camera_id": img.camera_id,
             "centre": [float(v) for v in img.projection_center()],
             "observations": int(img.num_points3D)}
            for iid, img in sorted(rec.images.items())
        ],
        "points": [
            {"id": pid, "xyz": [float(v) for v in p.xyz], "error": float(p.error),
             "track": [[e.image_id, e.point2D_idx] for e in p.track.elements]}
            for pid, p in sorted(rec.points3D.items())
        ],
    }
    (OUT.parent / "colmap_sparse_min.expected.json").write_text(
        json.dumps(expected, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
