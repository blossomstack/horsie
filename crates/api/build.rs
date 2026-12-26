use fluorite_codegen::code_gen::rust::RustOptions;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let api_dir = manifest_dir.join("../../api");

    println!("cargo:rerun-if-changed={}", api_dir.display());
    if let Ok(entries) = std::fs::read_dir(&api_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("fl") {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }

    let out_dir = std::env::var("OUT_DIR").unwrap();
    let options = RustOptions::new(out_dir)
        .with_any_type("serde_json::Value")
        .with_single_file(true);

    let api_dir_str = api_dir.to_string_lossy().into_owned();
    fluorite_codegen::compile_with_options(options, &[api_dir_str.as_str()])
        .expect("failed to compile Fluorite schemas in api/");
}
