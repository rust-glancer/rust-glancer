//! The central registry ships inside the Rust Glancer binary. The build starts with
//! `central/registry.rgpack`, a JSON map from registry paths to file contents. The
//! lockfile records the registry revision it came from and its expected SHA-256.
//!
//! The editor reads the package index first when it opens a workspace. Each release
//! bundle gets its own compressed chunk so looking up one package only opens that
//! package's candidate bundles.

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use miniz_oxide::deflate::compress_to_vec;
use sha2::{Digest as _, Sha256};
use toml_edit::Document;

fn main() {
    let files = read_pinned_registry();
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    write_embedded_registry(&out_dir, &files);

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=central/registry.lock");
    println!("cargo:rerun-if-changed=central/registry.rgpack");
}

/// Check the checksum before parsing so the pin covers the exact archive bytes.
fn read_pinned_registry() -> BTreeMap<String, String> {
    let pin = Document::parse(include_str!("central/registry.lock")).expect("valid registry pin");
    let bytes = include_bytes!("central/registry.rgpack");
    let digest = hex::encode(Sha256::digest(bytes));
    assert_eq!(
        pin["sha256"].as_str(),
        Some(digest.as_str()),
        "bundled registry differs from its pin"
    );

    serde_json::from_slice(bytes).expect("packed registry")
}

/// Write the index, the compressed bytes, and the table used to open individual bundles.
/// All chunks share one byte file. Each table entry gives the byte range to read and
/// the decoded size so the reader can bound its allocation.
fn write_embedded_registry(out_dir: &Path, files: &BTreeMap<String, String>) {
    let index_text = &files["index.toml"];
    let index = Document::parse(index_text.as_str()).expect("valid registry index");
    // The editor uses binary search on the table, so write it in directory order.
    let directories: BTreeSet<_> = index["packages"]
        .as_table_like()
        .expect("indexed packages")
        .iter()
        .flat_map(|(_, paths)| paths.as_array().expect("indexed bundles").iter())
        .map(|path| path.as_str().expect("bundle path"))
        .collect();

    let mut compressed = Vec::new();
    let mut table = String::from("&[\n");
    for directory in directories {
        let bundle = files_in_bundle(files, directory);
        let data = serde_json::to_vec(&bundle).expect("serialize embedded bundle");
        let start = compressed.len();
        compressed.extend(compress_to_vec(&data, 9));
        let end = compressed.len();
        let decoded_bytes = data.len();
        writeln!(
            table,
            "EmbeddedBundle {{ directory: {directory:?}, bytes: {start}..{end}, decoded_bytes: {decoded_bytes} }},"
        )
        .expect("writing a string succeeds");
    }
    table.push_str("]\n");
    fs::write(out_dir.join("registry-index.toml"), index_text)
        .expect("write embedded registry index");
    fs::write(out_dir.join("registry-bundles.rs"), table).expect("write embedded bundle table");
    fs::write(out_dir.join("registry-bundles.bin"), compressed).expect("write compressed bundles");
}

/// Strip the bundle directory from each archive path so the reader can use paths
/// relative to the bundle, such as `bundle.toml` or `rules/derive.rge`.
fn files_in_bundle<'a>(
    files: &'a BTreeMap<String, String>,
    directory: &str,
) -> BTreeMap<&'a str, &'a str> {
    let prefix = format!("{directory}/");
    // The paths are sorted, so all files in this directory are next to each other.
    let bundle: BTreeMap<_, _> = files
        .range(prefix.clone()..)
        .map_while(|(path, contents)| Some((path.strip_prefix(&prefix)?, contents.as_str())))
        .collect();
    assert!(
        bundle.contains_key("bundle.toml"),
        "missing manifest in {directory}"
    );
    bundle
}
