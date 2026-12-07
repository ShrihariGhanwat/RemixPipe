#!/usr/bin/env python3
"""Generate the reference vectors the Passage Profiles tests compare against.

The vectors come from running the reference implementations themselves, not
from a reading of them:

* Equalizer APO: its filter factory and biquad code
  (references/dsp/equalizer-apo/filters), compiled with eqapo_harness.cpp and
  fed configuration lines. This is the parser and coefficient reference.
* PipeWire: biquad_set from references/dsp/pipewire/spa/plugins/audioconvert/
  biquad.c, compiled with pipewire_harness.c. This is the reference for filters
  at or above Nyquist, which Equalizer APO does not define.
* AutoEq: the Peaking, LowShelf and HighShelf classes of
  references/dsp/autoeq/autoeq/peq.py, the equations every catalogue profile
  was fitted with. Needs numpy and scipy.

Usage (from the repository root):
    python3 crates/usbdac-profiles/scripts/reference/generate_reference_vectors.py

Writes crates/usbdac-profiles/tests/fixtures/reference_vectors.json. Needs a C
and C++ compiler (clang or gcc).
"""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import tempfile
import types
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[3]
DSP = REPO / "references" / "dsp"
OUT = REPO / "crates" / "usbdac-profiles" / "tests" / "fixtures" / "reference_vectors.json"

RATES = [32_000, 44_100, 48_000, 96_000, 192_000, 768_000]

# Configuration lines covering every type, width form and parser rule the
# import implements.
EQAPO_LINES = [
    "Preamp: -6.2 dB",
    "Preamp: -3,5 dB",
    "Filter 1: ON LSC Fc 105 Hz Gain 5.3 dB Q 0.70",
    "Filter 2: ON PK Fc 240 Hz Gain -2.1 dB Q 1.41",
    "Filter 3: ON HSC Fc 8000 Hz Gain -1.5 dB Q 0.70",
    "Filter 4: ON PK Fc 21 Hz Gain 6.7 dB Q 1.100",
    "Filter 5: ON PK Fc 9900 Hz Gain -20.0 dB Q 6.00",
    "Filter 6: ON LSC Fc 20 Hz Gain 12 dB Q 0.4",
    "Filter: ON LS Fc 100 Hz Gain 6 dB Q 0.7",
    "Filter: ON HS Fc 8000 Hz Gain -4 dB Q 0.9",
    "Filter: ON LS Fc 100 Hz Gain 6 dB",
    "Filter: ON HSC Fc 10000 Hz Gain 3 dB",
    "Filter: ON LS 6dB Fc 100 Hz Gain 5 dB",
    "Filter: ON HSC 12dB Fc 8000 Hz Gain -3 dB",
    "Filter: ON HS 9dB Fc 6000 Hz Gain 4 dB",
    "Filter: ON PK Fc 1000 Hz Gain 4 dB BW Oct 1.5",
    "Filter: ON PEQ Fc 2000 Hz Gain -3 dB Q 2",
    "Filter: ON Modal Fc 45 Hz Gain -6 dB Q 8",
    "Filter: ON LP Fc 15000 Hz",
    "Filter: ON HP Fc 30 Hz Q 0.5",
    "Filter: ON LPQ Fc 5000 Hz Q 2",
    "Filter: ON HPQ Fc 80 Hz Q 0.707",
    "Filter: ON BP Fc 500 Hz BW Oct 2",
    "Filter: ON BP Fc 500 Hz",
    "Filter: ON NO Fc 60 Hz",
    "Filter: ON NO Fc 60 Hz Q 10",
    "Filter: ON AP Fc 1000 Hz Q 0.7",
    "Filter: ON PK Fc 1000 Hz Gain -3,5 dB Q 1,41",
    "Filter: ON PK Fc 1.500 Hz Gain 2 dB Q 2",
    "Filter: ON PK Fc 1500.5 Hz Gain 2 dB Q 2",
    "Filter: ON PK Fc 1000 Hz Gain 3 dB Q 1 BW Oct 0.5",
    "Filter: ON LSC Fc 100 Hz Gain 4 dB Q 0.7 BW Oct 2",
    "Filter: ON LP Fc 1000 Hz Gain 6 dB Q 0.7",
    "Filter 3: OFF PK Fc 1000 Hz Gain 3 dB Q 1",
    "Filter 7: ON None",
    "# Filter 8: ON PK Fc 1000 Hz Gain 3 dB Q 1",
    "Filter: ON PK Fc 18000 Hz Gain 3 dB Q 1",
    "Filter: ON LSC Fc 20000 Hz Gain 6 dB Q 0.7",
]

# PipeWire biquad_set cases: (enum biquad_type, freq Hz, rate Hz, Q, gain dB).
# BQ_LOWPASS 1, BQ_HIGHPASS 2, BQ_BANDPASS 3, BQ_LOWSHELF 4, BQ_HIGHSHELF 5,
# BQ_PEAKING 6, BQ_NOTCH 7, BQ_ALLPASS 8.
PIPEWIRE_CASES = [
    (6, 240.0, 48_000, 1.41, -2.1),
    (4, 105.0, 44_100, 0.70, 5.3),
    (5, 8_000.0, 96_000, 0.70, -1.5),
    (1, 15_000.0, 48_000, 0.7071067811865476, 0.0),
    (2, 30.0, 48_000, 0.5, 0.0),
    (3, 500.0, 48_000, 1.0, 0.0),
    (7, 60.0, 48_000, 30.0, 0.0),
    (8, 1_000.0, 48_000, 0.7, 0.0),
]
# Every type at and above Nyquist.
for kind in range(1, 9):
    for freq in (16_000.0, 18_000.0, 40_000.0):
        PIPEWIRE_CASES.append((kind, freq, 32_000, 0.7, 6.0))

