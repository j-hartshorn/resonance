#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10,<3.14"
# dependencies = [
#     "kokoro-onnx>=0.5",
#     "soundfile>=0.13",
# ]
# ///
"""Generate a synthetic test conversation as one mono WAV per speaker.

Each WAV spans the full conversation timeline (silence while others speak),
so playing them in sample-aligned sync reproduces the conversation: speakers
take turns, then deliberately talk over each other.

    uv run scripts/generate_conversation.py
    cargo run -- --input-file tmp/voices/alice.wav --input-file tmp/voices/bob.wav --input-file tmp/voices/carol.wav
"""

import argparse
import urllib.request
from pathlib import Path

import numpy as np
import soundfile as sf

RELEASE = "https://github.com/thewh1teagle/kokoro-onnx/releases/download/model-files-v1.0"
CACHE_DIR = Path.home() / ".cache" / "resonance" / "kokoro"

SPEAKERS = {
    "alice": ("af_sarah", "en-us"),
    "bob": ("am_michael", "en-us"),
    "carol": ("bf_emma", "en-gb"),
}

BARGE = True
DIALOGUE = [
    ("alice", "Right, we're all here. Can everyone hear me clearly?", not BARGE),
    ("bob", "Loud and clear. Your voice is coming through nicely.", not BARGE),
    ("carol", "Yes, I can hear you both. The connection sounds good today.", not BARGE),
    ("alice", "Good. Let's each say something in turn, so we have clean speech to compare.", not BARGE),
    ("bob", "This is Bob speaking on his own. Nobody else should be talking right now.", not BARGE),
    ("carol", "And this is Carol, taking her turn. Still just one voice at a time.", not BARGE),
    ("alice", "Now for the interesting part. On the count of three, we all speak at once. One, two, three.", not BARGE),
    ("bob", "One, two, three, four, five, six, seven, eight, nine, ten, eleven, twelve.", not BARGE),
    ("carol", "Red, orange, yellow, green, blue, purple, brown, black, white, grey.", BARGE),
    ("alice", "Monday, Tuesday, Wednesday, Thursday, Friday, Saturday, Sunday, Monday again.", BARGE),
    ("alice", "And relax. That's the end of the test recording.", not BARGE),
]

PEAK = 0.35
LEAD_IN_S = 0.3
GAP_S = 0.45
BARGE_FRACTION = 0.25
TAIL_S = 0.3


def fetch(name: str) -> Path:
    dest = CACHE_DIR / name
    if dest.exists():
        return dest
    CACHE_DIR.mkdir(parents=True, exist_ok=True)
    url = f"{RELEASE}/{name}"
    print(f"downloading {url} -> {dest}")
    partial = dest.with_suffix(dest.suffix + ".partial")
    urllib.request.urlretrieve(url, partial)
    partial.rename(dest)
    return dest


def synthesise_dialogue(kokoro) -> tuple[dict[str, list], int, int]:
    placements = {name: [] for name in SPEAKERS}
    sample_rate = None
    timeline_end = 0
    prev_start = prev_len = 0
    for speaker, text, barge in DIALOGUE:
        voice, lang = SPEAKERS[speaker]
        samples, sample_rate = kokoro.create(text, voice=voice, speed=1.0, lang=lang)
        samples = np.asarray(samples, dtype=np.float32)
        peak = np.max(np.abs(samples))
        if peak > 0:
            samples *= PEAK / peak
        if barge:
            start = prev_start + int(BARGE_FRACTION * prev_len)
        elif timeline_end == 0:
            start = int(LEAD_IN_S * sample_rate)
        else:
            start = timeline_end + int(GAP_S * sample_rate)
        placements[speaker].append((start, samples))
        timeline_end = max(timeline_end, start + len(samples))
        prev_start, prev_len = start, len(samples)
    return placements, sample_rate, timeline_end


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out-dir", type=Path, default=Path("tmp/voices"))
    out_dir = parser.parse_args().out_dir

    from kokoro_onnx import Kokoro

    kokoro = Kokoro(str(fetch("kokoro-v1.0.onnx")), str(fetch("voices-v1.0.bin")))
    placements, sample_rate, timeline_end = synthesise_dialogue(kokoro)

    length = timeline_end + int(TAIL_S * sample_rate)
    out_dir.mkdir(parents=True, exist_ok=True)
    for speaker, utterances in placements.items():
        track = np.zeros(length, dtype=np.float32)
        for start, samples in utterances:
            track[start : start + len(samples)] += samples
        path = out_dir / f"{speaker}.wav"
        sf.write(path, track, sample_rate, subtype="FLOAT")
        print(f"wrote {path} ({length / sample_rate:.1f}s, peak {np.max(np.abs(track)):.2f})")

    files = " ".join(f"--input-file {out_dir / name}.wav" for name in placements)
    print(f"\ncargo run -- {files}")


if __name__ == "__main__":
    main()
