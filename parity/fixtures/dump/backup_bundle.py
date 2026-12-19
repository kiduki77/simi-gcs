"""Dump sealed backup bytes made by the old backend's backup seal (backend/platform/storage/backup_bundle.py).

The old write_sealed_tar draws its salt and nonce prefix with secrets.token_bytes and seals a tar it builds itself.
The dump draws both from a seeded generator and seals a plaintext of its own through the old _derive and
_EncryptingWriter, after the head code of write_sealed_tar. The head is checked twice: write_sealed_tar itself must
write the same head for the same draws, and read_header must parse it. The old _DecryptingReader must open the sealed
bytes back to the plaintext.

Plaintext byte i of a case is (i * 31 + seed) mod 251.

Usage: python parity/fixtures/dump/backup_bundle.py [--out DIR]
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import io
import json
import os
import random
import struct
import sys
import tempfile
import types
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

from common import DEFAULT_OLD_GCS, FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture

SEED = 2208
MODULE = "backend.platform.storage.backup_bundle"
MIB = 1024 * 1024
EPOCH = datetime(1970, 1, 1, tzinfo=UTC)
WHOLE_BYTES_UP_TO = 64

ASCII = "correct horse battery staple"
HANGUL = "백업암호는열자이상이어야합니다"

# (log2 n, password, created_at in unix microseconds, plaintext length)
CASES = (
    (10, ASCII, 1_797_649_445_000_000, 0),
    (10, ASCII, 1_797_649_445_123_456, 1),
    (10, HANGUL, 1_797_649_445_000_001, 4 * MIB - 1),
    (10, ASCII, 1_797_649_445_500_000, 4 * MIB),
    (10, HANGUL, 1_797_649_445_000_000, 4 * MIB + 1),
    (10, ASCII, 1_797_649_445_999_999, 8 * MIB + 1),
    (17, HANGUL, 1_797_649_445_000_000, 1000),
    (17, ASCII, 1_797_649_445_250_000, 0),
)


def _load_old_module(root: Path) -> Any:
    # The storage package __init__ pulls in the database layer; this file needs only cryptography and utc_time.
    spec = importlib.util.spec_from_file_location(MODULE, root / "backend/platform/storage/backup_bundle.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[MODULE] = module
    spec.loader.exec_module(module)
    return module


def _plaintext(length: int, seed: int) -> bytes:
    return bytes((i * 31 + seed) % 251 for i in range(length))


def _head(module: Any, password: str, salt: bytes, prefix: bytes, params: Any, at: datetime) -> bytes:
    """The head exactly as write_sealed_tar builds it."""
    _, key_check = module._derive(password, salt, params)
    header = json.dumps(
        {
            "format": module.BUNDLE_FORMAT,
            "cipher": "AES-256-GCM",
            "kdf": {
                "name": "scrypt",
                "n": params.n,
                "r": params.r,
                "p": params.p,
                "salt": module._b64(salt),
            },
            "chunk_bytes": module.CHUNK_BYTES,
            "nonce_prefix": module._b64(prefix),
            "key_check": key_check,
            "created_at": module.utc_iso(at),
        },
        sort_keys=True,
        separators=(",", ":"),
    ).encode("utf-8")
    return module.MAGIC + struct.pack(">I", len(header)) + header


def _old_head(module: Any, password: str, salt: bytes, prefix: bytes, params: Any, at: datetime) -> bytes:
    """The head write_sealed_tar itself writes when it draws `salt` then `prefix`."""
    draws = iter((salt, prefix))
    real = module.secrets
    module.secrets = types.SimpleNamespace(token_bytes=lambda size: next(draws))
    try:
        with tempfile.TemporaryDirectory() as folder:
            output = Path(folder) / "probe.dxsbak"
            module.write_sealed_tar(output, password, lambda archive: None, kdf=params, at=at)
            sealed = output.read_bytes()
    finally:
        module.secrets = real
    (length,) = struct.unpack(">I", sealed[8:12])
    return sealed[: 12 + length]


def _opened(module: Any, sealed: bytes, password: str) -> bytes:
    source = io.BytesIO(sealed)
    header = module.read_header(source)
    key, key_check = module._derive(password, header.salt, header.kdf)
    assert key_check == header.key_check
    reader = module._DecryptingReader(source, key, header)
    plain = io.BufferedReader(reader, 1024 * 1024).read()
    reader.drain()
    return plain


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "backup")
    args = parser.parse_args()

    commit = use_old_backend()
    root = Path(os.environ.get("OLD_GCS", DEFAULT_OLD_GCS))
    module = _load_old_module(root)
    rng = random.Random(SEED)

    cases = []
    for log_n, password, created_at_us, length in CASES:
        params = module.KdfParams(n=2**log_n, r=8, p=1)
        salt = rng.randbytes(16)
        prefix = rng.randbytes(7)
        seed = rng.randrange(251)
        at = EPOCH + timedelta(microseconds=created_at_us)
        head = _head(module, password, salt, prefix, params, at)
        assert head == _old_head(module, password, salt, prefix, params, at), "the head differs from write_sealed_tar"
        parsed = module.read_header(io.BytesIO(head))
        assert parsed.salt == salt and parsed.nonce_prefix == prefix

        plaintext = _plaintext(length, seed)
        key, _ = module._derive(password, salt, params)
        sink = io.BytesIO()
        sink.write(head)
        writer = module._EncryptingWriter(sink, key, prefix, head)
        writer.write(plaintext)
        writer.finish()
        sealed = sink.getvalue()
        assert _opened(module, sealed, password) == plaintext

        case: dict[str, Any] = {
            "log_n": log_n,
            "r": params.r,
            "p": params.p,
            "password": password,
            "salt": salt.hex(),
            "nonce_prefix": prefix.hex(),
            "created_at_us": created_at_us,
            "created_at": module.utc_iso(at),
            "plaintext": {"len": length, "seed": seed},
            "head": head.hex(),
            "sealed_len": len(sealed),
            "sealed_sha256": hashlib.sha256(sealed).hexdigest(),
        }
        if len(sealed) - len(head) <= WHOLE_BYTES_UP_TO:
            case["sealed"] = sealed.hex()
        cases.append(case)

    header = {
        "source": [
            source_of(module._derive),
            source_of(module._EncryptingWriter),
            source_of(module.write_sealed_tar),
            source_of(module.read_header),
            source_of(module._DecryptingReader),
        ],
        "commit": commit,
        "tolerance": "exact",
        "generated_by": {
            "script": "parity/fixtures/dump/backup_bundle.py",
            "seed": SEED,
            "plaintext": "byte i = (i * 31 + seed) mod 251",
            **package_versions("cryptography"),
        },
    }
    write_fixture(args.out / "sealed.json", header, cases)


if __name__ == "__main__":
    main()
