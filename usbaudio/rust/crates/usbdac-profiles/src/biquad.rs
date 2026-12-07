//! Biquad filters for Passage Profiles.
//!
//! Every coefficient formula here is the RBJ Audio EQ Cookbook form
//! (`references/dsp/rbj/Audio-EQ-Cookbook.txt`), computed the way Equalizer
//! APO computes it (`references/dsp/equalizer-apo/filters/BiQuad.cpp`
//! `BiQuad::BiQuad`). AutoEq fits its profiles with the same equations
//! (`references/dsp/autoeq/autoeq/peq.py` `Peaking`, `LowShelf`, `HighShelf`
//! `biquad_coefficients`), so the shipped catalogue plays as it was designed.
//!
//! Two rules come from Equalizer APO rather than the cookbook:
//!
//! * The width of a shelf can be a Q, a slope S, or the 0.9 default; a peaking
//!   or band filter can use a bandwidth in octaves (`BiQuad.cpp` alpha forms).
//! * `LS`/`HS` with a Q or slope give a corner frequency, which Equalizer APO
//!   moves to the cookbook's midpoint frequency before designing the filter
//!   (`BiQuadFilter.cpp` `BiQuadFilter::initialize`, "frequency adjustment for
//!   DCX2496"). `LSC`/`HSC`, which AutoEq writes, use Fc as given.
//!
//! Equalizer APO does not define a filter at or above Nyquist: its formula is
//! used with `w0 >= pi`. Passage follows PipeWire there
//! (`references/dsp/pipewire/spa/plugins/audioconvert/biquad.c`): each type
//! becomes the limit of its transfer function, for example a peaking filter at
//! Nyquist is flat and a low shelf at Nyquist is its full gain everywhere.
//!
//! The processor runs transposed direct form II with `f64` coefficients and
//! state for every stream depth, including 32-bit float. PipeWire keeps both in
//! `float`, which leaves a 20 Hz shelf at 192 kHz about 0.01 dB off its design;
//! `f64` matches it (`tests/equalizer.rs`).

/// The filter shapes of Equalizer APO's `Filter:` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FilterKind {
    /// `PK`, `PEQ`, `Modal`: peaking.
    Peaking,
    /// `LSC` (centre) or `LS` (corner): low shelf.
    LowShelf,
    /// `HSC` (centre) or `HS` (corner): high shelf.
    HighShelf,
    /// `LP`, `LPQ`: second-order low-pass.
    LowPass,
    /// `HP`, `HPQ`: second-order high-pass.
    HighPass,
    /// `BP`: band-pass with 0 dB peak gain.
    BandPass,
    /// `NO`: notch.
    Notch,
    /// `AP`: all-pass.
    AllPass,
}

impl FilterKind {
    /// Stable lower-case name used in diagnostics and the JNI bridge.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Peaking => "peaking",
            Self::LowShelf => "low_shelf",
            Self::HighShelf => "high_shelf",
            Self::LowPass => "low_pass",
            Self::HighPass => "high_pass",
            Self::BandPass => "band_pass",
            Self::Notch => "notch",
            Self::AllPass => "all_pass",
        }
    }

    /// Whether the filter has a gain parameter. Equalizer APO ignores a gain
    /// on the others (`BiQuadFilterFactory.cpp`).
    pub const fn uses_gain(self) -> bool {
        matches!(self, Self::Peaking | Self::LowShelf | Self::HighShelf)
    }

    /// Whether the filter is a shelf, which can take a slope and a corner
    /// frequency.
    pub const fn is_shelf(self) -> bool {
        matches!(self, Self::LowShelf | Self::HighShelf)
    }
}

/// How wide a filter is: the three alpha forms of `BiQuad.cpp`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Width {
    /// Quality factor: `alpha = sin(w0) / (2 Q)`.
    Q(f64),
    /// Shelf slope S, 1.0 being the steepest monotonic shelf:
    /// `alpha = sin(w0) / 2 * sqrt((A + 1/A) (1/S - 1) + 2)`.
    Slope(f64),
    /// Bandwidth in octaves, for every filter except shelves:
    /// `alpha = sin(w0) sinh(ln2 / 2 * BW * w0 / sin(w0))`.
    Octaves(f64),
}

