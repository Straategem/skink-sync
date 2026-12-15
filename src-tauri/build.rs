//! Build script.
//!
//! Besides the usual Tauri codegen, this obfuscates the licence-proxy base URL so it does not sit
//! in the binary as plain text (a `strings` dump won't reveal it). The real URL is supplied at
//! build time via `SKINK_LICENCE_API`; we XOR each byte with a key and emit a byte array that
//! `licence.rs` decodes at runtime. This is not encryption — a determined person can still recover
//! it — it only keeps the endpoint out of casual inspection.

use std::io::Write;

fn main() {
    let api = std::env::var("SKINK_LICENCE_API")
        .unwrap_or_else(|_| "https://skink-sync-licence.REPLACE-ME.workers.dev".into());

    let key: u8 = 0x5a;
    let enc: Vec<String> = api.bytes().map(|b| (b ^ key).to_string()).collect();
    let src = format!(
        "pub const OBF_KEY: u8 = {key};\npub const API_ENC: &[u8] = &[{}];\n",
        enc.join(",")
    );

    let out = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("endpoints.rs");
    std::fs::File::create(&out).unwrap().write_all(src.as_bytes()).unwrap();

    println!("cargo:rerun-if-env-changed=SKINK_LICENCE_API");

    tauri_build::build();
}
