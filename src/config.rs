use crate::paths;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const TEMPLATE: &str = r#"# Claude Code sessions orchestrated by ccfarm.
#
# tmux_session = "cc"        # name of the tmux session (optional)
# remote_control_watch = true
# model = "opus"             # default model for every session (optional)
# chrome = true              # Claude in Chrome on (false: off) in every session (optional)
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
    /// Claude in Chrome for every session that does not say otherwise:
    /// `claude --chrome` or `--no-chrome`. Unset leaves Claude Code's default.
    #[serde(default)]
    pub chrome: Option<bool>,
    #[serde(default)]
    pub auto_suspend: AutoSuspend,
    #[serde(default, rename = "session")]
    pub sessions: Vec<SessionCfg>,
    /// The machines of the farm. The first one coordinates: it holds the
    /// placement and is where a session lives until placed elsewhere.
    #[serde(default, rename = "host")]
    pub hosts: Vec<HostCfg>,
    #[serde(default)]
    pub mcp: McpCfg,
}

/// `[mcp]`: what `ccfarm mcp` lets an MCP client see and do.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct McpCfg {
    /// Sessions it may reach, by name; empty means all of them.
    pub expose: Vec<String>,
    /// A reply longer than this is cut.
    pub max_response_chars: usize,
    /// How long `send_message` waits for the reply before handing back a task.
    pub default_wait_seconds: u64,
    /// The longest message it accepts; 0, the default, means no limit.
    pub max_text_chars: usize,
    /// Messages per session and minute.
    pub max_sends_per_minute: usize,
    /// Messages of ours a session may have pending at once; `force` goes past it.
    pub max_queued: usize,
}

impl Default for McpCfg {
    fn default() -> Self {
        McpCfg {
            expose: Vec::new(),
            max_response_chars: 4000,
            default_wait_seconds: 0,
            max_text_chars: 0,
            max_sends_per_minute: 6,
            max_queued: 20,
        }
    }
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
    /// Overrides the top-level `chrome` for this session alone.
    pub chrome: Option<bool>,
    /// `false` keeps mem-watch away from this session.
    pub auto_suspend: Option<bool>,
    /// Host it must always live on.
    pub pin: Option<String>,
    /// Host it would rather live on, when there is room.
    pub prefer: Option<String>,
    /// `false` keeps it out of reach of `ccfarm mcp`.
    pub mcp: Option<bool>,
}

/// A resolved session: absolute folder, name and tmux window.
#[derive(Debug, Clone)]
pub struct Session {
    pub dir: PathBuf,
    pub name: String,
    pub window: String,
    /// Already resolved: session override, else the file default, else None.
    pub model: Option<String>,
    /// Claude in Chrome on or off; None leaves Claude Code's default.
    pub chrome: Option<bool>,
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

