//! Integrity levels and ECC detection (DESIGN.md §10.2).

use std::fmt;
use std::str::FromStr;

/// How far reads of RAM-resident data are verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Integrity {
    /// Reads of resident files may bypass verification (passthrough to the
    /// memfd, once built); for ECC machines that want maximum speed.
    Persist,
    /// Every read `pavod` serves is verified; a verified read may then be
    /// re-read from the kernel page cache. Default with ECC.
    Serve,
    /// As `serve`, and files are opened with FOPEN_DIRECT_IO, so no re-read
    /// comes from the page cache unverified. Default without ECC.
    Full,
}

impl FromStr for Integrity {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "persist" => Ok(Integrity::Persist),
            "serve" => Ok(Integrity::Serve),
            "full" => Ok(Integrity::Full),
            _ => Err(format!("integrity must be persist, serve or full, not {s:?}")),
        }
    }
}

impl fmt::Display for Integrity {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Integrity::Persist => "persist",
            Integrity::Serve => "serve",
            Integrity::Full => "full",
        })
    }
}

/// Whether the host has system ECC: a memory-controller driver bound under
/// /sys/devices/system/edac/mc (the x86 EDAC drivers refuse to load when ECC
/// is absent or off). No driver, or no EDAC at all, counts as no ECC: DDR5's
/// on-die correction is invisible to the OS and does not cover the link.
pub fn host_has_ecc() -> bool {
    has_ecc_in(std::path::Path::new("/sys/devices/system/edac/mc"))
}

fn has_ecc_in(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.strip_prefix("mc").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
    })
}

/// The level when none is asked for.
pub fn default_level(ecc: bool) -> Integrity {
    if ecc { Integrity::Serve } else { Integrity::Full }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ecc_needs_a_bound_controller() {
        let d = std::env::temp_dir().join(format!("pavo-edac-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        assert!(!has_ecc_in(&d), "no EDAC at all");
        std::fs::create_dir_all(d.join("power")).unwrap();
        std::fs::write(d.join("uevent"), "").unwrap();
        assert!(!has_ecc_in(&d), "EDAC without a memory controller (a VM)");
        std::fs::create_dir_all(d.join("mc0")).unwrap();
        assert!(has_ecc_in(&d));
        std::fs::remove_dir_all(&d).unwrap();
        assert_eq!(default_level(true), Integrity::Serve);
        assert_eq!(default_level(false), Integrity::Full);
        assert_eq!("full".parse::<Integrity>(), Ok(Integrity::Full));
        assert!("paranoid".parse::<Integrity>().is_err());
    }
}
