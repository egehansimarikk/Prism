//! Compiles the Slint UI and tells the linker where `libcef.so` lives.

use std::path::PathBuf;

/// CEF build of the pinned `cef` crate; names the folder under `CEF_PATH`.
const CEF_VERSION: &str = "158.0.6";

fn main() {
    println!("cargo::rerun-if-changed=ui");
    println!("cargo::rerun-if-changed=assets");
    println!("cargo::rerun-if-env-changed=CEF_PATH");
    // The runtime a downloaded Chromium has to match (see src/cef_engine/runtime.rs).
    println!("cargo::rustc-env=PRISM_CEF_VERSION={CEF_VERSION}");

    // Installed layouts first (next to the binary, or in a `cef` folder), then the build tree.
    for dir in ["$ORIGIN", "$ORIGIN/cef", "$ORIGIN/../lib/prism"] {
        println!("cargo::rustc-link-arg=-Wl,-rpath,{dir}");
    }
    if let Some(root) = std::env::var_os("CEF_PATH").map(PathBuf::from) {
        for dir in [root.join(CEF_VERSION).join("cef_linux_x86_64"), root] {
            if dir.join("libcef.so").exists() {
                let dir = dir.canonicalize().unwrap_or(dir);
                println!("cargo::rustc-link-arg=-Wl,-rpath,{}", dir.display());
                break;
            }
        }
    }

    slint_build::compile("ui/app.slint").expect("the Slint UI does not compile");
}
