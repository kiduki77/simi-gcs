"""Dump Whisper log-mel features and byte-level token text from the old backend (backend/assistant/whisper_ct2_model.py).

Log-mel cases store the 16-bit input samples, every frame that holds signal, a few frames into the zero padding, the
last frames of the 30 s window, and the value a fully padded frame takes. Token cases store token strings the way
CTranslate2 returns them for the vocabulary, special tokens and split UTF-8 sequences included.

Usage: python parity/fixtures/dump/assistant_speech.py [--out DIR]
"""

from __future__ import annotations

import argparse
import importlib.util
import os
import random
import sys
from pathlib import Path
from typing import Any

import numpy as np

from common import DEFAULT_OLD_GCS, FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture

SEED = 1771
MODULE = "backend.assistant.whisper_ct2_model"
RATE = 16_000
HOP = 160
TAIL_FRAMES = 5
EXTRA_FRAMES = 3
# Values are written with 7 decimals; that rounding (5e-8) is far inside the tolerance.
VALUE_DIGITS = 7
TOLERANCE = 1e-4

TEXTS = (
    "230번 기체 이륙해",
    "기체 목록 보여줘",
    "배터리 잔량 몇 퍼센트야?",
    "RTL 모드로 바꿔 줘",
    "GPS fix 3D, HDOP 0.8",
    "네",
    "아니요",
    "드론 #12 상태 확인",
    "웨이포인트 7번까지 남은 거리",
    "ArduPilot 4.5.7 / PX4 1.15",
)
SPECIALS = ("<|startoftranscript|>", "<|ko|>", "<|transcribe|>", "<|notimestamps|>", "<|endoftext|>", "<|0.00|>")


def _load_old_module(root: Path) -> Any:
    # The assistant package __init__ pulls in the providers and the web layer; this file needs only numpy.
    spec = importlib.util.spec_from_file_location(MODULE, root / "backend/assistant/whisper_ct2_model.py")
    module = importlib.util.module_from_spec(spec)
    # Its dataclass looks itself up in sys.modules.
    sys.modules[MODULE] = module
    spec.loader.exec_module(module)
    return module


def _chirp_noise(rng: np.random.Generator) -> np.ndarray:
    t = np.arange(int(0.5 * RATE)) / RATE
    sweep = 0.25 * np.sin(2 * np.pi * (100 * t + (6000 - 100) / (2 * 0.5) * t**2))
    noise = 0.01 * rng.standard_normal(t.size)
    return sweep + noise


def _quiet_tone() -> np.ndarray:
    t = np.arange(int(0.3 * RATE)) / RATE
    return 10 ** (-50 / 20) * np.sin(2 * np.pi * 440 * t)


def _clipped_square() -> np.ndarray:
    t = np.arange(int(0.2 * RATE)) / RATE
    return np.where(np.sin(2 * np.pi * 300 * t) >= 0, 1.0, -1.0)


def _vowel(rng: np.random.Generator) -> np.ndarray:
    # A voiced 120 Hz pulse train shaped by three formants, like an "아".
    t = np.arange(int(0.4 * RATE)) / RATE
    voice = sum(np.sin(2 * np.pi * 120 * k * t) / k for k in range(1, 40))
    shaped = sum(np.sin(2 * np.pi * f * t) * voice for f in (800, 1200, 2500)) / 60
    return shaped + 0.002 * rng.standard_normal(t.size)


def _to_i16(signal: np.ndarray) -> np.ndarray:
    return np.clip(np.round(signal * 32768), -32768, 32767).astype(np.int16)


def _mel_case(module: Any, name: str, pcm: np.ndarray, n_mels: int) -> dict[str, Any]:
    samples = pcm.astype(np.float32) / 32768.0
    mel = module.log_mel(samples, n_mels)
    assert mel.shape == (n_mels, 3000)
    # Frame i is centred on sample i * HOP; the last frame touching a sample is ceil((len + N_FFT / 2) / HOP).
    signal_frames = -(-(pcm.size + 200) // HOP)
    frames = [*range(min(3000, signal_frames + EXTRA_FRAMES)), *range(3000 - TAIL_FRAMES, 3000)]
    pad_value = float(mel[:, -1][0])
    assert np.all(mel[:, -1] == pad_value)
    return {
        "kind": "log_mel",
        "name": name,
        "n_mels": n_mels,
        "samples_i16": pcm.tolist(),
        "first_padded_frame": signal_frames + 1,
        "frames": frames,
        "values": [[round(float(v), VALUE_DIGITS) for v in mel[:, f]] for f in frames],
        "pad_value": round(pad_value, VALUE_DIGITS),
    }


def _byte_tokens(module: Any, text: str, rng: random.Random) -> list[str]:
    table = {byte: char for char, byte in module._byte_of_char().items()}
    chars = "".join(table[b] for b in text.encode("utf-8"))
    cuts = sorted(rng.sample(range(1, len(chars)), k=min(len(chars) - 1, max(1, len(chars) // 3))))
    pieces = [chars[a:b] for a, b in zip([0, *cuts], [*cuts, len(chars)], strict=True)]
    return pieces


def _token_cases(module: Any, rng: random.Random) -> list[dict[str, Any]]:
    token_sets: list[tuple[str, list[str]]] = []
    for text in TEXTS:
        token_sets.append((f"split:{text}", _byte_tokens(module, text, rng)))
    token_sets.append(("specials", [*SPECIALS[:4], *_byte_tokens(module, "230번 착륙", rng), SPECIALS[4]]))
    token_sets.append(("timestamp_inside", [*_byte_tokens(module, "네", rng), SPECIALS[5], *_byte_tokens(module, "응", rng)]))
    table = {byte: char for char, byte in module._byte_of_char().items()}
    han = "".join(table[b] for b in "한".encode("utf-8"))
    token_sets.append(("truncated_utf8_end", [*_byte_tokens(module, "기체 ", rng), han[:2]]))
    token_sets.append(("truncated_utf8_middle", [han[:1], *_byte_tokens(module, "230", rng)]))
    token_sets.append(("char_outside_table", ["가", *_byte_tokens(module, "번", rng), " "]))
    token_sets.append(("empty", []))
    return [{"kind": "token_text", "name": name, "tokens": tokens, "text": module.token_text(tokens)} for name, tokens in token_sets]


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "assistant")
    args = parser.parse_args()

    commit = use_old_backend()
    root = Path(os.environ.get("OLD_GCS", DEFAULT_OLD_GCS))
    module = _load_old_module(root)
    np_rng = np.random.default_rng(SEED)
    rng = random.Random(SEED)

    chirp = _to_i16(_chirp_noise(np_rng))
    cases = [
        _mel_case(module, "chirp_noise", chirp, 80),
        _mel_case(module, "chirp_noise", chirp, 128),
        _mel_case(module, "vowel", _to_i16(_vowel(np_rng)), 80),
        _mel_case(module, "quiet_tone", _to_i16(_quiet_tone()), 80),
        _mel_case(module, "clipped_square", _to_i16(_clipped_square()), 80),
        *_token_cases(module, rng),
    ]

    header = {
        "source": [source_of(module.log_mel), source_of(module.token_text)],
        "commit": commit,
        "tolerance": {"log_mel_abs": TOLERANCE, "token_text": "exact"},
        "generated_by": {"script": "parity/fixtures/dump/assistant_speech.py", "seed": SEED, **package_versions("numpy")},
    }
    write_fixture(args.out / "speech_mel.json", header, cases)


if __name__ == "__main__":
    main()
