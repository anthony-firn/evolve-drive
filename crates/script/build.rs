// The script wasm may never grow past 512 MB of linear memory: a script that builds a huge string or array traps
// (the worker reports it) instead of taking the tab's memory.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        println!("cargo:rustc-link-arg-cdylib=--max-memory=536870912");
    }
}
