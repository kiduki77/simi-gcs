"""Dump password hashes made by the old backend's scrypt hashing (backend/accounts/password_hashing.py).

The old hash_password draws a random salt with secrets.token_hex. The dump swaps that name for a seeded
generator so the bytes are the same on every run; the derivation itself is the old code.

Usage: python parity/fixtures/dump/accounts.py [--out DIR]
"""

from __future__ import annotations

import argparse
import importlib.util
import os
import random
from pathlib import Path
from typing import Any

from common import DEFAULT_OLD_GCS, FIXTURES_DIR, source_of, use_old_backend, write_fixture

SEED = 2203
MODULE = "backend.accounts.password_hashing"

PASSWORDS = (
    "correct horse battery staple",
    "12345678",
    "p@ss w0rd!",
    "비밀번호는여덟자이상",
    "pässwörd-ünïcode",
    "emoji 🚁 drone",
    " leading and trailing ",
    "x" * 128,
    "tab\tand\nnewline",
    "admin",
)


def _load_old_module(root: Path) -> Any:
    # The accounts package __init__ pulls in the account service and its storage; this file needs only hashlib.
    spec = importlib.util.spec_from_file_location(MODULE, root / "backend/accounts/password_hashing.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "accounts")
    args = parser.parse_args()

    commit = use_old_backend()
    root = Path(os.environ.get("OLD_GCS", DEFAULT_OLD_GCS))
    module = _load_old_module(root)
    rng = random.Random(SEED)
    module.token_hex = lambda nbytes: rng.randbytes(nbytes).hex()

    cases = []
    for password in PASSWORDS:
        password_hash, salt = module.hash_password(password)
        assert module.verify_password(password, password_hash, salt)
        # The old schema stored the algorithm id on every row (identity.users.password_algorithm).
        cases.append({"algorithm": module.ALGORITHM_ID, "password": password, "salt": salt, "hash": password_hash})

    header = {
        "source": [source_of(module.hash_password), source_of(module.verify_password)],
        "commit": commit,
        "tolerance": "exact",
        "generated_by": {"script": "parity/fixtures/dump/accounts.py", "seed": SEED},
    }
    write_fixture(args.out / "scrypt.json", header, cases)


if __name__ == "__main__":
    main()
