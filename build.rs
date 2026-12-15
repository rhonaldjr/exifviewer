//! Build script: exposes versions of the metadata engines to the app.
//!
//! - `SNAPINFO_KAMADAK_VERSION`: exact kamadak-exif version from Cargo.lock
//! - `SNAPINFO_EXIFTOOL_{VERSION,URL,SHA256}`: pinned ExifTool download
//!   from packaging/versions.env (shared with CI and packaging)

use std::fs;

fn main() {
    println!("cargo:rerun-if-changed=Cargo.lock");
    println!("cargo:rerun-if-changed=packaging/versions.env");

    let lock = fs::read_to_string("Cargo.lock").unwrap_or_default();
    let kamadak = lock
        .split("[[package]]")
        .find(|p| p.contains("name = \"kamadak-exif\""))
        .and_then(|p| p.lines().find(|l| l.starts_with("version = ")))
        .map(|l| {
            l.trim_start_matches("version = ")
                .trim_matches('"')
                .to_owned()
        })
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=SNAPINFO_KAMADAK_VERSION={kamadak}");

    let env = fs::read_to_string("packaging/versions.env").expect("packaging/versions.env");
    for key in ["EXIFTOOL_VERSION", "EXIFTOOL_URL", "EXIFTOOL_SHA256"] {
        let value = env
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("{key} missing in packaging/versions.env"))
            .trim();
        println!("cargo:rustc-env=SNAPINFO_{key}={value}");
    }
}
