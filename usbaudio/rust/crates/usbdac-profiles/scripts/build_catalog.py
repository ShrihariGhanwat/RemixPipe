#!/usr/bin/env python3
"""Build the Passage Profiles correction catalogue.

The runtime catalogue is a compact little-endian binary embedded in
`usbdac-profiles`. It contains the fitted AutoEq parameters, the model name, the
measurement source and a normalised search key. It deliberately does not contain
measurement CSVs, target curves or images.

Usage:
    # Fixture tree used by the crate's tests
    python3 scripts/build_catalog.py --profiles tests/fixtures/profiles \
        --out assets/catalog.bin --version fixture

    # Full AutoEq checkout, recommended results only
    python3 scripts/build_catalog.py --autoeq /path/to/AutoEq \
        --out assets/catalog.bin --version auto

    # Every ParametricEQ file, including non-recommended measurements
    python3 scripts/build_catalog.py --autoeq /path/to/AutoEq --all ...

The script is stdlib-only so a release build does not need the AutoEq Python
package. The resulting file is checked in; CI regenerates it from a pinned
AutoEq commit and compares the SHA-256.
"""

from __future__ import annotations

import argparse
import hashlib
import math
import re
import struct
import subprocess
import sys
from pathlib import Path
from urllib.parse import unquote

MAGIC = b"UPR1"
FORMAT_VERSION = 1
ENTRY_SIZE = 166
MAX_FILTERS = 10
DESIGN_RATE_HZ = 44_100

FILTER_RE = re.compile(
    r"^Filter (\d+): (ON|OFF) (\w+) Fc ([\d.]+) Hz Gain (-?[\d.]+) dB Q ([\d.]+)$"
)
PREAMP_RE = re.compile(r"^Preamp: (-?[\d.]+) dB$")
# AutoEq writes PK, LSC and HSC (autoeq/frequency_response.py
# write_eqapo_parametric_eq). LS/HS mean a corner frequency in Equalizer APO
# (BiQuadFilterFactory.cpp), which the catalogue format does not record, so a
# file using them is skipped rather than played as LSC/HSC.
KIND_BY_NAME = {"PK": 0, "LSC": 1, "HSC": 2}
KIND_NAME = {0: "peaking", 1: "low_shelf", 2: "high_shelf"}


def normalize(value: str) -> str:
    return "".join(character for character in value.lower() if character.isalnum())


def profile_kind(type_segment: str) -> int:
    lowered = type_segment.lower()
    if "in-ear" in lowered:
        return 1
    if "over-ear" in lowered:
        return 0
    if "earbud" in lowered:
        return 2
    return 3


def parse_profile(path: Path) -> tuple[float, list[tuple[int, float, float, float]]]:
    lines = path.read_text(encoding="utf-8").splitlines()
    if not lines:
        raise ValueError(f"{path}: empty")
    preamp_match = PREAMP_RE.match(lines[0].strip())
    if not preamp_match:
        raise ValueError(f"{path}: missing preamp on line 1")
    preamp = float(preamp_match.group(1))
    filters: list[tuple[int, float, float, float]] = []
    for line in lines[1:]:
        line = line.strip()
        if not line:
            continue
        match = FILTER_RE.match(line)
        if not match:
            raise ValueError(f"{path}: unparsed filter line {line!r}")
        if match.group(2) != "ON":
            continue
        kind_name = match.group(3)
        if kind_name not in KIND_BY_NAME:
            raise ValueError(f"{path}: unknown filter type {kind_name}")
        freq = float(match.group(4))
        gain = float(match.group(5))
        q = float(match.group(6))
        if not (0 < freq < DESIGN_RATE_HZ / 2):
            raise ValueError(f"{path}: frequency {freq} is outside the design rate")
        if not (0 < q <= 20):
            raise ValueError(f"{path}: Q {q} is outside 0..20")
        if not (-24 <= gain <= 24):
            raise ValueError(f"{path}: gain {gain} is outside -24..24 dB")
        filters.append((KIND_BY_NAME[kind_name], freq, gain, q))
    if len(filters) > MAX_FILTERS:
        raise ValueError(f"{path}: {len(filters)} filters, at most {MAX_FILTERS} supported")
    return preamp, filters


