//! When an agent hears about the space it added. Set with `dsk alerts`.

use crate::error::{Context, Error, Result};
use crate::render::size;
use crate::sys::Space;
use serde::{Deserialize, Serialize};
use std::path::Path;

const EVERY: u64 = 500_000_000;
const EVERY_WHEN_NEARLY_FULL: u64 = 100_000_000;
/// Below this share of free space, the default gets stricter.
const NEARLY_FULL: f64 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Percent(f64),
    Bytes(u64),
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Alerts {
    pub off: bool,
    /// Growth between notes. Unset: 500 MB, or a tenth of what the session
    /// holds if that is more, or 100 MB when the disk is nearly full.
    pub every: Option<u64>,
    /// Stay silent while at least this much is free.
    pub below: Option<Level>,
}

fn free_percent(space: &Space) -> f64 {
    space.free as f64 / space.total.max(1) as f64 * 100.0
}

impl Alerts {
    pub fn load(path: &Path) -> Result<Alerts> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Alerts::default()),
            Err(e) => Err(e).context(format!("opening {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let what = || format!("saving {}", path.display());
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?).context(what())?;
        std::fs::rename(&tmp, path).context(what())
    }

    fn low_enough(&self, space: &Space) -> bool {
        match self.below {
            None => true,
            Some(Level::Percent(p)) => free_percent(space) < p,
            Some(Level::Bytes(b)) => space.free < b,
        }
    }

    /// Growth that is worth a note now, or `None` for staying silent.
    pub fn threshold(&self, space: &Space, holds: u64) -> Option<u64> {
        if self.off || !self.low_enough(space) {
            return None;
        }
        Some(match self.every {
            Some(every) => every,
            None if free_percent(space) < NEARLY_FULL => EVERY_WHEN_NEARLY_FULL,
            None => EVERY.max(holds / 10),
        })
    }

    pub fn describe(&self, space: &Space) -> String {
        if self.off {
            return "Agents get no notes. `dsk session` and `dsk agents` still work.".into();
        }
        let every = match self.every {
            Some(every) => format!("each time its session adds another {}", size(every)),
            None => format!("each time its session adds another {}, or a tenth of what it holds if that's more", size(EVERY)),
        };
        let below = match self.below {
            None => ".".into(),
            Some(level) => {
                let level = match level {
                    Level::Percent(p) => format!("{p}%"),
                    Level::Bytes(b) => size(b),
                };
                let now = if self.low_enough(space) { "so notes are on" } else { "so notes are silent" };
                format!(", but only when less than {level} of the disk is free. Right now {} ({:.0}%) is free, {now}.", size(space.free), free_percent(space))
            }
        };
        format!("An agent gets a note {every}{below}")
    }
}

/// `500mb`, `1.5 GB`, `2g`. Decimal units, like everything else dsk prints.
pub fn parse_size(text: &str) -> std::result::Result<u64, String> {
    let bad = || "use a size like 500mb or 1.5gb".to_string();
    let lower = text.trim().to_ascii_lowercase();
    let split = lower.find(|c: char| !c.is_ascii_digit() && c != '.').ok_or_else(bad)?;
    let (number, unit) = lower.split_at(split);
    let scale = match unit.trim() {
        "m" | "mb" => 1e6,
        "g" | "gb" => 1e9,
        "t" | "tb" => 1e12,
        _ => return Err(bad()),
    };
    let bytes = number.parse::<f64>().map_err(|_| bad())? * scale;
    if (1e6..1e15).contains(&bytes) { Ok(bytes as u64) } else { Err("use at least 1mb".into()) }
}

/// `20%` or a size.
pub fn parse_level(text: &str) -> std::result::Result<Level, String> {
    let Some(number) = text.trim().strip_suffix('%') else {
        return parse_size(text).map(Level::Bytes).map_err(|_| "use a share like 20% or a size like 100gb".into());
    };
    number.trim().parse::<f64>().ok().filter(|p| *p > 0.0 && *p <= 100.0).map(Level::Percent).ok_or_else(|| "use a share between 0% and 100%".into())
}

pub fn read_or_default(path: &Path) -> Alerts {
    Alerts::load(path).unwrap_or_else(|e: Error| {
        eprintln!("ignoring the alert settings: {e}");
        Alerts::default()
    })
}
