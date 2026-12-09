use crate::paths;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const TEMPLATE: &str = r#"# Claude Code sessions orchestrated by ccfarm.
#
# tmux_session = "cc"        # name of the tmux session (optional)
# remote_control_watch = true
# model = "opus"             # default model for every session (optional)
#
# [auto_suspend]             # free memory from idle sessions (optional)
# enabled = true
# idle_minutes = 60

[[session]]
path = "~/projects/api"
name = "refactor-auth"

[[session]]
path = "~/projects/api"
name = "bug-webhooks"
model = "claude-opus-4-8"    # overrides the default above

[[session]]
path = "~/web"
# no "name": the folder name is used
# no "model": the default above, or Claude Code's own if there is none
"#;

#[derive(Debug, Deserialize)]
pub struct Config {
    #[serde(default = "default_tmux_session")]
    pub tmux_session: String,
    #[serde(default = "default_true")]
    pub remote_control_watch: bool,
    /// Default model for every session that does not name its own.
    /// Passed to `claude --model` verbatim: an alias ("opus", "sonnet") or a
    /// full id ("claude-opus-4-8"). Not validated here — the list of valid
    /// names belongs to Claude Code, not to ccfarm.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub auto_suspend: AutoSuspend,
    #[serde(default, rename = "session")]
    pub sessions: Vec<SessionCfg>,
    /// The machines of the farm. The first one coordinates: it holds the
    /// placement and is where a session lives until placed elsewhere.
    #[serde(default, rename = "host")]
    pub hosts: Vec<HostCfg>,
}

/// `[[host]]`: a machine of the farm, reached over ssh.
#[derive(Debug, Deserialize, Clone)]
pub struct HostCfg {
    pub name: String,
    pub address: String,
}

/// `[auto_suspend]`: the mem-watch window suspends idle sessions before the
/// OOM killer starts picking windows itself.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct AutoSuspend {
    pub enabled: bool,
    /// Memory pressure (PSI "full" avg60, %) of the user's systemd cgroup
    /// that triggers a suspension. systemd-oomd's default limit is 50-60%
    /// sustained for 20 s, so this must sit below it.
    pub max_pressure: f64,
    /// Available RAM plus free swap, in MB, below which one is suspended.
    pub min_available_mb: u64,
    /// Under pressure, sessions idle at least this long go first.
    pub min_idle_minutes: u64,
    /// Suspend any session idle this long even without pressure; 0 = never.
    pub idle_minutes: u64,
}

impl Default for AutoSuspend {
    fn default() -> Self {
        AutoSuspend {
            enabled: false,
            max_pressure: 25.0,
            min_available_mb: 2048,
            min_idle_minutes: 30,
            idle_minutes: 0,
        }
    }
}

fn default_tmux_session() -> String {
    "cc".to_string()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct SessionCfg {
    pub path: String,
    pub name: Option<String>,
    /// Overrides the top-level `model` for this session alone.
    pub model: Option<String>,
    /// `false` keeps mem-watch away from this session.
    pub auto_suspend: Option<bool>,
    /// Host it must always live on.
    pub pin: Option<String>,
    /// Host it would rather live on, when there is room.
    pub prefer: Option<String>,
}

/// A resolved session: absolute folder, name and tmux window.
#[derive(Debug, Clone)]
pub struct Session {
    pub dir: PathBuf,
    pub name: String,
    pub window: String,
    /// Already resolved: session override, else the file default, else None.
    pub model: Option<String>,
    /// mem-watch may suspend it.
    pub auto_suspend: bool,
    /// Host it lives on; None when the farm has no hosts.
    pub host: Option<String>,
    /// It lives on this machine.
    pub local: bool,
    /// Host it would rather live on (read by the balancing on wake, a later step).
    #[allow(dead_code)]
    pub prefer: Option<String>,
}

impl Config {
    pub fn load(file: Option<&Path>) -> Result<Config> {
        let path = file.map(|p| p.to_path_buf()).unwrap_or_else(paths::config_file);

        if !path.exists() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).ok();
            }
            std::fs::write(&path, TEMPLATE)
                .with_context(|| format!("cannot create {}", path.display()))?;
            bail!(
                "Created the template {}. Add your sessions and run me again.",
                path.display()
            );
        }

        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text)
            .with_context(|| format!("syntax error in {}", path.display()))?;

        if let Ok(s) = std::env::var("CCFARM_SESSION") {
            cfg.tmux_session = s;
        }
        if let Ok(m) = std::env::var("CCFARM_MODEL") {
            cfg.model = Some(m);
        }
        if cfg.sessions.is_empty() {
            bail!("no session is defined in {}", path.display());
        }
        Ok(cfg)
    }

    /// The sessions that live on this machine.
    pub fn resolve(&self) -> Vec<Session> {
        self.resolve_all().into_iter().filter(|s| s.local).collect()
    }

    /// Every session of the farm, wherever it lives.
    pub fn resolve_all(&self) -> Vec<Session> {
        let me = crate::farm::this_machine();
        let me = crate::farm::local_host(&self.hosts, &me).map(|h| h.name.clone());
        self.resolve_with(me.as_deref(), &crate::farm::load_placement())
    }

    /// Resolves paths, names and hosts, warning about folders that do not
    /// exist. `me` is this machine's host name: a session living on another
    /// host keeps its path as written, since its folder is over there.
    pub fn resolve_with(&self, me: Option<&str>, placement: &crate::farm::Placement) -> Vec<Session> {
        let mut out: Vec<Session> = Vec::new();
        for s in &self.sessions {
            let raw = paths::expand_tilde(&s.path);
            let guess = s.name.clone().unwrap_or_else(|| {
                raw.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "session".into())
            });
            let host = crate::farm::host_of(&self.hosts, placement, &sanitize_window(&guess), s.pin.as_deref());
            // Off the host list, or no hosts at all: everything is here.
            let local = match (&host, me) {
                (Some(h), Some(me)) => h.eq_ignore_ascii_case(me),
                _ => true,
            };
            let dir = if !local {
                raw
            } else {
                match raw.canonicalize() {
                    Ok(d) if d.is_dir() => d,
                    _ => {
                        eprintln!("Warning: '{}' does not exist, skipping.", raw.display());
                        continue;
                    }
                }
            };
            let name = s.name.clone().unwrap_or_else(|| {
                dir.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "session".into())
            });
            let window = sanitize_window(&name);

            if out.iter().any(|o| o.window == window) {
                eprintln!("Warning: duplicated name '{}', skipping the repeat.", name);
                continue;
            }
            let model = s.model.clone().or_else(|| self.model.clone());
            let auto_suspend = s.auto_suspend.unwrap_or(true);
            out.push(Session { dir, name, window, model, auto_suspend, host, local, prefer: s.prefer.clone() });
        }
        out
    }
}

