"""Make the 10 Korean fixture recordings for `transcribe_fixture_korean`, then transcribe them with the old GCS pipeline.

The recordings are spoken by the WinRT ko-KR voice of this PC (no human voice in the public repository): four at the
normal rate, three faster, and three with white noise at SNR 20 dB. The old pipeline is the old backend's
`speech_transcriber` with `whisper_ct2_model` on the same pinned model, and its transcripts go to old_transcripts.tsv.
The old pipeline must meet the bound before the bound is frozen; a sentence on which it misses a digit run is replaced,
never the bound loosened.

Needs Windows with a ko-KR voice, numpy and ctranslate2 4.8.4 (the old uv.lock versions), the old repository
(OLD_GCS, default C:/workspace/01_company/gcs/old/dx-sky_gcs) and the model (SIMI_SPEECH_MODEL_DIR, default
var/speech-model).

Usage: python crates/assistant/tests/fixtures/speech/generate.py [--old-only] [--jobs N]
"""

from __future__ import annotations

import argparse
import asyncio
import importlib.util
import io
import os
import re
import subprocess
import sys
import tempfile
import unicodedata
import wave
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

import numpy as np

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[4]
OLD_GCS = Path(os.environ.get("OLD_GCS", "C:/workspace/01_company/gcs/old/dx-sky_gcs"))
MODEL_DIR = Path(os.environ.get("SIMI_SPEECH_MODEL_DIR", REPO / "var" / "speech-model"))
SEED = 1772
RATE = 16_000
SNR_DB = 20.0
MAX_WORD_ERROR_RATE = 0.25

# (file, text, speaking rate, noisy)
SENTENCES = (
    ("01_normal.wav", "230번 기체 이륙해", 1.0, False),
    ("02_normal.wav", "기체 목록 보여줘", 1.0, False),
    ("03_normal.wav", "12번 기체 배터리 몇 퍼센트야", 1.0, False),
    ("04_normal.wav", "네, 맞아요", 1.0, False),
    ("05_fast.wav", "아니요, 취소해 주세요", 1.3, False),
    ("06_fast.wav", "15번 기체 귀환시켜", 1.3, False),
    ("07_fast.wav", "지난주 비행 기록 알려줘", 1.3, False),
    ("08_noise.wav", "7번 기체 고도 50미터로 올려", 1.0, True),
    ("09_noise.wav", "모든 기체 상태 확인해 줘", 1.0, True),
    ("10_noise.wav", "카메라 켜 주세요", 1.0, True),
)

SPEAK_PS1 = r"""
param([string]$TextFile, [string]$Out, [double]$Rate)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Runtime.WindowsRuntime
[Windows.Media.SpeechSynthesis.SpeechSynthesizer, Windows.Media.SpeechSynthesis, ContentType = WindowsRuntime] | Out-Null
[Windows.Storage.Streams.DataReader, Windows.Storage.Streams, ContentType = WindowsRuntime] | Out-Null
$asTask = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
    $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' })[0]
function Wait-Op($op, [Type]$type) { $t = $asTask.MakeGenericMethod($type).Invoke($null, @($op)); $t.Wait() | Out-Null; $t.Result }
$text = [System.IO.File]::ReadAllText($TextFile, [System.Text.Encoding]::UTF8)
$synth = New-Object Windows.Media.SpeechSynthesis.SpeechSynthesizer
$voice = [Windows.Media.SpeechSynthesis.SpeechSynthesizer]::AllVoices | Where-Object { $_.Language -eq 'ko-KR' } | Select-Object -First 1
if ($null -eq $voice) { throw 'no ko-KR voice on this PC' }
$synth.Voice = $voice
$synth.Options.SpeakingRate = $Rate
$stream = Wait-Op ($synth.SynthesizeTextToStreamAsync($text)) ([Windows.Media.SpeechSynthesis.SpeechSynthesisStream])
$size = [uint32]$stream.Size
$reader = New-Object Windows.Storage.Streams.DataReader($stream.GetInputStreamAt(0))
Wait-Op ($reader.LoadAsync($size)) ([uint32]) | Out-Null
$bytes = New-Object byte[] $size
$reader.ReadBytes($bytes)
[System.IO.File]::WriteAllBytes($Out, $bytes)
Write-Output $voice.DisplayName
"""


def speak(text: str, rate: float, work: Path) -> tuple[np.ndarray, str]:
    script, text_file, out = work / "speak.ps1", work / "text.txt", work / "out.wav"
    script.write_text(SPEAK_PS1, encoding="utf-8-sig")
    text_file.write_text(text, encoding="utf-8")
    voice = subprocess.run(
        ["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(script),
         "-TextFile", str(text_file), "-Out", str(out), "-Rate", str(rate)],
        check=True, capture_output=True, text=True,
    ).stdout.strip()
    with wave.open(str(out)) as reader:
        assert (reader.getnchannels(), reader.getsampwidth(), reader.getframerate()) == (1, 2, RATE), "the voice speaks 16 kHz mono PCM16"
        pcm = np.frombuffer(reader.readframes(reader.getnframes()), dtype="<i2")
    return pcm.astype(np.float64) / 32768.0, voice