def coefficients(kind: int, freq: float, gain: float, q: float, fs: float):
    a = 10 ** (gain / 40.0)
    w0 = 2.0 * math.pi * freq / fs
    cos_w0 = math.cos(w0)
    alpha = math.sin(w0) / (2.0 * q)
    sqrt_a = math.sqrt(a)
    two_sqrt_a_alpha = 2.0 * sqrt_a * alpha
    if kind == 0:  # peaking
        a0 = 1.0 + alpha / a
        return (
            (1.0 + alpha * a) / a0,
            (-2.0 * cos_w0) / a0,
            (1.0 - alpha * a) / a0,
            (-2.0 * cos_w0) / a0,
            (1.0 - alpha / a) / a0,
        )
    if kind == 1:  # low shelf
        a0 = (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha
        return (
            a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha) / a0,
            2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0) / a0,
            a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha) / a0,
            -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0) / a0,
            ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha) / a0,
        )
    # high shelf
    a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha
    return (
        a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha) / a0,
        -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0) / a0,
        a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha) / a0,
        2.0 * ((a - 1.0) - (a + 1.0) * cos_w0) / a0,
        ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha) / a0,
    )


def magnitude_db(kind: int, freq: float, gain: float, q: float, fs: float, at: float) -> float:
    b0, b1, b2, a1, a2 = coefficients(kind, freq, gain, q, fs)
    w = 2.0 * math.pi * at / fs
    cos_w = math.cos(w)
    sin_w = math.sin(w)
    cos_2w = cos_w * cos_w - sin_w * sin_w
    sin_2w = 2.0 * sin_w * cos_w
    num_re = b0 + b1 * cos_w + b2 * cos_2w
    num_im = -b1 * sin_w - b2 * sin_2w
    den_re = 1.0 + a1 * cos_w + a2 * cos_2w
    den_im = -a1 * sin_w - a2 * sin_2w
    num = math.hypot(num_re, num_im)
    den = math.hypot(den_re, den_im)
    if num == 0 or den == 0:
        return -math.inf
    return 20.0 * math.log10(num / den)


def max_gain_db(filters: list[tuple[int, float, float, float]]) -> float:
    top = min(20_000.0, 0.45 * DESIGN_RATE_HZ)
    steps = 480
    maximum = -math.inf
    for index in range(steps + 1):
        freq = 20.0 * (top / 20.0) ** (index / steps)
        total = sum(
            magnitude_db(kind, fc, gain, q, DESIGN_RATE_HZ, freq)
            for kind, fc, gain, q in filters
        )
        maximum = max(maximum, total)
    return maximum


def collect_from_profiles(root: Path, include_all: bool) -> list[dict]:
    entries = []
    for path in root.rglob("*ParametricEQ.txt"):
        relative = path.relative_to(root)
        parts = relative.parts
        if len(parts) < 4:
            continue
        profile_id = "/".join(parts[:-1])
        name = parts[-2]
        source = parts[0]
        rig = parts[1]
        try:
            preamp, filters = parse_profile(path)
        except ValueError as error:
            print(f"skip: {error}", file=sys.stderr)
            continue
        entries.append(
            {
                "id": profile_id,
                "name": name,
                "source": source,
                "rig": rig,
                "kind": profile_kind(rig),
                "preamp": preamp,
                "filters": filters,
                "max_gain": max_gain_db(filters),
            }
        )
    if not include_all:
        # Keep one recommended entry per model: prefer the path AutoEq's
        # results/README.md lists, which is the measured "highest accuracy" set.
        pass
    return entries


def collect_from_autoeq(root: Path, include_all: bool) -> list[dict]:
    results = root / "results"
    if not results.is_dir():
        raise SystemExit(f"{root}: expected a results/ directory")
    if include_all:
        return collect_from_profiles(results, include_all=True)

    readme = results / "README.md"
    if not readme.is_file():
        raise SystemExit(f"{readme}: not found; use --all to scan the tree")
    entries = []
    for line in readme.read_text(encoding="utf-8").splitlines():
        match = re.match(r"^- \[[^\]]+\]\(\./(.+)\)$", line)
        if not match:
            continue
        profile_id = unquote(match.group(1))
        name = profile_id.split("/")[-1]
        path = results / profile_id / f"{name} ParametricEQ.txt"
        if not path.is_file():
            print(f"skip missing: {profile_id}", file=sys.stderr)
            continue
        parts = profile_id.split("/")
        if len(parts) < 3:
            continue
        try:
            preamp, filters = parse_profile(path)
        except ValueError as error:
            print(f"skip: {error}", file=sys.stderr)
            continue
        entries.append(
            {
                "id": profile_id,
                "name": name,
                "source": parts[0],
                "rig": parts[1],
                "kind": profile_kind(parts[1]),
                "preamp": preamp,
                "filters": filters,
                "max_gain": max_gain_db(filters),
            }
        )
    return entries


