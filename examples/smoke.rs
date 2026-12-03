use std::{env, process::Command};

use anyhow::{Context, Result, ensure};

fn main() -> Result<()> {
    let example = env::current_exe()?;
    let profile = example
        .parent()
        .and_then(|p| p.parent())
        .context("expected the smoke executable in the Cargo examples directory")?;
    let binary = profile.join(format!("engawa{}", env::consts::EXE_SUFFIX));
    let check = Command::new(&binary)
        .args(["self-update", "--check"])
        .status()?;
    ensure!(
        check.success(),
        "release binary failed its GitHub update check"
    );
    let python = if cfg!(windows) { "python" } else { "python3" };
    let lifecycle = Command::new(python)
        .arg("-B")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/peers_lifecycle.py"
        ))
        .status()
        .context("launch the peer lifecycle regression checks")?;
    ensure!(
        lifecycle.success(),
        "peer lifecycle regression checks failed"
    );
    let status = Command::new(python)
        .env("ENGAWA_NO_AUTOUPDATE", "1")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/peers.py"))
        .arg(binary)
        .status()
        .context("launch the two-peer loopback smoke check")?;
    ensure!(
        status.success(),
        "release binary failed the two-peer smoke check"
    );
    Ok(())
}
