#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10,<3.14"
# dependencies = [
#     "h5py",
#     "numpy",
#     "soundfile",
# ]
# ///
"""Extract five BRIR pairs from the bbcrd-brirs SOFA file into vendored WAVs: uv run scripts/extract_brirs.py [sofa-path]"""

import argparse
import hashlib
import io
import sys
from pathlib import Path

import h5py
import numpy as np
import soundfile as sf

SOURCE_URL = "http://data.bbcarp.org.uk/bbcrd-brirs/sofa/bbcrdlr_all_speakers.sofa"
DEFAULT_SOFA = Path.home() / ".cache" / "resonance" / "bbcrdlr_all_speakers.sofa"
EXPECTED_SIZE = 674116862
EXPECTED_SHA256 = "42fcadd1c322d352556cc92b61a5c5339d7b52c9ac63ac96c2dfec06a19cd53f"
UPSTREAM_COMMIT = "c88a293ed81f4aa820bcbc4138f951552819e001"

SAMPLE_RATE = 48000
IR_SAMPLES = 16384
ANGLE_TOL = 0.5
ONSET_FRACTION = 0.1

OUTPUT_DIR = Path(__file__).resolve().parents[1] / "assets" / "brir"
SFC_SET_ADD_PEAK_CHUNK = 0x1050

# target azimuth (deg), seat label, output filename; positive azimuth = listener's left
TARGETS = [
    (-30.0, "R30°", "M-030.wav"),
    (30.0, "L30°", "M+030.wav"),
    (-60.0, "R60°", "M-060.wav"),
    (60.0, "L60°", "M+060.wav"),
    (0.0, "0°", "M+000.wav"),
]


def die(message: str) -> None:
    print(f"error: {message}", file=sys.stderr)
    sys.exit(1)


def text_attr(dataset, name: str) -> str:
    return bytes(dataset.attrs[name]).decode("ascii")


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def verify_source(path: Path) -> str:
    if not path.exists():
        print(f"error: SOFA file not found: {path}", file=sys.stderr)
        print(f"source: {SOURCE_URL}", file=sys.stderr)
        print(
            f"fetch it (674 MB, one-off) with:\n  mkdir -p {path.parent} && curl -o {path} {SOURCE_URL}",
            file=sys.stderr,
        )
        sys.exit(1)
    size = path.stat().st_size
    if size != EXPECTED_SIZE:
        die(f"size mismatch: expected {EXPECTED_SIZE} bytes, found {size}")
    actual = sha256_file(path)
    if actual != EXPECTED_SHA256:
        die(f"SHA-256 mismatch: expected {EXPECTED_SHA256}, found {actual}")
    return actual


def find_emitter(azimuths, elevations, target_az: float) -> int:
    matches = np.where(
        (np.abs(azimuths - target_az) <= ANGLE_TOL) & (np.abs(elevations) <= ANGLE_TOL)
    )[0]
    if len(matches) != 1:
        die(f"expected exactly one emitter at azimuth {target_az:+.0f}deg elevation 0deg; found {len(matches)}")
    return int(matches[0])


def find_head_orientation(view) -> int:
    if not np.all(np.isfinite(view)) or np.any(np.linalg.norm(view, axis=1) == 0.0):
        die("ListenerView contains a non-finite or zero-length view vector")
    azimuth = np.degrees(np.arctan2(view[:, 1], view[:, 0]))
    elevation = np.degrees(np.arctan2(view[:, 2], np.hypot(view[:, 0], view[:, 1])))
    matches = np.where((np.abs(azimuth) <= ANGLE_TOL) & (np.abs(elevation) <= ANGLE_TOL))[0]
    if len(matches) != 1:
        die(f"expected exactly one measurement at head orientation 0deg; found {len(matches)}")
    return int(matches[0])


def left_receiver(receiver_pos) -> int:
    y = receiver_pos[:, 1, 0]
    order = np.argsort(y)
    if y[order[-1]] == y[order[0]]:
        die("ReceiverPosition is ambiguous: cannot determine the left ear from the y axis")
    return int(order[-1])


def onset(channel) -> int:
    peak = float(np.max(np.abs(channel)))
    if peak == 0.0:
        die("degenerate IR channel: peak amplitude is zero")
    return int(np.argmax(np.abs(channel) >= ONSET_FRACTION * peak))


def check_mirror(target_az: float, left, right) -> None:
    left_onset, right_onset = onset(left), onset(right)
    left_energy, right_energy = float(np.sum(left ** 2)), float(np.sum(right ** 2))
    detail = f"onset L={left_onset} R={right_onset} energy L={left_energy:.5f} R={right_energy:.5f}"
    if target_az > 0:
        if not (left_onset < right_onset and left_energy > right_energy):
            die(f"mirror check failed at {target_az:+.0f}deg: left seat needs left ear earlier and louder ({detail})")
    else:
        if not (right_onset < left_onset and right_energy > left_energy):
            die(f"mirror check failed at {target_az:+.0f}deg: right seat needs right ear earlier and louder ({detail})")


def render_wav_bytes(stereo) -> bytes:
    buffer = io.BytesIO()
    handle = sf.SoundFile(
        buffer, mode="w", samplerate=SAMPLE_RATE, channels=2, format="WAV", subtype="FLOAT"
    )
    # libsndfile writes a PEAK chunk carrying a wall-clock timestamp; disable it for byte-identical output.
    sf._snd.sf_command(handle._file, SFC_SET_ADD_PEAK_CHUNK, sf._ffi.NULL, 0)
    handle.write(stereo)
    handle.close()
    return buffer.getvalue()