# AutoEq filters: (class name, fc, gain, q, fs).
AUTOEQ_CASES = [
    ("Peaking", 240.0, -2.1, 1.41, 44_100),
    ("Peaking", 21.0, 6.7, 1.1, 44_100),
    ("Peaking", 9_900.0, -20.0, 6.0, 48_000),
    ("LowShelf", 105.0, 5.3, 0.7, 44_100),
    ("LowShelf", 20.0, 12.0, 0.4, 192_000),
    ("HighShelf", 10_000.0, -1.5, 0.7, 44_100),
    ("HighShelf", 8_000.0, 4.0, 0.4, 96_000),
]


def compiler(names: list[str]) -> str:
    for name in names:
        found = shutil.which(name)
        if found:
            return found
    raise SystemExit(f"need one of {names}")


def build(work: Path) -> tuple[Path, Path]:
    apo = DSP / "equalizer-apo"
    eqapo = work / "eqapo"
    subprocess.run(
        [compiler(["clang++", "g++"]), "-std=c++17", "-w", "-O0",
         "-include", str(HERE / "stub" / "stdafx.h"),
         "-I", str(HERE / "stub"), "-I", str(apo), "-I", str(apo / "filters"),
         str(HERE / "eqapo_harness.cpp"),
         *(str(apo / "filters" / name) for name in (
             "BiQuad.cpp", "BiQuadFilter.cpp", "BiQuadFilterFactory.cpp",
             "PreampFilter.cpp", "PreampFilterFactory.cpp")),
         "-o", str(eqapo)],
        check=True,
    )
    pw_dir = DSP / "pipewire" / "spa" / "plugins" / "audioconvert"
    pipewire = work / "pipewire"
    subprocess.run(
        [compiler(["clang", "gcc"]), "-w", "-O0", "-I", str(pw_dir),
         str(HERE / "pipewire_harness.c"), str(pw_dir / "biquad.c"), "-lm", "-o", str(pipewire)],
        check=True,
    )
    return eqapo, pipewire


def run_lines(binary: Path, text: str) -> list[dict]:
    result = subprocess.run([str(binary)], input=text, capture_output=True, text=True, check=True)
    return [json.loads(line) for line in result.stdout.splitlines()]


def autoeq_vectors() -> list[dict]:
    # peq.py imports plotting and table helpers it does not need for the
    # coefficients; stand in for them so only numpy and scipy are required.
    for name in ("matplotlib", "matplotlib.pyplot", "matplotlib.ticker", "tabulate"):
        module = types.ModuleType(name)
        module.pyplot = module
        module.ticker = module
        module.tabulate = lambda *args, **kwargs: ""
        sys.modules.setdefault(name, module)
    sys.path.insert(0, str(DSP / "autoeq"))
    from autoeq import peq  # noqa: E402  (reference source, MIT)

    vectors = []
    for name, fc, gain, q, fs in AUTOEQ_CASES:
        cls = getattr(peq, name)
        filt = cls([20.0, 20_000.0], fs, fc=fc, q=q, gain=gain)
        _, a1, a2, b0, b1, b2 = filt.biquad_coefficients()
        # AutoEq returns feedback coefficients with the opposite sign.
        vectors.append({
            "kind": name, "fc": fc, "gain": gain, "q": q, "fs": fs,
            "b": [float(b0), float(b1), float(b2)], "a": [float(-a1), float(-a2)],
        })
    return vectors


def main() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        eqapo, pipewire = build(Path(tmp))
        cases = [(rate, line) for line in EQAPO_LINES for rate in RATES]
        results = run_lines(eqapo, "".join(f"{rate}\t{line}\n" for rate, line in cases))
        eqapo_vectors = [
            {"line": line, **result} for (rate, line), result in zip(cases, results, strict=True)
        ]
        pw_results = run_lines(
            pipewire, "".join(f"{k} {f!r} {r} {q!r} {g!r}\n" for k, f, r, q, g in PIPEWIRE_CASES)
        )
        pipewire_vectors = [
            {"type": k, "freq": f, "rate": r, "q": q, "gain": g, **result}
            for (k, f, r, q, g), result in zip(PIPEWIRE_CASES, pw_results, strict=True)
        ]
    document = {
        "note": "Generated by scripts/reference/generate_reference_vectors.py from the "
                "pinned sources in references/dsp; do not edit by hand.",
        "references": json.loads((DSP / "pins.json").read_text()),
        "eqapo": eqapo_vectors,
        "pipewire": pipewire_vectors,
        "autoeq": autoeq_vectors(),
    }
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(document, indent=1) + "\n")
    print(f"wrote {OUT.relative_to(REPO)}: {len(eqapo_vectors)} Equalizer APO, "
          f"{len(pipewire_vectors)} PipeWire, {len(document['autoeq'])} AutoEq vectors")


if __name__ == "__main__":
    main()
