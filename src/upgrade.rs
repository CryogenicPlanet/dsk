//! `dsk upgrade`: replaces this binary with the latest release.

use crate::client;
use crate::daemon::Paths;
use crate::error::{Context, Error, Result};
use crate::render::{dim, good, nice};
use std::process::Command;

const INSTALLER: &str = include_str!("../site/install.sh");
const RELEASES: &str = "https://github.com/CryogenicPlanet/dsk/releases";
const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// `1.2.3`, so that 0.10.0 comes after 0.9.0.
pub fn version(text: &str) -> Option<[u32; 3]> {
    let parts: Vec<u32> = text.split('.').map(|n| n.parse().ok()).collect::<Option<_>>()?;
    parts.try_into().ok()
}

/// The version in the address GitHub sends `releases/latest` on to.
pub fn version_in(url: &str) -> Option<&str> {
    url.trim().rsplit_once("/tag/v").map(|(_, v)| v).filter(|v| version(v).is_some())
}

fn latest() -> Result<String> {
    let out = Command::new("/usr/bin/curl")
        .args(["-fsSI", "--max-time", "15", "-o", "/dev/null", "-w", "%{redirect_url}", &format!("{RELEASES}/latest")])
        .output()
        .context("running curl")?;
    let url = String::from_utf8_lossy(&out.stdout);
    let found = version_in(&url).filter(|_| out.status.success());
    found.map(Into::into).ok_or_else(|| {
        let why = String::from_utf8_lossy(&out.stderr);
        Error::Usage(format!("couldn't find the latest version on GitHub. {}", why.trim()).trim_end().into())
    })
}

pub fn run(check: bool) -> Result<()> {
    let latest = latest()?;
    if version(&latest) <= version(CURRENT) {
        println!("{} dsk {CURRENT} is the latest version", good("✓"));
        return Ok(());
    }
    if check {
        println!("dsk {latest} is out, and this is {CURRENT}. `dsk upgrade` installs it");
        println!("{}", dim(&format!("{RELEASES}/tag/v{latest}")));
        return Ok(());
    }
    let exe = std::env::current_exe().context("finding the dsk binary")?;
    // The real file, so that a link to it stays a link.
    let real = exe.canonicalize().context(exe.display().to_string())?;
    let dir = real.parent().filter(|_| real.ends_with("dsk"));
    let dir = dir.ok_or_else(|| Error::Usage(format!("{} isn't named dsk, so it can't be replaced", real.display())))?;

    println!("Upgrading dsk {CURRENT} to {latest}…");
    let out = Command::new("/bin/bash").args(["-c", INSTALLER]).env("DSK_INSTALL_DIR", dir).output().context("running the installer")?;
    if !out.status.success() {
        return Err(Error::Usage(String::from_utf8_lossy(&out.stderr).trim().into()));
    }
    println!("{} Installed dsk {latest} in {}", good("✓"), nice(&dir.to_string_lossy()));
    println!("{}", dim(&format!("{RELEASES}/tag/v{latest}")));

    // The new version knows what its hooks and skill look like.
    let refreshed = Command::new(&exe).args(["setup", "--update"]).status().is_ok_and(|s| s.success());
    if !refreshed {
        println!("Your agents may still have the old hooks and skill. `dsk setup` updates them.");
    }
    // The installer stopped the old one. Without an index, dsk was never used.
    let paths = Paths::from_env();
    if paths.index().exists() { client::start_if_stopped(&paths) } else { Ok(()) }
}