/// tmux allows neither '.' nor ':' in window names.
pub fn sanitize_window(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(40)
        .collect();
    if s.is_empty() {
        "session".into()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_HOSTS: &str = r#"
[[host]]
name = "antero"
address = "192.168.3.7"

[[host]]
name = "radbodo"
address = "192.168.3.205"

[[session]]
path = "/tmp"
name = "here"

[[session]]
path = "/nonexistent/ccfarm-test/elsewhere"
name = "elsewhere"
prefer = "radbodo"

[[session]]
path = "/nonexistent/ccfarm-test/missing"
name = "missing"

[[session]]
path = "/tmp"
name = "pinned"
pin = "antero"
"#;

    fn placed() -> crate::farm::Placement {
        let mut p = crate::farm::Placement::new();
        p.insert("elsewhere".into(), "radbodo".into());
        p.insert("pinned".into(), "radbodo".into());
        p
    }

    #[test]
    fn hosts_pin_and_prefer_are_read() {
        let c: Config = toml::from_str(TWO_HOSTS).unwrap();
        assert_eq!(c.hosts.len(), 2);
        assert_eq!(c.hosts[1].address, "192.168.3.205");
        assert_eq!(c.sessions[1].prefer.as_deref(), Some("radbodo"));
        assert_eq!(c.sessions[3].pin.as_deref(), Some("antero"));
    }

    #[test]
    fn a_session_on_another_host_is_kept_although_its_folder_is_not_here() {
        let c: Config = toml::from_str(TWO_HOSTS).unwrap();
        let all = c.resolve_with(Some("antero"), &placed());
        let names: Vec<&str> = all.iter().map(|s| s.name.as_str()).collect();
        // "missing" lives here (first host) and its folder does not exist.
        assert_eq!(names, ["here", "elsewhere", "pinned"]);
        let e = all.iter().find(|s| s.name == "elsewhere").unwrap();
        assert_eq!(e.host.as_deref(), Some("radbodo"));
        assert!(!e.local);
        assert_eq!(e.dir, std::path::PathBuf::from("/nonexistent/ccfarm-test/elsewhere"));
        let p = all.iter().find(|s| s.name == "pinned").unwrap();
        assert_eq!(p.host.as_deref(), Some("antero"));
        assert!(p.local);
    }

    #[test]
    fn on_the_other_host_the_local_ones_are_the_others() {
        let c: Config = toml::from_str(TWO_HOSTS).unwrap();
        let all = c.resolve_with(Some("radbodo"), &placed());
        // "elsewhere" lives on radbodo, but its folder does not exist there
        // either: skipped. Everything else is remote and kept.
        let names: Vec<&str> = all.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["here", "missing", "pinned"]);
        assert!(all.iter().all(|s| !s.local));
    }

    #[test]
    fn without_hosts_every_session_is_local_and_hostless() {
        let c: Config = toml::from_str("[[session]]\npath = \"/tmp\"\nname = \"a\"\n").unwrap();
        let all = c.resolve_with(None, &crate::farm::Placement::new());
        assert_eq!(all.len(), 1);
        assert!(all[0].local);
        assert_eq!(all[0].host, None);
    }
}