impl Width {
    /// The numeric value, whatever the form.
    pub const fn value(self) -> f64 {
        match self {
            Self::Q(value) | Self::Slope(value) | Self::Octaves(value) => value,
        }
    }
}

/// One filter band.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Filter {
    pub kind: FilterKind,
    /// Centre, corner or cutoff frequency in Hz, as written.
    pub freq_hz: f64,
    /// Gain in dB at the centre (peaking) or in the shelf plateau. Zero for
    /// the filter types without a gain.
    pub gain_db: f64,
    pub width: Width,
    /// Equalizer APO `LS`/`HS` with a Q or slope: `freq_hz` is a corner
    /// frequency and is moved to the cookbook's midpoint before the design.
    /// Always false for `LSC`/`HSC` and for every non-shelf.
    pub corner_frequency: bool,
}

impl Filter {
    /// A peaking filter with a Q, as AutoEq writes `PK`.
    pub const fn peaking(freq_hz: f64, gain_db: f64, q: f64) -> Self {
        Self {
            kind: FilterKind::Peaking,
            freq_hz,
            gain_db,
            width: Width::Q(q),
            corner_frequency: false,
        }
    }

    /// A low shelf with a Q at its midpoint frequency, as AutoEq writes `LSC`.
    pub const fn low_shelf(freq_hz: f64, gain_db: f64, q: f64) -> Self {
        Self {
            kind: FilterKind::LowShelf,
            freq_hz,
            gain_db,
            width: Width::Q(q),
            corner_frequency: false,
        }
    }

    /// A high shelf with a Q at its midpoint frequency, as AutoEq writes `HSC`.
    pub const fn high_shelf(freq_hz: f64, gain_db: f64, q: f64) -> Self {
        Self {
            kind: FilterKind::HighShelf,
            freq_hz,
            gain_db,
            width: Width::Q(q),
            corner_frequency: false,
        }
    }

    /// The Q, for filters described by one.
    pub const fn q(&self) -> Option<f64> {
        match self.width {
            Width::Q(q) => Some(q),
            _ => None,
        }
    }

    /// Magnitude response at `freq_hz` for a filter running at `sample_rate_hz`,
    /// in dB. Used for the headroom guard and the UI curve.
    pub fn magnitude_db(&self, sample_rate_hz: u32, freq_hz: f64) -> f64 {
        let coefficients = Coefficients::new(self, f64::from(sample_rate_hz));
        coefficients.magnitude_db(f64::from(sample_rate_hz), freq_hz)
    }

    /// Checks that the filter can be designed: positive finite parameters, a
    /// width form the type accepts, and (for shelves given a slope or a corner
    /// frequency) a combination for which Equalizer APO's equations are real.
    pub fn validate(&self) -> std::result::Result<(), String> {
        if !self.freq_hz.is_finite() || self.freq_hz <= 0.0 {
            return Err(format!(
                "frequency must be positive, found {}",
                self.freq_hz
            ));
        }
        if !self.gain_db.is_finite() {
            return Err(format!("gain must be finite, found {}", self.gain_db));
        }
        let width = self.width.value();
        if !width.is_finite() || width <= 0.0 {
            return Err(format!("width must be positive, found {width}"));
        }
        match self.width {
            Width::Slope(_) if !self.kind.is_shelf() => {
                return Err(format!(
                    "a slope applies to shelves only, not {}",
                    self.kind.code()
                ));
            }
            Width::Octaves(_) if self.kind.is_shelf() => {
                return Err("a bandwidth in octaves does not apply to shelves".to_string());
            }
            _ => {}
        }
        if self.corner_frequency && !self.kind.is_shelf() {
            return Err(format!(
                "a corner frequency applies to shelves only, not {}",
                self.kind.code()
            ));
        }
        if self.kind.is_shelf() {
            let a = 10f64.powf(self.gain_db / 40.0);
            if let Width::Slope(s) = self.width {
                let radicand = (a + 1.0 / a) * (1.0 / s - 1.0) + 2.0;
                if radicand <= 0.0 {
                    return Err(format!(
                        "slope {s} is too steep for a {} dB shelf",
                        self.gain_db
                    ));
                }
            }
            if self.corner_frequency {
                let s = corner_slope(self.width, a);
                if !s.is_finite() || s <= 0.0 {
                    return Err(format!(
                        "this Q has no corner-frequency equivalent at {} dB",
                        self.gain_db
                    ));
                }
            }
        }
        Ok(())
    }

