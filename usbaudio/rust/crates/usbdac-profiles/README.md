# usbdac-profiles

**Passage Profiles** is the personalisation layer that sits immediately before the
usbdac driver. It ships a searchable catalogue of AutoEq headphone corrections,
stores the listener's profile as a versioned document, and applies it to PCM
frames without changing the driver's buffer, counters or USB behaviour.

Status: implemented in the prototype. The Rust crate, catalogue, DSP, JNI bridge
and Kotlin `dev.passage.profiles` package are in place and tested on the JVM.
The full catalogue and a physical-device run remain blocked on the licence review.
See [`docs/design/passage-profiles-lld.md`](../../docs/design/passage-profiles-lld.md).

## What it does

- `Catalog::embedded()` — the 6,033 recommended AutoEq models in a 1.52 MB
  binary. Search by name, browse, or look up a stable id. The unit tests use the
  three-profile fixture in `tests/fixtures/catalog.bin`.
- `PassageProfile` — the app-owned `usbdac.profiles/v1` document. Today it has a
  `headphoneCorrection` stage; the stage list is the extension point for hearing
  compensation, crossfeed, loudness and per-DAC settings. The correction stage
  also carries AutoEq's bass boost (105 Hz), treble boost (10 kHz) and a per-band
  max-gain ceiling.
- `ProfileProcessor` — ten biquads per channel in `f64`, a rate-aware headroom
  guard, saturation counting, and byte-for-byte identity when the profile is
  disabled.
- `ProfileCurve` — the correction graph an app draws, computed from the exact
  biquads that run, including the boosts and preamp. Apps render it; no image
  assets are shipped.

It does not store profiles, download data, open files, touch USB, or decide what
"bit-perfect" means for the app. The transport still owns that verdict.

## Use

```rust
use usbdac_profiles::{Catalog, PassageProfile, PcmFormat, ProfileProcessor, SampleEncoding};

let catalog = Catalog::embedded();
let profile = PassageProfile::from_json(r#"{
    "schema": "usbdac.profiles/v1",
    "enabled": true,
    "stages": [{
        "type": "headphoneCorrection",
        "profile": "oratory1990/over-ear/Sennheiser HD 650",
        "bassBoostDb": 3.0,
        "trebleBoostDb": -1.5,
        "maxGainDb": 6.0
    }]
}"#)?;

let format = PcmFormat::new(48_000, 2, 16, 2, SampleEncoding::SignedInt)?;
let mut processor = ProfileProcessor::new(catalog, &profile, format)?;
processor.process(&mut pcm_bytes); // interleaved, little-endian, left-justified

let graph = processor.curve(128); // frequencies, magnitude, output, preamp
```

## Catalogue

The checked-in test fixture is built from three real AutoEq profiles:

```sh
python3 scripts/build_catalog.py --profiles tests/fixtures/profiles \
    --out tests/fixtures/catalog.bin --version fixture
```

The full catalogue is built from a pinned AutoEq checkout:

```sh
python3 scripts/build_catalog.py --autoeq /path/to/AutoEq \
    --out assets/catalog.bin --version auto
```

At AutoEq `7ae0f56d5307` this produced 6,033 profiles, 1,519,974 bytes, SHA-256
`675fb890539c9859525ba0e7e5afb52bd36852d68a5769ae09667ceb78dc6a8f`. The
working tree contains that asset for evaluation; CI should regenerate it from
the pinned commit and compare the hash. Release distribution is blocked on the
measurement-data licence review described below.

## Test and measure

```sh
cargo test -p usbdac-profiles
cargo run -q --release -p usbdac-profiles --example catalog_stats -- <catalog.bin> hd650
cargo run -q --release -p usbdac-profiles --example bench_processing
cargo run -q -p usbdac-profiles --example curve_svg -- /tmp/hd650.svg 3 -1.5 6
```

## Data licence

The correction parameters are derived from [AutoEq](https://github.com/jaakkopasanen/AutoEq),
MIT, Copyright (c) 2018-2022 Jaakko Pasanen. See [`NOTICE`](NOTICE). The
measurements originate with oratory1990, crinacle, Rtings, Innerfidelity and
others; their terms differ from AutoEq's code licence. Do not ship the full
catalogue before legal review of redistributing derived filters.
