"""Pinned upstream sources for the dev-only export (G6-21). Nothing here ships."""

import hashlib
import json
import subprocess
import sys
from pathlib import Path

EXPORT = Path(__file__).resolve().parent
CRATE = EXPORT.parent
SOURCES = json.loads((EXPORT / "sources.json").read_text())


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def checkout(name, work):
    """Clones `name` at its pinned commit under `work` and checks its pinned files."""
    source = SOURCES[name]
    root = Path(work) / name
    if not root.exists():
        subprocess.run(["git", "clone", "-q", source["repo"], str(root)], check=True)
    subprocess.run(["git", "-C", str(root), "checkout", "-q", "--detach", source["commit"]], check=True)
    head = subprocess.run(["git", "-C", str(root), "rev-parse", "HEAD"], check=True,
                          capture_output=True, text=True).stdout.strip()
    if head != source["commit"]:
        raise SystemExit(f"{name}: HEAD {head} is not the pin {source['commit']}")
    for rel, pin in source.get("files", {}).items():
        if sha256(root / rel) != pin:
            raise SystemExit(f"{name}/{rel}: sha256 is not the pin")
    if str(root) not in sys.path:
        sys.path.insert(0, str(root))
    return root


def pi3x_weights(work):
    """The pinned base Pi3X checkpoint under `work`, fetched from Hugging Face once."""
    from huggingface_hub import hf_hub_download

    pin = SOURCES["pi3x_weights"]
    path = Path(hf_hub_download(pin["hf_repo"], pin["file"], revision=pin["revision"],
                                local_dir=str(Path(work) / "pi3x")))
    if sha256(path) != pin["sha256"]:
        raise SystemExit(f"{path}: sha256 is not the pin")
    return path


def short_float(value):
    """The shortest decimal that reads back as the same float32."""
    import numpy as np

    return float(str(np.float32(value)))
