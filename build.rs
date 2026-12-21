// SPDX-License-Identifier: MIT
use flate2::{Compression, write::GzEncoder};
use std::{env, fs, io::Write, path::Path, process::Command};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rustc-check-cfg=cfg(rollback_probe)");
    // Without explicit inputs Cargo reruns this script when any package file changes, even the ignored OTA copy.
    for source in [
        "web/index.html",
        "web/index.css",
        "web/form.js",
        "images/favicon.svg",
        "images/hopaganda-logo.png",
    ] {
        println!("cargo:rerun-if-changed={source}");
    }
    if env::var("CARGO_CFG_TARGET_OS")? != "espidf" {
        return Ok(());
    }
    embuild::build::CfgArgs::output_propagated("ESP_IDF")?;
    embuild::build::LinkArgs::output_propagated("ESP_IDF")?;
    let out = env::var("OUT_DIR")?;
    let out = Path::new(&out);
    for (source, name) in [
        ("web/index.html", "index.html.gz"),
        ("web/index.css", "index.css.gz"),
        ("web/form.js", "form.js.gz"),
        ("images/favicon.svg", "favicon.svg.gz"),
        ("images/hopaganda-logo.png", "logo.png.gz"),
    ] {
        let mut gzip = GzEncoder::new(fs::File::create(out.join(name))?, Compression::best());
        gzip.write_all(&fs::read(source)?)?;
        gzip.finish()?;
    }
    // The time zone list comes from the shared protocol crate, as Politburo's does.
    let mut gzip = GzEncoder::new(fs::File::create(out.join("zones.js.gz"))?, Compression::best());
    gzip.write_all(hopaganda_proto::settings::zones_script().as_bytes())?;
    gzip.finish()?;
    // Cargo sets PROFILE to "release" for all profiles derived from release.
    if out.ancestors().any(|p| p.ends_with("rollback")) {
        println!("cargo:rustc-cfg=rollback_probe");
    }
    let git = Command::new("git").args(["describe", "--always", "--dirty"]).output()?;
    println!(
        "cargo:rustc-env=RELAY_COMMIT={}",
        String::from_utf8_lossy(&git.stdout).trim()
    );
    Ok(())
}
