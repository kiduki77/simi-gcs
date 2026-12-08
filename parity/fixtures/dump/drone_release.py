"""Signed release fixtures judged by the drone's own code, for simi-wire's release signature checks.

Drone software bundles are built by the drone's `dev/build_release_bundle.py` (`write_bundle`,
`sign_manifest`) and judged by `dxsky_setup.release` (`read_signed_manifest`, `TrustedReleaseKeys`).
Model release signatures are judged by `dxsky_common.model_signature.check_signature`.
The drone repo comes from DRONE (default C:/workspace/01_company/gcs/old/dx-sky_drone) and must sit at
`drone_commit` in parity/pins.toml.
"""

from __future__ import annotations

import argparse
import base64
import io
import json
import os
import sys
import tarfile
import tempfile
import tomllib
from importlib import metadata
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from common import FIXTURES_DIR, REPO_ROOT, _git, source_of, write_fixture  # noqa: E402

DEFAULT_DRONE = Path("C:/workspace/01_company/gcs/old/dx-sky_drone")
RELEASE_SEED = bytes([0x0A]) * 32
OTHER_SEED = bytes([0x0B]) * 32
# vectors-ai.json release.release_digest
MODEL_RELEASE_DIGEST = "9c5c619a2048d56adc8c504ffd741d44963a29d9fd8ccdcff677945e0385285a"
MANIFEST = {"kind": "dx-sky-drone-release", "schema": 1, "version": "0.9.3", "contracts": {"config_schema": 6}}


def use_drone() -> str:
    root = Path(os.environ.get("DRONE", DEFAULT_DRONE))
    pinned = tomllib.loads((REPO_ROOT / "parity" / "pins.toml").read_text(encoding="utf-8"))["drone_commit"]
    if _git(root, "status", "--porcelain", "--untracked-files=no"):
        raise SystemExit(f"DRONE={root} has uncommitted changes. Dump only from a clean commit.")
    commit = _git(root, "rev-parse", "HEAD")
    if commit != pinned:
        raise SystemExit(f"DRONE={root} is at {commit}, not drone_commit {pinned}.")
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(root))
    sys.path.insert(0, str(root / "dev"))
    return commit


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "wire")
    args = parser.parse_args()
    commit = use_drone()

    import build_release_bundle as build
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
    from dxsky_common import model_signature
    from dxsky_setup import release

    key = Ed25519PrivateKey.from_private_bytes(RELEASE_SEED)
    other = Ed25519PrivateKey.from_private_bytes(OTHER_SEED)
    key_id = build.key_id_for(key)
    trusted = json.dumps(build.trust_entry(key, key_id)).encode("utf-8")
    manifest = (json.dumps(MANIFEST, indent=2, sort_keys=True) + "\n").encode("utf-8")

    def bundle(manifest_bytes: bytes, signature: bytes, *, signature_first: bool = False) -> bytes:
        with tempfile.TemporaryDirectory() as work:
            out = Path(work) / "dx-sky-drone-0.9.3.tar.xz"
            payload = Path(work) / "pyproject.toml"
            payload.write_bytes(b"[project]\nname = 'dx-sky-drone'\n")
            files = {"pyproject.toml": build.BundleFile(payload, False)}
            if signature_first:
                with tarfile.open(out, mode="w:xz", format=tarfile.PAX_FORMAT) as archive:
                    for name, data in ((release.SIGNATURE_NAME, signature), (release.MANIFEST_NAME, manifest_bytes)):
                        archive.addfile(build._tarinfo(name, len(data), False, 0), io.BytesIO(data))
            else:
                build.write_bundle(out, manifest_bytes, signature, files, mtime=0)
            return out.read_bytes()

    def judge(data: bytes) -> dict[str, Any]:
        with tempfile.TemporaryDirectory() as work:
            path = Path(work) / "bundle.tar.xz"
            path.write_bytes(data)
            try:
                manifest_bytes, signature = release.read_signed_manifest(path)
                signer = release.TrustedReleaseKeys.parse(trusted).verify(manifest_bytes, signature)
            except release.ReleaseError as error:
                return {"verdict": error.word}
        return {"verdict": "verified", "key_id": signer, "manifest_utf8": manifest_bytes.decode("utf-8")}

    changed = manifest.replace(b"0.9.3", b"0.9.4")
    drone_bundles = {
        "signed": bundle(manifest, build.sign_manifest(manifest, key, key_id)),
        "manifest_changed_after_signing": bundle(changed, build.sign_manifest(manifest, key, key_id)),
        "signed_by_an_untrusted_key": bundle(manifest, build.sign_manifest(manifest, other, "dxsky-release-other")),
        "signature_first": bundle(manifest, build.sign_manifest(manifest, key, key_id), signature_first=True),
    }
    cases: list[dict[str, Any]] = [
        {
            "kind": "drone_release",
            "why": why,
            "bundle_base64": base64.b64encode(data).decode("ascii"),
            "trusted_keys": trusted.decode("utf-8"),
            **judge(data),
        }
        for why, data in drone_bundles.items()
    ]

    model_trusted = model_signature.ModelTrustedKeys({key_id: key.public_key()})

    def model_signature_doc(signer: Ed25519PrivateKey, signer_id: str, digest: str, alg: str = "ed25519") -> bytes:
        sig = base64.b64encode(signer.sign(digest.encode("ascii"))).decode("ascii")
        return json.dumps({"key_id": signer_id, "alg": alg, "sig": sig}).encode("utf-8")

    other_digest = "0" * 64
    model_docs = {
        "signed": model_signature_doc(key, key_id, MODEL_RELEASE_DIGEST),
        "signed_another_release": model_signature_doc(key, key_id, other_digest),
        "signed_by_an_untrusted_key": model_signature_doc(other, "dxsky-model-other", MODEL_RELEASE_DIGEST),
        "not_ed25519": model_signature_doc(key, key_id, MODEL_RELEASE_DIGEST, alg="rsa"),
    }
    for why, document in model_docs.items():
        check = model_signature.check_signature(document, MODEL_RELEASE_DIGEST, model_trusted)
        cases.append(
            {
                "kind": "model_signature",
                "why": why,
                "release_digest": MODEL_RELEASE_DIGEST,
                "signature_json": document.decode("utf-8"),
                "trusted_keys": trusted.decode("utf-8"),
                "state": check.state,
            }
        )

    header = {
        "source": [
            source_of(build.write_bundle),
            source_of(build.sign_manifest),
            source_of(release.read_signed_manifest),
            source_of(release.TrustedReleaseKeys.verify),
            source_of(model_signature.check_signature),
        ],
        "commit": commit,
        "tolerance": "exact",
        "generated_by": {
            "script": "parity/fixtures/dump/drone_release.py",
            "seeds": {"release_ed25519": RELEASE_SEED.hex(), "other_ed25519": OTHER_SEED.hex()},
            "packages": {"cryptography": metadata.version("cryptography"), "python": sys.version.split()[0]},
        },
    }
    write_fixture(args.out / "drone_release.json", header, cases)


if __name__ == "__main__":
    main()
