//! Embed the web client from `web/dist` when it has been built
//! (`npm ci && npm run build` in web/), else a placeholder page, so
//! `cargo build` never needs node.

use std::path::Path;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(perch_web)");
    println!("cargo::rerun-if-changed=web/placeholder");
    if Path::new("web/dist/index.html").is_file() {
        println!("cargo::rerun-if-changed=web/dist");
        println!("cargo::rustc-cfg=perch_web");
    } else {
        // A missing path would rerun this on every build. Watch the folder that
        // gets `dist` once it is built instead.
        println!("cargo::rerun-if-changed=web");
    }
}