    /// The names of the sessions an MCP client may reach: those in
    /// `[mcp] expose` (all, when it is empty) not marked `mcp = false`.
    pub fn mcp_sessions(&self) -> Vec<String> {
        self.sessions
            .iter()
            .filter(|s| s.mcp != Some(false))
            .filter_map(|s| {
                s.name.clone().or_else(|| {
                    paths::expand_tilde(&s.path).file_name().map(|n| n.to_string_lossy().to_string())
                })
            })
            .filter(|n| self.mcp.expose.is_empty() || self.mcp.expose.contains(n))
            .collect()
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
            let chrome = s.chrome.or(self.chrome);
            let auto_suspend = s.auto_suspend.unwrap_or(true);
            out.push(Session { dir, name, window, model, chrome, auto_suspend, host, local, prefer: s.prefer.clone() });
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
name = "alpha"
address = "192.0.2.10"

[[host]]
name = "beta"
address = "192.0.2.11"

[[session]]
path = "/tmp"
name = "here"

[[session]]
path = "/nonexistent/ccfarm-test/elsewhere"
name = "elsewhere"
prefer = "beta"

[[session]]
path = "/nonexistent/ccfarm-test/missing"
name = "missing"

[[session]]
path = "/tmp"
name = "pinned"
pin = "alpha"
"#;

    fn placed() -> crate::farm::Placement {
        let mut p = crate::farm::Placement::new();
        p.insert("elsewhere".into(), "beta".into());
        p.insert("pinned".into(), "beta".into());
        p
    }

    #[test]
    fn chrome_is_the_file_default_unless_a_session_says_otherwise() {
        let c: Config = toml::from_str(
            r#"
chrome = true
[[session]]
path = "/tmp"
name = "a"
[[session]]
path = "/tmp"
name = "b"
chrome = false
"#,
        )
        .unwrap();
        let all = c.resolve_with(None, &crate::farm::Placement::new());
        assert_eq!(all[0].chrome, Some(true));
        assert_eq!(all[1].chrome, Some(false));
        // Not said anywhere: Claude Code's own default.
        let c: Config = toml::from_str("[[session]]\npath = \"/tmp\"\n").unwrap();
        assert_eq!(c.resolve_with(None, &crate::farm::Placement::new())[0].chrome, None);
    }

    #[test]
    fn hosts_pin_and_prefer_are_read() {
        let c: Config = toml::from_str(TWO_HOSTS).unwrap();
        assert_eq!(c.hosts.len(), 2);
        assert_eq!(c.hosts[1].address, "192.0.2.11");
        assert_eq!(c.sessions[1].prefer.as_deref(), Some("beta"));
        assert_eq!(c.sessions[3].pin.as_deref(), Some("alpha"));
    }

    #[test]
    fn a_session_on_another_host_is_kept_although_its_folder_is_not_here() {
        let c: Config = toml::from_str(TWO_HOSTS).unwrap();
        let all = c.resolve_with(Some("alpha"), &placed());
        let names: Vec<&str> = all.iter().map(|s| s.name.as_str()).collect();
        // "missing" lives here (first host) and its folder does not exist.
        assert_eq!(names, ["here", "elsewhere", "pinned"]);
        let e = all.iter().find(|s| s.name == "elsewhere").unwrap();
        assert_eq!(e.host.as_deref(), Some("beta"));
        assert!(!e.local);
        assert_eq!(e.dir, std::path::PathBuf::from("/nonexistent/ccfarm-test/elsewhere"));
        let p = all.iter().find(|s| s.name == "pinned").unwrap();
        assert_eq!(p.host.as_deref(), Some("alpha"));
        assert!(p.local);
    }

    #[test]
    fn on_the_other_host_the_local_ones_are_the_others() {
        let c: Config = toml::from_str(TWO_HOSTS).unwrap();
        let all = c.resolve_with(Some("beta"), &placed());
        // "elsewhere" lives on beta, but its folder does not exist there
        // either: skipped. Everything else is remote and kept.
        let names: Vec<&str> = all.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["here", "missing", "pinned"]);
        assert!(all.iter().all(|s| !s.local));
    }

    #[test]
    fn mcp_settings_and_who_is_exposed() {
        let c: Config = toml::from_str(
            "[mcp]\nexpose = [\"a\", \"b\"]\nmax_response_chars = 100\n\n[[session]]\npath = \"/tmp\"\nname = \"a\"\n\n[[session]]\npath = \"/tmp\"\nname = \"b\"\nmcp = false\n\n[[session]]\npath = \"/tmp\"\nname = \"c\"\n",
        )
        .unwrap();
        assert_eq!(c.mcp.max_response_chars, 100);
        assert_eq!(c.mcp.default_wait_seconds, 0);
        assert_eq!(c.mcp.max_text_chars, 0, "no limit by default");
        assert_eq!(c.mcp.max_queued, 20);
        assert_eq!(c.mcp_sessions(), vec!["a".to_string()]);
        let all: Config = toml::from_str("[[session]]\npath = \"/tmp\"\nname = \"x\"\n").unwrap();
        assert_eq!(all.mcp_sessions(), vec!["x".to_string()]);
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