    /// The frequency the cookbook equations receive: `freq_hz`, or for an
    /// `LS`/`HS` corner frequency the midpoint `BiQuadFilter::initialize`
    /// derives from it.
    pub fn design_freq_hz(&self) -> f64 {
        if !(self.corner_frequency && self.kind.is_shelf()) {
            return self.freq_hz;
        }
        let a = 10f64.powf(self.gain_db / 40.0);
        let s = corner_slope(self.width, a);
        // "frequency adjustment for DCX2496"
        let factor = 10f64.powf(self.gain_db.abs() / 80.0 / s);
        match self.kind {
            FilterKind::LowShelf => self.freq_hz * factor,
            _ => self.freq_hz / factor,
        }
    }
}

/// The slope `BiQuadFilter::initialize` uses for a corner-frequency shelf:
/// the slope itself, or the slope equivalent to a Q at gain `a`.
fn corner_slope(width: Width, a: f64) -> f64 {
    match width {
        Width::Q(q) => 1.0 / ((1.0 / (q * q) - 2.0) / (a + 1.0 / a) + 1.0),
        Width::Slope(s) | Width::Octaves(s) => s,
    }
}

/// The largest gain of a cascade anywhere from DC to Nyquist at
/// `sample_rate_hz`, in dB: the value the processor's clipping guard uses.
///
/// A fixed grid can step over a narrow peak (a Q 30 room-EQ notch-boost is
/// 0.05 octave wide), and content outside 20 Hz to 20 kHz still reaches the
/// DAC, so the search covers the whole band: a dense log grid from 1 Hz, DC
/// and Nyquist themselves, and every band's design frequency, then a golden-
/// section refinement around each local maximum.
pub(crate) fn cascade_peak_db(coefficients: &[Coefficients], sample_rate_hz: f64) -> f64 {
    if coefficients.is_empty() {
        return 0.0;
    }
    let nyquist = sample_rate_hz / 2.0;
    let response = |freq: f64| -> f64 {
        coefficients
            .iter()
            .map(|c| c.magnitude_db(sample_rate_hz, freq))
            .sum::<f64>()
    };
    const STEPS: usize = 2_048;
    let mut grid: Vec<f64> = Vec::with_capacity(STEPS + 3 + coefficients.len());
    grid.push(0.0);
    for index in 0..=STEPS {
        grid.push(nyquist.powf(index as f64 / STEPS as f64));
    }
    grid.push(nyquist);
    grid.sort_by(f64::total_cmp);
    grid.dedup();
    let values: Vec<f64> = grid.iter().map(|&freq| response(freq)).collect();
    let mut peak = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    for index in 0..values.len() {
        let left = index.saturating_sub(1);
        let right = (index + 1).min(values.len() - 1);
        if values[index] < values[left] || values[index] < values[right] {
            continue;
        }
        // Golden-section search for the maximum between the neighbours.
        let (mut low, mut high) = (grid[left], grid[right]);
        let ratio = (5f64.sqrt() - 1.0) / 2.0;
        for _ in 0..60 {
            let a = high - ratio * (high - low);
            let b = low + ratio * (high - low);
            if response(a) < response(b) {
                low = a;
            } else {
                high = b;
            }
        }
        peak = peak.max(response((low + high) / 2.0));
    }
    peak
}

/// The peak gain of `filters` at `sample_rate_hz`: [`cascade_peak_db`], also
/// evaluated at each band's design frequency, where a narrow peak sits.
pub(crate) fn peak_with_centres(
    filters: &[Filter],
    coefficients: &[Coefficients],
    sample_rate_hz: f64,
) -> f64 {
    let grid_peak = cascade_peak_db(coefficients, sample_rate_hz);
    filters
        .iter()
        .map(Filter::design_freq_hz)
        .filter(|&freq| freq * 2.0 < sample_rate_hz)
        .map(|freq| {
            coefficients
                .iter()
                .map(|c| c.magnitude_db(sample_rate_hz, freq))
                .sum::<f64>()
        })
        .fold(grid_peak, f64::max)
}