def root_attr(sofa, name: str) -> str:
    value = sofa.attrs[name]
    return bytes(value).decode("utf-8") if isinstance(value, bytes) else str(value)


def build_notice(seats, source_sha: str, embedded_license: str) -> str:
    lines = [
        "BRIR impulse responses vendored under assets/brir/",
        "",
        "Extracted from the BBC R&D / University of Salford bbcrd-brirs dataset,",
        "licensed CC BY-SA 4.0 (https://creativecommons.org/licenses/by-sa/4.0/).",
        "",
        "Source SOFA file:",
        f"  URL:     {SOURCE_URL}",
        f"  Bytes:   {EXPECTED_SIZE}",
        f"  SHA-256: {source_sha}",
        f"  Upstream repo commit: {UPSTREAM_COMMIT}",
        "",
        "The source file's embedded License attribute reads:",
        f"  {embedded_license}",
        "The upstream repository at the pinned commit licenses the dataset",
        "CC BY-SA 4.0 (LICENSE and README); that repository licence is taken",
        "as governing.",
        "",
        "Extracted at head orientation 0 degrees. Positive azimuth is the listener's",
        "left. Emitter positions and receiver (ear) order are read from the file's",
        "metadata, not from labels. WAV channel 1 is the left ear; 32-bit float",
        f"stereo, {SAMPLE_RATE} Hz, {IR_SAMPLES} frames.",
        "",
        "Emitter -> seat mapping (azimuth, elevation as read from the file):",
    ]
    for seat in seats:
        lines.append(
            f"  {seat['filename']:<9}  seat {seat['label']:<5}  az={seat['az']:+8.3f}  el={seat['el']:+8.3f}"
        )
    lines.append("")
    lines.append("Vendored WAV SHA-256:")
    for seat in seats:
        lines.append(f"  {seat['filename']:<9}  {seat['wav_sha']}")
    lines.append("")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("sofa_path", nargs="?", default=str(DEFAULT_SOFA))
    sofa_path = Path(parser.parse_args().sofa_path).expanduser()

    source_sha = verify_source(sofa_path)

    with h5py.File(sofa_path, "r") as sofa:
        rate = float(sofa["Data.SamplingRate"][0])
        if rate != SAMPLE_RATE:
            die(f"Data.SamplingRate is {rate}, expected {SAMPLE_RATE}")
        ir = sofa["Data.IR"]
        if ir.shape[-1] != IR_SAMPLES:
            die(f"Data.IR has {ir.shape[-1]} samples, expected {IR_SAMPLES}")

        emitter_ds = sofa["EmitterPosition"]
        etype = text_attr(emitter_ds, "Type")
        eunits = text_attr(emitter_ds, "Units")
        if etype != "spherical" or not eunits.lower().startswith("degree, degree"):
            die(f"EmitterPosition is not spherical degrees: Type={etype!r} Units={eunits!r}")
        emitter_pos = emitter_ds[:]
        azimuths = emitter_pos[:, 0, 0]
        elevations = emitter_pos[:, 1, 0]

        embedded_license = root_attr(sofa, "License")
        view_ds = sofa["ListenerView"]
        vtype = text_attr(view_ds, "Type")
        if vtype != "cartesian":
            die(f"ListenerView Type is not cartesian: {vtype!r}")
        head_m = find_head_orientation(view_ds[:])

        left_idx = left_receiver(sofa["ReceiverPosition"][:])
        right_idx = 1 - left_idx if ir.shape[1] == 2 else None
        if right_idx is None:
            die(f"expected 2 receivers, found {ir.shape[1]}")

        seats = []
        for target_az, label, filename in TARGETS:
            emitter = find_emitter(azimuths, elevations, target_az)
            left = ir[head_m, left_idx, emitter, :].astype(np.float32)
            right = ir[head_m, right_idx, emitter, :].astype(np.float32)
            seats.append(
                {
                    "label": label,
                    "filename": filename,
                    "emitter": emitter,
                    "az": float(azimuths[emitter]),
                    "el": float(elevations[emitter]),
                    "stereo": np.stack([left, right], axis=1),
                }
            )

    for target_az, seat in zip((t[0] for t in TARGETS), seats):
        if target_az != 0.0:
            check_mirror(target_az, seat["stereo"][:, 0], seat["stereo"][:, 1])

    for seat in seats:
        seat["wav_bytes"] = render_wav_bytes(seat["stereo"])
        seat["wav_sha"] = hashlib.sha256(seat["wav_bytes"]).hexdigest()

    notice = build_notice(seats, source_sha, embedded_license)

    OUTPUT_DIR.mkdir(parents=True, exist_ok=True)
    for seat in seats:
        (OUTPUT_DIR / seat["filename"]).write_bytes(seat["wav_bytes"])
    (OUTPUT_DIR / "NOTICE").write_bytes(notice.encode("utf-8"))

    print(f"verified source SHA-256: {source_sha}")
    print("emitter -> seat mapping (head orientation 0deg):")
    for seat in seats:
        print(
            f"  {seat['filename']:<9}  seat {seat['label']:<5}  az={seat['az']:+8.3f}  el={seat['el']:+8.3f}  (E{seat['emitter']})"
        )
    print(f"wrote {len(seats)} WAVs + NOTICE to {OUTPUT_DIR}")


if __name__ == "__main__":
    main()
