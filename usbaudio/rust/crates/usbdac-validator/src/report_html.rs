//! Offline, self-contained diagnostic report generated from captured evidence.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

const TEMPLATE: &str = include_str!("report_html/template.html");
const TOKENS: &str = include_str!("../../../branding/tokens/usbdac.css");
const MARK: &str = include_str!("../../../branding/logos/usbdac-mark-dark.svg");
const MARK_LIGHT: &str = include_str!("../../../branding/logos/usbdac-mark-light.svg");
const MANROPE: &[u8] = include_bytes!("../../../branding/fonts/Manrope.woff");
const MONO: &[u8] = include_bytes!("../../../branding/fonts/IBMPlexMono-Regular.woff");
const LICENSE_MANROPE: &str = include_str!("../../../branding/fonts/manrope-OFL.txt");
const LICENSE_MONO: &str = include_str!("../../../branding/fonts/ibmplexmono-OFL.txt");
const REPORT_LIMIT: u64 = 64 * 1024 * 1024;
const LOG_LIMIT: u64 = 8 * 1024 * 1024;
static ID: AtomicU64 = AtomicU64::new(0);

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let a = c[0];
        let b = *c.get(1).unwrap_or(&0);
        let d = *c.get(2).unwrap_or(&0);
        out.push(TABLE[(a >> 2) as usize] as char);
        out.push(TABLE[(((a & 3) << 4) | (b >> 4)) as usize] as char);
        out.push(if c.len() > 1 {
            TABLE[(((b & 15) << 2) | (d >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            TABLE[(d & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}
fn html_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
fn escape_script(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => output.push_str("\\u0026"),
            '<' => output.push_str("\\u003c"),
            '>' => output.push_str("\\u003e"),
            '\u{2028}' => output.push_str("\\u2028"),
            '\u{2029}' => output.push_str("\\u2029"),
            _ => output.push(ch),
        }
    }
    output
}
fn script_json(value: &Value) -> io::Result<String> {
    Ok(escape_script(&serde_json::to_string(value)?))
}

fn read_bounded(path: &Path, cap: u64, warnings: &mut Vec<String>) -> Option<Vec<u8>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            warnings.push(format!("{} unavailable: {e}", path.display()));
            return None;
        }
    };
    let mut data = Vec::new();
    if let Err(e) = file.take(cap + 1).read_to_end(&mut data) {
        warnings.push(format!("{} could not be read: {e}", path.display()));
        return None;
    }
    if data.len() as u64 > cap {
        data.truncate(cap as usize);
        warnings.push(format!(
            "{} exceeds the report limit; evidence is truncated",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
    }
    Some(data)
}
fn json_file(dir: &Path, name: &str, limit: u64, warnings: &mut Vec<String>) -> Option<Value> {
    let bytes = read_bounded(&dir.join(name), limit, warnings)?;
    match serde_json::from_slice(&bytes) {
        Ok(v) => Some(v),
        Err(e) => {
            warnings.push(format!("{name} could not be parsed: {e}"));
            None
        }
    }
}
fn lines(dir: &Path, name: &str, warnings: &mut Vec<String>) -> Vec<Value> {
    let Some(bytes) = read_bounded(&dir.join(name), LOG_LIMIT, warnings) else {
        return vec![];
    };
    let mut out = Vec::new();
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        if out.len() >= 50_000 {
            warnings.push(format!(
                "{name} contains more than 50000 records; display is truncated"
            ));
            break;
        }
        out.push(serde_json::from_slice(line).unwrap_or_else(
            |_| json!({"kind":"unparsed_record", "value":String::from_utf8_lossy(line)}),
        ));
    }
    out
}
/// Render captured evidence into a single offline HTML file, then atomically publish it.
pub fn write_html_report(dir: &Path) -> io::Result<()> {
    if dir.join("file-format-plan.json").is_file() {
        return write_file_format_html(dir);
    }
    let mut warnings = Vec::new();
    let report =
        read_bounded(&dir.join("report.json"), REPORT_LIMIT, &mut warnings).and_then(|bytes| {
            use serde::Deserialize;
            let mut parser = serde_json::Deserializer::from_slice(&bytes);
            if serde::de::IgnoredAny::deserialize(&mut parser)
                .and_then(|_| parser.end())
                .is_err()
            {
                warnings.push(
                    "report.json could not be parsed; raw file remains in the archive".into(),
                );
                return None;
            }
            match String::from_utf8(bytes) {
                Ok(value) => Some(value),
                Err(_) => {
                    warnings.push("report.json is not UTF-8".into());
                    None
                }
            }
        });
    let timeline = lines(dir, "timeline.jsonl", &mut warnings);
    let debug = lines(dir, "debug.jsonl", &mut warnings);
    let android = lines(dir, "android-events.jsonl", &mut warnings);
    let mut aux = serde_json::Map::new();
    for name in [
        "capture-status.json",
        "capture-warning.json",
        "interrupted.json",
        "app-start.json",
        "feedback-trace.json",
        "physical-observation.json",
    ] {
        if let Some(value) = json_file(dir, name, 2 * 1024 * 1024, &mut warnings) {
            aux.insert(name.into(), value);
        }
    }
    if let Some(bytes) = read_bounded(
        &dir.join("worker-output.txt"),
        2 * 1024 * 1024,
        &mut warnings,
    ) {
        aux.insert(
            "worker-output.txt".into(),
            json!(String::from_utf8_lossy(&bytes)),
        );
    }
    if let Ok(meta) = fs::metadata(dir.join("usb-descriptors.bin")) {
        aux.insert(
            "usb-descriptors.bin".into(),
            json!({"bytes":meta.len(), "raw_file":"usb-descriptors.bin"}),
        );
    }
    let data = json!({"timeline":timeline, "debug":debug, "android":android, "aux":aux, "warnings":warnings});
    let mut payload = script_json(&data)?;
    payload.pop();
    payload.push_str(",\"report\":");
    if let Some(report) = report {
        payload.push_str(&escape_script(&report));
    } else {
        payload.push_str("null");
    }
    payload.push('}');
    let licenses = html_text(&format!("Manrope — SIL Open Font License\n\n{LICENSE_MANROPE}\n\nIBM Plex Mono — SIL Open Font License\n\n{LICENSE_MONO}"));
    let document = TEMPLATE
        .replace("@@TOKENS@@", TOKENS)
        .replace("@@MANROPE@@", &base64(MANROPE))
        .replace("@@MONO@@", &base64(MONO))
        .replace("@@MARK@@", MARK)
        .replace("@@MARK_LIGHT@@", MARK_LIGHT)
        .replace("@@LICENSE@@", &licenses)
        .replace("@@PAYLOAD@@", &payload);
    let path = dir.join("report.html");
    let temp = dir.join(format!(
        ".report-{}-{}.tmp",
        std::process::id(),
        ID.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(document.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

/// File-format runs have their own schema and do not require a generated-signal report.
fn write_file_format_html(dir: &Path) -> io::Result<()> {
    let mut warnings = Vec::new();
    let plan_bytes = read_bounded(
        &dir.join("file-format-plan.json"),
        4 * 1024 * 1024,
        &mut warnings,
    );
    let plan = plan_bytes
        .as_ref()
        .and_then(|v| serde_json::from_slice::<Value>(v).ok());
    let results = json_file(dir, "file-format-results.json", REPORT_LIMIT, &mut warnings);
    let mut body = String::new();
    body.push_str("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>File format validation</title><style>body{font:16px system-ui;max-width:68rem;margin:3rem auto;padding:0 1rem;color:#17212b}table{border-collapse:collapse;width:100%}td,th{border-bottom:1px solid #ccd4db;text-align:left;padding:.6rem;vertical-align:top}pre{white-space:pre-wrap;overflow-wrap:anywhere}details{margin:1rem 0}.warning{color:#8c3800}</style></head><body><h1>File format validation</h1>");
    body.push_str("<p>Development WAV32 subset. Software comparison and selected DAC handoff are separate evidence; USB output does not prove analog playback.</p>");
    if plan.is_none() || results.is_none() {
        warnings.push("File-format plan or results unavailable; evidence is incomplete.".into());
    }
    if let Some(result) = &results {
        let plan_hash = plan_bytes
            .as_ref()
            .map(|bytes| format!("{:x}", Sha256::digest(bytes)));
        let identity_valid = plan
            .as_ref()
            .and_then(|v| v.get("schema_version"))
            .and_then(Value::as_u64)
            == Some(1)
            && result.get("schema_version").and_then(Value::as_u64) == Some(1)
            && plan
                .as_ref()
                .and_then(|v| v.get("suite"))
                .and_then(Value::as_str)
                == Some("file_formats")
            && plan
                .as_ref()
                .and_then(|v| v.get("run_id"))
                .and_then(Value::as_str)
                .is_some()
            && plan.as_ref().and_then(|v| v.get("run_id")) == result.get("run_id")
            && result.get("plan_sha256").and_then(Value::as_str) == plan_hash.as_deref();
        if !identity_valid {
            warnings
                .push("Plan identity or results schema mismatch; evidence is incomplete.".into());
        }
        if result.get("journal_corrupt").and_then(Value::as_bool) != Some(false) {
            warnings.push(
                "Journal corruption or missing authority status prevents a complete summary."
                    .into(),
            );
        }
        body.push_str(&format!(
            "<p>Committed journal sequence: {}<br>Journal hash: <code>{}</code></p>",
            result
                .get("last_committed_seq")
                .and_then(Value::as_u64)
                .map(|v| v.to_string())
                .unwrap_or_else(|| "unknown".into()),
            html_text(
                result
                    .get("last_committed_hash")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            )
        ));
        for (label, needle) in [
            ("Software phases", "software"),
            ("Selected DAC phases", "hardware"),
        ] {
            body.push_str(&format!("<details open><summary>{label}</summary><table><thead><tr><th>Phase</th><th>Status</th><th>Evidence</th></tr></thead><tbody>"));
            if let Some(phases) = result.get("phases").and_then(Value::as_array) {
                for phase in phases {
                    let id = phase
                        .get("planned_phase_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if phase.get("pass").and_then(Value::as_str) != Some(needle) {
                        continue;
                    }
                    let status = phase
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("incomplete");
                    let evidence = serde_json::to_string_pretty(phase).unwrap_or_default();
                    body.push_str(&format!(
                        "<tr><td>{}</td><td>{}</td><td><pre>{}</pre></td></tr>",
                        html_text(id),
                        html_text(status),
                        html_text(&evidence)
                    ));
                }
            } else {
                warnings.push("Phase list unavailable; evidence is incomplete.".into());
            }
            body.push_str("</tbody></table></details>");
        }
    }
    if !warnings.is_empty() {
        body.push_str("<section class=\"warning\"><h2>Evidence warnings</h2><ul>");
        for warning in warnings {
            body.push_str(&format!("<li>{}</li>", html_text(&warning)));
        }
        body.push_str("</ul></section>");
    }
    body.push_str("<details><summary>Frozen plan</summary><pre>");
    body.push_str(&html_text(
        &plan
            .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default())
            .unwrap_or_else(|| "Unavailable".into()),
    ));
    body.push_str("</pre></details></body></html>");
    let temp = dir.join(format!(
        ".file-format-report-{}-{}.tmp",
        std::process::id(),
        ID.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, dir.join("report.html"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The report page is one script: a syntax error (such as a name
    /// declared twice) blanks the whole page while the JSON stays fine.
    /// Checked with `node --check` where Node is installed (CI runners).
    #[test]
    fn the_report_script_parses() {
        let mut script = String::new();
        let mut rest = TEMPLATE;
        while let Some(start) = rest.find("<script") {
            let body = &rest[start..];
            let open = body.find('>').expect("script tag closes") + 1;
            let close = body.find("</script>").expect("script ends");
            if !body[..open].contains("type=") {
                script.push_str(&body[open..close]);
                script.push('\n');
            }
            rest = &body[close..];
        }
        assert!(script.len() > 1000, "found the report script");
        let path = std::env::temp_dir().join(format!("usbdac-report-{}.js", std::process::id()));
        std::fs::write(&path, &script).unwrap();
        let checked = std::process::Command::new("node")
            .arg("--check")
            .arg(&path)
            .output();
        let _ = std::fs::remove_file(&path);
        match checked {
            Ok(output) => assert!(
                output.status.success(),
                "report script: {}",
                String::from_utf8_lossy(&output.stderr)
            ),
            Err(_) => eprintln!("node not installed; report script syntax not checked"),
        }
    }

    #[test]
    fn file_report_separates_typed_phases_and_escapes_evidence() {
        let dir = std::env::temp_dir().join(format!(
            "file-report-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let plan = br#"{"schema_version":1,"suite":"file_formats","run_id":"test"}"#;
        fs::write(dir.join("file-format-plan.json"), plan).unwrap();
        let hash = format!("{:x}", Sha256::digest(plan));
        let result = json!({"schema_version":1,"run_id":"test","plan_sha256":hash,"journal_corrupt":false,
            "last_committed_seq":2,"last_committed_hash":"anchor","phases":[
                {"planned_phase_id":"opaque-id","pass":"software","status":"passed_software","detail":"<script>bad</script>"},
                {"planned_phase_id":"another","pass":"hardware","status":"not_run"}]});
        fs::write(
            dir.join("file-format-results.json"),
            serde_json::to_vec(&result).unwrap(),
        )
        .unwrap();
        write_html_report(&dir).unwrap();
        let html = fs::read_to_string(dir.join("report.html")).unwrap();
        assert!(html.contains("opaque-id") && html.contains("another"));
        assert!(html.contains("&lt;script&gt;bad&lt;/script&gt;"));
        assert!(!html.contains("Structured playback report unavailable"));
        assert!(!html.contains("Plan identity or results schema mismatch"));
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn file_report_warns_when_results_belong_to_another_plan() {
        let dir = std::env::temp_dir().join(format!(
            "file-report-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("file-format-plan.json"),
            br#"{"schema_version":1,"suite":"file_formats","run_id":"test"}"#,
        )
        .unwrap();
        fs::write(
            dir.join("file-format-results.json"),
            br#"{"schema_version":1,"run_id":"other","journal_corrupt":false,"phases":[]}"#,
        )
        .unwrap();
        write_html_report(&dir).unwrap();
        assert!(fs::read_to_string(dir.join("report.html"))
            .unwrap()
            .contains("Plan identity or results schema mismatch"));
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn hostile_script_metadata_is_escaped() {
        let encoded =
            script_json(&json!({"name":"</script><script>alert(1)</script>&\u{2028}"})).unwrap();
        assert!(!encoded.contains('<'));
        assert!(!encoded.contains('&'));
        assert!(!encoded.contains('\u{2028}'));
        assert_eq!(
            serde_json::from_str::<Value>(&encoded).unwrap()["name"],
            "</script><script>alert(1)</script>&\u{2028}"
        );
    }
    #[test]
    fn base64_is_correct_for_short_inputs() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
    }
    #[test]
    fn renders_partial_capture_and_escapes_untrusted_metadata() {
        let dir = std::env::temp_dir().join(format!(
            "usbdac-html-test-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("android-events.jsonl"), b"{\"kind\":\"selected\",\"data\":{\"product\":\"</script><script>alert(1)</script>\"}}\n").unwrap();
        write_html_report(&dir).unwrap();
        let html = fs::read_to_string(dir.join("report.html")).unwrap();
        assert!(!html.contains("</script><script>alert(1)"));
        assert!(html.contains("\\u003c/script\\u003e"));
        assert!(html.contains("application/json"));
        assert!(html.contains("Structured playback report unavailable"));
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn preserves_representative_report_records() {
        let dir = std::env::temp_dir().join(format!(
            "usbdac-html-test-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let sample = json!({"legs":[{"status":"passed_usb","request":"pcm"}], "admission_results":[{"admission":"expected_rejected","error_code":"unsupported"}], "fallback_results":[{"status":"passed_usb","selection_verification":{"passed":true},"conversion_verification":{"passed":true},"target_wire_integrity":"verified"}]});
        fs::write(
            dir.join("report.json"),
            serde_json::to_vec(&sample).unwrap(),
        )
        .unwrap();
        write_html_report(&dir).unwrap();
        let html = fs::read_to_string(dir.join("report.html")).unwrap();
        let embedded = html
            .split("<script type=\"application/json\" id=\"capture\">")
            .nth(1)
            .unwrap()
            .split("</script>")
            .next()
            .unwrap();
        let payload: Value = serde_json::from_str(embedded).unwrap();
        assert_eq!(payload["report"], sample);
        fs::remove_dir_all(dir).unwrap();
    }
}
