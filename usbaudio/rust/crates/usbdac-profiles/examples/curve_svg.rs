//! Writes the correction curve as an SVG, using the same data a UI would draw.
//!
//! `cargo run -p usbdac-profiles --example curve_svg -- /tmp/hd650.svg [bass] [treble] [max]`
//!
//! The graph is generated from `ProfileProcessor::curve`; it is not a shipped
//! image and it includes the listener's bass/treble/max-gain customisation.

use std::fmt::Write as _;

use usbdac_profiles::{
    Catalog, PassageProfile, PcmFormat, ProfileCurve, ProfileProcessor, SampleEncoding,
};

const WIDTH: f64 = 900.0;
const HEIGHT: f64 = 420.0;
const LEFT: f64 = 56.0;
const RIGHT: f64 = 18.0;
const TOP: f64 = 28.0;
const BOTTOM: f64 = 38.0;

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .unwrap_or_else(|| "/tmp/passage-profile.svg".to_string());
    let bass: f32 = args
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0.0);
    let treble: f32 = args
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0.0);
    let max_gain: Option<f32> = args.next().and_then(|value| value.parse().ok());

    let max_json = match max_gain {
        Some(value) => format!(r#", "maxGainDb": {value}"#),
        None => String::new(),
    };
    let profile = PassageProfile::from_json(&format!(
        r#"{{
            "schema": "usbdac.profiles/v1",
            "enabled": true,
            "stages": [{{
                "type": "headphoneCorrection",
                "profile": "oratory1990/over-ear/Sennheiser HD 650",
                "bassBoostDb": {bass},
                "trebleBoostDb": {treble}{max_json}
            }}]
        }}"#
    ))
    .expect("profile");
    let format = PcmFormat::new(48_000, 2, 16, 2, SampleEncoding::SignedInt).expect("format");
    let processor =
        ProfileProcessor::new(Catalog::embedded(), &profile, format).expect("processor");
    let curve = processor.curve(256);
    let svg = render(&processor, &curve);
    std::fs::write(&path, svg).expect("write svg");
    println!(
        "wrote {path}: preamp {:.2} dB, peak {:.2} dB, customized {}",
        curve.effective_preamp_db,
        curve.max_gain_db,
        processor.customized()
    );
}

fn render(processor: &ProfileProcessor, curve: &ProfileCurve) -> String {
    let plot_width = WIDTH - LEFT - RIGHT;
    let plot_height = HEIGHT - TOP - BOTTOM;
    let y_min = curve
        .output_db
        .iter()
        .chain(curve.magnitude_db.iter())
        .fold(0.0f32, |minimum, value| minimum.min(*value))
        .min(-1.0)
        - 1.0;
    let y_max = curve
        .output_db
        .iter()
        .chain(curve.magnitude_db.iter())
        .fold(0.0f32, |maximum, value| maximum.max(*value))
        .max(1.0)
        + 1.0;
    let x =
        |index: usize| LEFT + plot_width * index as f64 / (curve.frequencies_hz.len() - 1) as f64;
    let y = |db: f32| TOP + plot_height * (1.0 - (db - y_min) / (y_max - y_min)) as f64;

    let mut svg = String::new();
    let _ = write!(
        svg,
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{HEIGHT}" viewBox="0 0 {WIDTH} {HEIGHT}">
<rect width="100%" height="100%" fill="#11161d"/>
<style>text{{fill:#9aa7b4;font:12px system-ui}} .axis{{stroke:#2a3440}} .zero{{stroke:#4a5a6a;stroke-dasharray:4 4}} .mag{{fill:none;stroke:#65a9ff;stroke-width:2}} .out{{fill:none;stroke:#f3f5f7;stroke-width:1.2;opacity:.8}} .pre{{stroke:#e0b341;stroke-dasharray:6 4}}</style>
"##
    );
    // Vertical grid at decade-ish frequencies.
    for freq in [
        20.0f64, 50.0, 100.0, 200.0, 500.0, 1_000.0, 2_000.0, 5_000.0, 10_000.0, 20_000.0,
    ] {
        let fraction = (freq / 20.0).ln() / 1000f64.ln();
        let px = LEFT + plot_width * fraction;
        let _ = write!(
            svg,
            r#"<line class="axis" x1="{px:.1}" y1="{TOP}" x2="{px:.1}" y2="{:.1}"/><text x="{px:.1}" y="{:.1}" text-anchor="middle">{}</text>"#,
            TOP + plot_height,
            HEIGHT - 14.0,
            if freq >= 1000.0 {
                format!("{}k", freq / 1000.0)
            } else {
                format!("{freq:.0}")
            }
        );
    }
    // Horizontal grid every 3 dB.
    let mut db = (y_min / 3.0).ceil() as i32 * 3;
    while (db as f32) <= y_max {
        let py = y(db as f32);
        let _ = write!(
            svg,
            r#"<line class="axis" x1="{LEFT}" y1="{py:.1}" x2="{:.1}" y2="{py:.1}"/><text x="{:.1}" y="{:.1}" text-anchor="end">{db} dB</text>"#,
            LEFT + plot_width,
            LEFT - 6.0,
            py + 4.0
        );
        db += 3;
    }
    let zero = y(0.0);
    let _ = write!(
        svg,
        r#"<line class="zero" x1="{LEFT}" y1="{zero:.1}" x2="{:.1}" y2="{zero:.1}"/>"#,
        LEFT + plot_width
    );

    for (values, class) in [(&curve.magnitude_db, "mag"), (&curve.output_db, "out")] {
        let points: Vec<String> = values
            .iter()
            .enumerate()
            .map(|(index, value)| format!("{:.1},{:.1}", x(index), y(*value)))
            .collect();
        let _ = write!(
            svg,
            r#"<polyline class="{class}" points="{}"/>"#,
            points.join(" ")
        );
    }
    let preamp_y = y(curve.effective_preamp_db);
    let _ = write!(
        svg,
        r#"<line class="pre" x1="{LEFT}" y1="{preamp_y:.1}" x2="{:.1}" y2="{preamp_y:.1}"/>"#,
        LEFT + plot_width
    );

    let title = if processor.customized() {
        "Headphone correction (customized)"
    } else {
        "Headphone correction"
    };
    let _ = write!(
        svg,
        r#"<text x="{LEFT}" y="18">Sennheiser HD 650 · {title} · preamp {:.1} dB · peak {:.1} dB</text>
<text x="{:.1}" y="{:.1}" text-anchor="end">blue: filters · white: output · yellow: preamp</text>
</svg>"#,
        curve.effective_preamp_db,
        curve.max_gain_db,
        LEFT + plot_width,
        HEIGHT - 2.0
    );
    svg
}
