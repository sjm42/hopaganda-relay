// SPDX-License-Identifier: MIT
use std::{env, path::Path, process::Command};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rustc-check-cfg=cfg(rollback_probe)");
    if env::var("CARGO_CFG_TARGET_OS")? != "espidf" {
        return Ok(());
    }
    embuild::build::CfgArgs::output_propagated("ESP_IDF")?;
    embuild::build::LinkArgs::output_propagated("ESP_IDF")?;
    // Cargo sets PROFILE to "release" for all profiles derived from release.
    if Path::new(&env::var("OUT_DIR")?)
        .ancestors()
        .any(|p| p.ends_with("rollback"))
    {
        println!("cargo:rustc-cfg=rollback_probe");
    }
    let git = Command::new("git").args(["describe", "--always", "--dirty"]).output()?;
    println!(
        "cargo:rustc-env=RELAY_COMMIT={}",
        String::from_utf8_lossy(&git.stdout).trim()
    );
    Ok(())
}
