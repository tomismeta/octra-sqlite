use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");

    let wasm_rel = "circle/wasm/octra_sqlite_circle.wasm";
    let wasm_path = manifest_dir.join(wasm_rel);
    println!("cargo:rerun-if-changed={wasm_rel}");
    let wasm_raw = fs::read(&wasm_path).unwrap_or_else(|err| {
        panic!("reading bundled Circle WASM {}: {err}", wasm_path.display())
    });
    let compressed = miniz_oxide::deflate::compress_to_vec(&wasm_raw, 9);
    fs::write(out_dir.join("octra_sqlite_circle.wasm.deflate"), &compressed)
        .expect("writing compressed Circle WASM into OUT_DIR");

    let manifest_rel = format!("release/octra-sqlite-{version}.json");
    let manifest_path = manifest_dir.join(&manifest_rel);
    println!("cargo:rerun-if-changed={manifest_rel}");
    if !manifest_path.is_file() {
        panic!(
            "release manifest {} missing for CARGO_PKG_VERSION={version}",
            manifest_path.display()
        );
    }
    let manifest_abs = manifest_path.to_str().expect("UTF-8 manifest path");
    let generated = format!(
        "const RELEASE_MANIFEST_REL: &str = {manifest_rel:?};\nconst EMBEDDED_RELEASE_MANIFEST: &str = include_str!({manifest_abs:?});\n"
    );
    fs::write(out_dir.join("embedded_manifest.rs"), generated)
        .expect("writing embedded_manifest.rs into OUT_DIR");
}
