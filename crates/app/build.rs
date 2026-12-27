//! Generates the message catalog from `i18n/` (`$OUT_DIR/i18n.rs`) and embeds
//! the Windows executable icon and version-info resource.
//!
//! Rune's bundler stages the icon for installers and app manifests; the
//! Explorer/taskbar icon and version metadata of the `.exe` itself come from
//! this resource script (compiled with MSVC `rc.exe` via `embed-resource`).

use std::path::{Path, PathBuf};

fn main() {
    println!("cargo::rerun-if-changed=i18n");
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is not set"));
    rune_i18n::codegen::generate(Path::new("i18n"), &out_dir)
        .expect("failed to generate the message catalog from i18n/");

    println!("cargo::rerun-if-changed=assets/nullpunkt.rc");
    println!("cargo::rerun-if-changed=assets/icon.ico");
    #[cfg(windows)]
    {
        embed_resource::compile("assets/nullpunkt.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("failed to compile assets/nullpunkt.rc");
    }
}
