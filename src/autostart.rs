//! `ccfarm autostart-install`: starts the farm (`ccfarm up`) when the user
//! logs in to the desktop, through an XDG autostart entry. After a reboot
//! the sessions come back by themselves, each resuming its conversation.

use crate::paths;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

const FILE: &str = "ccfarm.desktop";
/// Marks the entry as ccfarm's own: uninstall removes nothing else.
const MARK: &str = "X-ccfarm=true";

/// The autostart entry that runs `exe up`.
fn entry(exe: &Path) -> String {
    // Quoted as the Desktop Entry spec asks: \, ", ` and $ escaped.
    let path = exe.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"").replace('`', "\\`").replace('$', "\\$");
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=ccfarm\n\
         Comment=Start the Claude Code sessions of the farm\n\
         Exec=\"{}\" up\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n\
         X-GNOME-Autostart-Delay=10\n\
         {}\n",
        path, MARK
    )
}

/// Writes the entry into `dir`; false if it was already there as is.
fn install_into(dir: &Path, exe: &Path) -> Result<bool> {
    let f = dir.join(FILE);
    let want = entry(exe);
    match std::fs::read_to_string(&f) {
        Ok(current) if current == want => return Ok(false),
        Ok(current) if !current.contains(MARK) => {
            anyhow::bail!("{} exists and is not ccfarm's: left as it is", f.display())
        }
        _ => {}
    }
    std::fs::create_dir_all(dir)?;
    std::fs::write(&f, want)?;
    Ok(true)
}

/// Removes the entry from `dir` if ccfarm wrote it; false if there was none.
fn uninstall_from(dir: &Path) -> Result<bool> {
    let f = dir.join(FILE);
    match std::fs::read_to_string(&f) {
        Ok(current) if current.contains(MARK) => {
            std::fs::remove_file(&f)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn autostart_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::home().join(".config"))
        .join("autostart")
}

pub fn install() -> Result<()> {
    let dir = autostart_dir();
    if install_into(&dir, &paths::self_exe()).context("cannot write the autostart entry")? {
        println!("Installed {}: the farm starts (ccfarm up) when you log in.", dir.join(FILE).display());
    } else {
        println!("Already installed: {}", dir.join(FILE).display());
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let dir = autostart_dir();
    if uninstall_from(&dir)? {
        println!("Removed {}", dir.join(FILE).display());
    } else {
        println!("Nothing to remove: no autostart entry of ccfarm's in {}", dir.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ccfarm-autostart-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn the_entry_runs_up_with_the_quoted_binary_after_login() {
        let e = entry(Path::new("/home/a b/.local/bin/ccfarm"));
        assert!(e.starts_with("[Desktop Entry]\n"), "{}", e);
        assert!(e.contains("\nType=Application\n"), "{}", e);
        assert!(e.contains("\nExec=\"/home/a b/.local/bin/ccfarm\" up\n"), "{}", e);
        assert!(e.contains("\nX-GNOME-Autostart-enabled=true\n"), "{}", e);
        assert!(e.contains(&format!("\n{}\n", MARK)), "{}", e);
    }

    #[test]
    fn install_writes_once_and_uninstall_removes_only_its_own() {
        let d = tmp("own");
        let exe = Path::new("/usr/bin/ccfarm");
        assert!(install_into(&d, exe).unwrap());
        assert_eq!(std::fs::read_to_string(d.join(FILE)).unwrap(), entry(exe));
        assert!(!install_into(&d, exe).unwrap());
        // A new binary path rewrites it.
        assert!(install_into(&d, Path::new("/opt/ccfarm")).unwrap());
        assert!(uninstall_from(&d).unwrap());
        assert!(!d.join(FILE).exists());
        assert!(!uninstall_from(&d).unwrap());
        // A file of the same name that ccfarm did not write is left alone,
        // and install does not overwrite it either.
        std::fs::write(d.join(FILE), "[Desktop Entry]\nExec=mine\n").unwrap();
        assert!(!uninstall_from(&d).unwrap());
        assert!(install_into(&d, exe).is_err());
        assert_eq!(std::fs::read_to_string(d.join(FILE)).unwrap(), "[Desktop Entry]\nExec=mine\n");
        std::fs::remove_dir_all(&d).ok();
    }
}