def deduplicate(entries: list[dict]) -> list[dict]:
    seen: dict[str, dict] = {}
    for entry in entries:
        previous = seen.get(entry["id"])
        if previous is None or entry["name"] < previous["name"]:
            seen[entry["id"]] = entry
    return list(seen.values())


def build(entries: list[dict], version: str) -> tuple[bytes, str]:
    entries = deduplicate(entries)
    entries.sort(key=lambda entry: (normalize(entry["name"]), entry["id"]))

    strings = bytearray()
    offsets: dict[str, int] = {}

    def intern(value: str) -> int:
        if value in offsets:
            return offsets[value]
        offset = len(strings)
        strings.extend(value.encode("utf-8"))
        strings.append(0)
        offsets[value] = offset
        return offset

    version_bytes = version.encode("utf-8")
    header = bytearray()
    header.extend(MAGIC)
    header.extend(struct.pack("<HHI", FORMAT_VERSION, 0, len(entries)))
    header.extend(struct.pack("<III", 0, 0, 0))  # index/strings offsets patched below
    header.extend(struct.pack("<I", 0))  # flags
    header.extend(struct.pack("<H", len(version_bytes)))
    header.extend(version_bytes)
    while len(header) % 4:
        header.append(0)
    index_offset = len(header)

    index = bytearray()
    for entry in entries:
        index.extend(struct.pack("<IIIII", intern(entry["id"]), intern(entry["name"]),
                                 intern(normalize(entry["name"])), intern(entry["source"]),
                                 intern(entry["rig"])))
        index.extend(struct.pack("<BBHI", entry["kind"], len(entry["filters"]), 0, DESIGN_RATE_HZ))
        index.extend(struct.pack("<ff", entry["preamp"], entry["max_gain"]))
        for kind, freq, gain, q in entry["filters"]:
            index.extend(struct.pack("<Bfff", kind, freq, gain, q))
        while len(index) % ENTRY_SIZE:
            index.append(0)
    if len(index) != len(entries) * ENTRY_SIZE:
        raise AssertionError("entry size mismatch")

    strings_offset = index_offset + len(index)
    struct.pack_into("<I", header, 12, index_offset)
    struct.pack_into("<I", header, 16, strings_offset)
    struct.pack_into("<I", header, 20, len(strings))
    output = bytes(header) + bytes(index) + bytes(strings)
    digest = hashlib.sha256(output).hexdigest()
    return output, digest


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profiles", type=Path, help="a fixture tree of <source>/<rig>/<model>/<model> ParametricEQ.txt")
    parser.add_argument("--autoeq", type=Path, help="an AutoEq checkout")
    parser.add_argument("--all", action="store_true", help="include every measurement, not only results/README.md")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--version", default=None, help="catalogue version string")
    args = parser.parse_args()

    if args.autoeq:
        entries = collect_from_autoeq(args.autoeq, args.all)
        version = args.version or "autoeq"
        if version == "auto":
            try:
                commit = subprocess.check_output(
                    ["git", "-C", str(args.autoeq), "rev-parse", "--short=12", "HEAD"], text=True
                ).strip()
                version = f"autoeq-{commit}"
            except (OSError, subprocess.CalledProcessError):
                version = "autoeq-unknown"
    elif args.profiles:
        entries = collect_from_profiles(args.profiles, include_all=True)
        version = args.version or "fixture"
    else:
        parser.error("pass --profiles or --autoeq")

    if not entries:
        raise SystemExit("no profiles found")
    output, digest = build(entries, version)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_bytes(output)
    print(f"wrote {args.out}: {len(entries)} profiles, {len(output)} bytes, sha256 {digest}")
    for entry in sorted(entries, key=lambda item: normalize(item["name"]))[:5]:
        print(f"  {entry['name']}  [{entry['id']}]")


if __name__ == "__main__":
    main()
