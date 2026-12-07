//! Prints the size and a few searches of a catalogue file.
//!
//! `cargo run -p usbdac-profiles --example catalog_stats -- <catalog.bin> [query...]`
//!
//! Useful when regenerating the embedded catalogue: it proves the file the build
//! produced is the file the runtime parser accepts.

use std::time::Instant;

use usbdac_profiles::Catalog;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: catalog_stats <catalog.bin> [query...]");
        std::process::exit(2);
    };
    let bytes = std::fs::read(&path).expect("read catalogue");
    let catalog = Catalog::from_bytes(&bytes).expect("parse catalogue");
    println!(
        "version={} profiles={} bytes={}",
        catalog.version(),
        catalog.profile_count(),
        bytes.len()
    );

    let queries: Vec<String> = args.collect();
    let queries = if queries.is_empty() {
        vec![
            "hd650".to_string(),
            "sony xm5".to_string(),
            "moondrop".to_string(),
        ]
    } else {
        queries
    };
    for query in &queries {
        let started = Instant::now();
        let results = catalog.search(query, 5);
        let elapsed = started.elapsed();
        println!(
            "query={query:?} matches={} elapsed_us={}",
            results.len(),
            elapsed.as_micros()
        );
        for result in results {
            println!(
                "  {}  [{}]  {} bands, preamp {:.1} dB, max {:.1} dB",
                result.name, result.id, result.filter_count, result.preamp_db, result.max_gain_db
            );
        }
    }
}