/// The largest boost of a cascade at `sample_rate_hz` over 20 Hz to 20 kHz,
/// sampled as AutoEq samples it: what the catalogue's printed preamp answers.
/// The processor's guard uses [`peak_with_centres`] instead.
pub(crate) fn cascade_max_gain_db(filters: &[Filter], sample_rate_hz: u32) -> f64 {
    let top = 20_000f64.min(f64::from(sample_rate_hz) * 0.45);
    if top <= 20.0 {
        return 0.0;
    }
    let steps = 480usize;
    let coefficients: Vec<Coefficients> = filters
        .iter()
        .map(|filter| Coefficients::new(filter, f64::from(sample_rate_hz)))
        .collect();
    let mut maximum = f64::NEG_INFINITY;
    for index in 0..=steps {
        let fraction = index as f64 / steps as f64;
        let freq = 20.0 * (top / 20.0).powf(fraction);
        let response = coefficients
            .iter()
            .map(|c| c.magnitude_db(f64::from(sample_rate_hz), freq))
            .sum::<f64>();
        maximum = maximum.max(response);
    }
    maximum
}

/// Normalised biquad coefficients, standard RBJ sign convention:
/// `H(z) = (b0 + b1 z^-1 + b2 z^-2) / (1 + a1 z^-1 + a2 z^-2)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Coefficients {
    pub(crate) b0: f64,
    pub(crate) b1: f64,
    pub(crate) b2: f64,
    pub(crate) a1: f64,
    pub(crate) a2: f64,
}

impl Coefficients {
    /// Whether every coefficient is a finite number. An extreme width (a
    /// subnormal Q, a bandwidth that overflows `sinh` near Nyquist) can give
    /// infinities whose ratio is NaN, which would silence the stream.
    pub(crate) fn is_finite(&self) -> bool {
        [self.b0, self.b1, self.b2, self.a1, self.a2]
            .iter()
            .all(|value| value.is_finite())
    }

    /// A constant gain: PipeWire's limit cases at and beyond Nyquist.
    const fn gain(b0: f64) -> Self {
        Self {
            b0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        }
    }