def add_noise(signal: np.ndarray, rng: np.random.Generator) -> np.ndarray:
    voiced = np.abs(signal) > 1e-3
    power = np.mean(np.square(signal[voiced]))
    noise = rng.standard_normal(signal.size) * np.sqrt(power / 10 ** (SNR_DB / 10))
    return signal + noise


def write_wav(path: Path, signal: np.ndarray) -> None:
    pcm = np.clip(np.round(signal * 32768), -32768, 32767).astype("<i2")
    buffer = io.BytesIO()
    with wave.open(buffer, "wb") as writer:
        writer.setnchannels(1)
        writer.setsampwidth(2)
        writer.setframerate(RATE)
        writer.writeframes(pcm.tobytes())
    path.write_bytes(buffer.getvalue())


def make_recordings() -> None:
    rng = np.random.default_rng(SEED)
    voices = set()
    with tempfile.TemporaryDirectory() as work:
        for file, text, rate, noisy in SENTENCES:
            signal, voice = speak(text, rate, Path(work))
            voices.add(voice)
            write_wav(HERE / file, add_noise(signal, rng) if noisy else signal)
    rows = ["file\ttext", *(f"{file}\t{text}" for file, text, _, _ in SENTENCES)]
    (HERE / "expected.tsv").write_text("\n".join(rows) + "\n", encoding="utf-8", newline="\n")
    print(f"spoken by {sorted(voices)}")


def load_old_transcriber() -> object:
    sys.dont_write_bytecode = True
    for name in ("whisper_ct2_model", "speech_transcriber"):
        module_name = f"backend.assistant.{name}"
        spec = importlib.util.spec_from_file_location(module_name, OLD_GCS / "backend" / "assistant" / f"{name}.py")
        module = importlib.util.module_from_spec(spec)
        sys.modules[module_name] = module
        spec.loader.exec_module(module)
    return sys.modules["backend.assistant.speech_transcriber"]


def words(text: str) -> list[str]:
    return "".join(" " if unicodedata.category(char).startswith("P") else char for char in text).split()


def word_errors(expected: list[str], heard: list[str]) -> int:
    row = list(range(len(heard) + 1))
    for i, want in enumerate(expected):
        diagonal, row[0] = row[0], i + 1
        for j, got in enumerate(heard):
            substitution = diagonal + (want != got)
            diagonal = row[j + 1]
            row[j + 1] = min(substitution, row[j] + 1, row[j + 1] + 1)
    return row[len(heard)]


async def transcribe_async(files: list[str]) -> list[str]:
    # One event loop for every file: the old transcriber frees its slot on the loop that admitted the job.
    module = load_old_transcriber()
    transcriber = module.SpeechTranscriber(MODEL_DIR)
    try:
        return [(await transcriber.transcribe((HERE / file).read_bytes())).text for file in files]
    finally:
        transcriber.close()


def transcribe(files: list[str]) -> list[str]:
    return asyncio.run(transcribe_async(files))


def old_transcripts(jobs: int) -> list[str]:
    """The old pipeline's text for every sentence, with the files spread over `jobs` processes."""
    files = [file for file, _, _, _ in SENTENCES]
    shares = [files[i::jobs] for i in range(jobs)]
    with ProcessPoolExecutor(jobs) as pool:
        heard = dict(zip([f for share in shares for f in share], [t for texts in pool.map(transcribe, shares) for t in texts], strict=True))
    return [heard[file] for file in files]


def transcribe_with_old_pipeline(jobs: int) -> bool:
    rows = ["file\ttext"]
    errors = reference = 0
    digits_ok = True
    for (file, text, _, _), heard in zip(SENTENCES, old_transcripts(jobs), strict=True):
        rows.append(f"{file}\t{heard}")
        want, got = words(text), words(heard)
        errors += word_errors(want, got)
        reference += len(want)
        if re.findall(r"[0-9]+", text) != re.findall(r"[0-9]+", heard):
            digits_ok = False
            print(f"digit run missed: {file}: {text!r} -> {heard!r}")
        print(f"{file}\t{word_errors(want, got)}/{len(want)}\t{text}\t{heard}")
    (HERE / "old_transcripts.tsv").write_text("\n".join(rows) + "\n", encoding="utf-8", newline="\n")
    rate = errors / reference
    print(f"old pipeline word error rate {rate:.3f} ({errors}/{reference})")
    return digits_ok and rate <= MAX_WORD_ERROR_RATE


def main() -> None:
    sys.stdout.reconfigure(encoding="utf-8")
    parser = argparse.ArgumentParser()
    parser.add_argument("--old-only", action="store_true", help="keep the recordings, rerun the old pipeline")
    parser.add_argument("--jobs", type=int, default=1, help="processes for the old pipeline, each with its own model")
    args = parser.parse_args()
    if not args.old_only:
        make_recordings()
    if not transcribe_with_old_pipeline(args.jobs):
        raise SystemExit("the old pipeline does not meet the bound on these recordings; replace the sentence, keep the bound")


if __name__ == "__main__":
    main()
