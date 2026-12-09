//! The central registry ships inside the Rust Glancer binary. The lockfile records
//! which registry commit supplied `central/registry.rgpack` and its expected SHA-256.
//! At build time we check that digest and turn the archive into a sorted table.
//! The editor can then read a bundle manifest or a rule by path on workspace load.

use std::{collections::BTreeMap, env, fmt::Write as _, fs, path::PathBuf};

use sha2::{Digest as _, Sha256};
use toml_edit::Document;

fn main() {
    let pin = Document::parse(include_str!("central/registry.lock")).expect("valid registry pin");
    let bytes = include_bytes!("central/registry.rgpack");
    let digest = hex::encode(Sha256::digest(bytes));
    assert_eq!(
        pin["sha256"].as_str(),
        Some(digest.as_str()),
        "bundled registry differs from its pin"
    );

    let files: BTreeMap<String, String> = serde_json::from_slice(bytes).expect("packed registry");
    let mut table = String::from("&[\n");
    for (name, contents) in files {
        writeln!(table, "({name:?}, {contents:?}),").expect("writing a string succeeds");
    }
    table.push_str("]\n");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(out.join("registry.rs"), table).expect("write embedded registry");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=central/registry.lock");
    println!("cargo:rerun-if-changed=central/registry.rgpack");
}