    /// Designs `filter` for `sample_rate_hz`. The filter must have passed
    /// [`Filter::validate`].
    pub(crate) fn new(filter: &Filter, sample_rate_hz: f64) -> Self {
        // BiQuad.cpp: A = 10^(g/40) for peaking and shelves, 10^(g/20) otherwise
        // (the other types ignore it).
        let a = 10f64.powf(filter.gain_db / 40.0);
        let freq = filter.design_freq_hz();

        // PipeWire biquad.c: the normalised frequency is clipped to Nyquist and
        // each type takes the limit of its transfer function there.
        if freq * 2.0 >= sample_rate_hz {
            return match filter.kind {
                // biquad_lowshelf: "the z-transform is a constant gain" A^2.
                FilterKind::LowShelf => Self::gain(a * a),
                // biquad_lowpass: "When cutoff is 1, the z-transform is 1."
                FilterKind::LowPass => Self::gain(1.0),
                // biquad_highpass: "When cutoff is one, the z-transform is 0."
                // biquad_bandpass: "When the cutoff is 1, the z-transform also
                // approaches 0."
                FilterKind::HighPass | FilterKind::BandPass => Self::gain(0.0),
                // biquad_highshelf, biquad_peaking, biquad_notch,
                // biquad_allpass: the z-transform is 1.
                FilterKind::HighShelf
                | FilterKind::Peaking
                | FilterKind::Notch
                | FilterKind::AllPass => Self::gain(1.0),
            };
        }

        let omega = std::f64::consts::TAU * freq / sample_rate_hz;
        let sn = omega.sin();
        let cs = omega.cos();
        let alpha = match filter.width {
            Width::Q(q) => sn / (2.0 * q),
            Width::Slope(s) => sn / 2.0 * ((a + 1.0 / a) * (1.0 / s - 1.0) + 2.0).sqrt(),
            Width::Octaves(bw) => sn * (std::f64::consts::LN_2 / 2.0 * bw * omega / sn).sinh(),
        };
        let beta = 2.0 * a.sqrt() * alpha;

        let (b0, b1, b2, a0, a1, a2) = match filter.kind {
            FilterKind::LowPass => (
                (1.0 - cs) / 2.0,
                1.0 - cs,
                (1.0 - cs) / 2.0,
                1.0 + alpha,
                -2.0 * cs,
                1.0 - alpha,
            ),
            FilterKind::HighPass => (
                (1.0 + cs) / 2.0,
                -(1.0 + cs),
                (1.0 + cs) / 2.0,
                1.0 + alpha,
                -2.0 * cs,
                1.0 - alpha,
            ),
            FilterKind::BandPass => (alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * cs, 1.0 - alpha),
            FilterKind::Notch => (1.0, -2.0 * cs, 1.0, 1.0 + alpha, -2.0 * cs, 1.0 - alpha),
            FilterKind::AllPass => (
                1.0 - alpha,
                -2.0 * cs,
                1.0 + alpha,
                1.0 + alpha,
                -2.0 * cs,
                1.0 - alpha,
            ),
            FilterKind::Peaking => (
                1.0 + alpha * a,
                -2.0 * cs,
                1.0 - alpha * a,
                1.0 + alpha / a,
                -2.0 * cs,
                1.0 - alpha / a,
            ),
            FilterKind::LowShelf => (
                a * ((a + 1.0) - (a - 1.0) * cs + beta),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cs),
                a * ((a + 1.0) - (a - 1.0) * cs - beta),
                (a + 1.0) + (a - 1.0) * cs + beta,
                -2.0 * ((a - 1.0) + (a + 1.0) * cs),
                (a + 1.0) + (a - 1.0) * cs - beta,
            ),
            FilterKind::HighShelf => (
                a * ((a + 1.0) + (a - 1.0) * cs + beta),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cs),
                a * ((a + 1.0) + (a - 1.0) * cs - beta),
                (a + 1.0) - (a - 1.0) * cs + beta,
                2.0 * ((a - 1.0) - (a + 1.0) * cs),
                (a + 1.0) - (a - 1.0) * cs - beta,
            ),
        };
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    pub(crate) fn magnitude_db(&self, sample_rate_hz: f64, freq_hz: f64) -> f64 {
        let w = std::f64::consts::TAU * freq_hz / sample_rate_hz;
        let (sin_w, cos_w) = w.sin_cos();
        // z^-1 = cos(w) - j sin(w); z^-2 = cos(2w) - j sin(2w).
        let cos_2w = cos_w * cos_w - sin_w * sin_w;
        let sin_2w = 2.0 * sin_w * cos_w;

        let numerator_re = self.b0 + self.b1 * cos_w + self.b2 * cos_2w;
        let numerator_im = -self.b1 * sin_w - self.b2 * sin_2w;
        let denominator_re = 1.0 + self.a1 * cos_w + self.a2 * cos_2w;
        let denominator_im = -self.a1 * sin_w - self.a2 * sin_2w;

        let numerator_mag = numerator_re.hypot(numerator_im);
        let denominator_mag = denominator_re.hypot(denominator_im);
        if denominator_mag == 0.0 || numerator_mag == 0.0 {
            return f64::NEG_INFINITY;
        }
        20.0 * (numerator_mag / denominator_mag).log10()
    }

    /// Processes one sample through a transposed direct-form II section.
    pub(crate) fn process(&self, state: &mut SectionState, x: f64) -> f64 {
        let y = self.b0 * x + state.z1;
        state.z1 = self.b1 * x - self.a1 * y + state.z2;
        state.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// State of one biquad section for one channel.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct SectionState {
    pub(crate) z1: f64,
    pub(crate) z2: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 48_000.0;

    #[test]
    fn peaking_has_gain_at_centre_and_unity_at_the_edges() {
        let f = Filter::peaking(1_000.0, 6.0, 1.0);
        assert!((f.magnitude_db(48_000, 1_000.0) - 6.0).abs() < 1e-6);
        assert!(f.magnitude_db(48_000, 20.0).abs() < 0.01);
        assert!(f.magnitude_db(48_000, 20_000.0).abs() < 0.05);
    }

    #[test]
    fn low_shelf_reaches_its_gain_at_dc_and_unity_at_nyquist() {
        let f = Filter::low_shelf(105.0, 6.4, 0.70);
        assert!((f.magnitude_db(48_000, 0.0) - 6.4).abs() < 1e-6);
        assert!(f.magnitude_db(48_000, 20_000.0).abs() < 0.01);
    }

    #[test]
    fn high_shelf_is_unity_at_dc_and_reaches_its_gain_at_nyquist() {
        let f = Filter::high_shelf(10_000.0, -2.1, 0.70);
        assert!(f.magnitude_db(48_000, 0.0).abs() < 1e-6);
        assert!((f.magnitude_db(48_000, 24_000.0) + 2.1).abs() < 1e-6);
    }

    #[test]
    fn processing_matches_the_declared_magnitude() {
        let f = Filter::peaking(1_000.0, 6.0, 1.0);
        let coefficients = Coefficients::new(&f, FS);
        let mut state = SectionState::default();
        let amplitude = 0.1;
        let mut output = Vec::with_capacity(48_000);
        for index in 0..48_000 {
            let x = amplitude * (std::f64::consts::TAU * 1_000.0 * index as f64 / FS).sin();
            output.push(coefficients.process(&mut state, x));
        }
        // Ignore the start-up transient.
        let rms =
            (output[4_800..].iter().map(|x| x * x).sum::<f64>() / (48_000 - 4_800) as f64).sqrt();
        let measured_db = 20.0 * (rms / (amplitude / 2f64.sqrt())).log10();
        assert!(
            (measured_db - 6.0).abs() < 0.05,
            "measured {measured_db} dB"
        );
    }

    #[test]
    fn corner_frequency_moves_a_low_shelf_up_and_a_high_shelf_down() {
        let corner = Filter {
            corner_frequency: true,
            ..Filter::low_shelf(100.0, 6.0, 0.7)
        };
        assert!(corner.design_freq_hz() > 100.0);
        let corner = Filter {
            corner_frequency: true,
            ..Filter::high_shelf(8_000.0, -4.0, 0.9)
        };
        assert!(corner.design_freq_hz() < 8_000.0);
        assert_eq!(Filter::low_shelf(100.0, 6.0, 0.7).design_freq_hz(), 100.0);
    }

    #[test]
    fn filters_at_or_above_nyquist_take_pipewires_limits() {
        let at = |filter: Filter| Coefficients::new(&filter, 32_000.0);
        assert_eq!(
            at(Filter::peaking(18_000.0, 6.0, 1.0)),
            Coefficients::gain(1.0)
        );
        let shelf = at(Filter::low_shelf(16_000.0, 6.0, 0.7));
        assert!((shelf.b0 - 10f64.powf(6.0 / 20.0)).abs() < 1e-12);
        assert_eq!(
            at(Filter::high_shelf(20_000.0, 6.0, 0.7)),
            Coefficients::gain(1.0)
        );
    }

    #[test]
    fn invalid_widths_are_refused() {
        let slope_on_peak = Filter {
            width: Width::Slope(0.5),
            ..Filter::peaking(1_000.0, 3.0, 1.0)
        };
        assert!(slope_on_peak.validate().is_err());
        let octaves_on_shelf = Filter {
            width: Width::Octaves(1.0),
            ..Filter::low_shelf(100.0, 3.0, 0.7)
        };
        assert!(octaves_on_shelf.validate().is_err());
        let too_steep = Filter {
            width: Width::Slope(10.0),
            ..Filter::low_shelf(100.0, 12.0, 0.7)
        };
        assert!(too_steep.validate().is_err());
        assert!(Filter::peaking(0.0, 3.0, 1.0).validate().is_err());
        assert!(Filter::peaking(1_000.0, 3.0, 0.0).validate().is_err());
    }
}
