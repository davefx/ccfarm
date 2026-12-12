//! Several machines, one farm: which machine each session lives on, and
//! sending a command to the machine that has it.
//!
//! The hosts are listed in `sessions.toml` (`[[host]]`). Where each session
//! is now lives in `placement.toml` in the state dir, because it changes on
//! its own (a session moves when it wakes up on another machine), while the
//! sessions file is the user's. With no `[[host]]`, everything is local and
//! ccfarm behaves as it always did.

use crate::config::{Config, HostCfg};
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Session window -> host name.
pub type Placement = BTreeMap<String, String>;

pub fn placement_file() -> PathBuf {
    crate::paths::state_dir().join("placement.toml")
}

pub fn parse_placement(text: &str) -> Placement {
    #[derive(serde::Deserialize, Default)]
    struct File {
        #[serde(default)]
        placement: Placement,
    }
    toml::from_str::<File>(text).map(|f| f.placement).unwrap_or_default()
}

pub fn format_placement(p: &Placement) -> String {
    let mut out = String::from("# Where each ccfarm session lives now. Written by ccfarm.\n[placement]\n");
    for (w, h) in p {
        out.push_str(&format!("{} = {}\n", toml_key(w), toml_str(h)));
    }
    out
}

#[allow(dead_code)]
fn toml_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

#[allow(dead_code)]
fn toml_key(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        s.to_string()
    } else {
        toml_str(s)
    }
}

pub fn load_placement() -> Placement {
    std::fs::read_to_string(placement_file()).map(|t| parse_placement(&t)).unwrap_or_default()
}

pub fn save_placement(p: &Placement) -> Result<()> {
    let path = placement_file();
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, format_placement(p))?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// The configured host this machine is: `CCFARM_HOST`, else the hostname,
/// matched without regard to case. None when there are no hosts, or this
/// machine is not one of them.
pub fn local_host<'a>(hosts: &'a [HostCfg], me: &str) -> Option<&'a HostCfg> {
    hosts.iter().find(|h| h.name.eq_ignore_ascii_case(me))
}

pub fn this_machine() -> String {
    if let Ok(h) = std::env::var("CCFARM_HOST") {
        return h;
    }
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Where a session lives: its pin, else where it was last placed (if that
/// host still exists), else the first host (the coordinator). None with no
/// hosts.
pub fn host_of(hosts: &[HostCfg], placement: &Placement, window: &str, pin: Option<&str>) -> Option<String> {
    let known = |n: &str| hosts.iter().find(|h| h.name.eq_ignore_ascii_case(n)).map(|h| h.name.clone());
    if hosts.is_empty() {
        return None;
    }
    pin.and_then(known)
        .or_else(|| placement.get(window).and_then(|h| known(h)))
        .or_else(|| Some(hosts[0].name.clone()))
}

#[derive(Debug, PartialEq)]
pub enum Route {
    Local,
    Remote { host: String, address: String },
}

/// Where a command for a session runs. A session on this machine, or any
/// session when there are no hosts or this machine is not one of them,
/// runs here.
pub fn route(hosts: &[HostCfg], me: Option<&HostCfg>, host: Option<&str>) -> Route {
    match (me, host) {
        (Some(me), Some(h)) if !me.name.eq_ignore_ascii_case(h) => {
            match hosts.iter().find(|x| x.name.eq_ignore_ascii_case(h)) {
                Some(x) => Route::Remote { host: x.name.clone(), address: x.address.clone() },
                None => Route::Local,
            }
        }
        _ => Route::Local,
    }
}

/// The ssh command line that runs ccfarm with `args` on `address`. ssh
/// hands the remote side one string to its shell, so each argument is
/// quoted for it.
pub fn ssh_argv(address: &str, exe: &str, args: &[String]) -> Vec<String> {
    let mut remote = vec![crate::shell_quote(exe)];
    remote.extend(args.iter().map(|a| crate::shell_quote(a)));
    vec![
        "ssh".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=5".into(),
        address.into(),
        "--".into(),
        remote.join(" "),
    ]
}

/// The agent socket ssh must be given: none when the environment has one;
/// else ccfarm's stable link to the user's agent, if it is there. A command
/// started outside the desktop (a detached worker, an ssh login) may lack
/// SSH_AUTH_SOCK, and the keys between hosts may need the agent.
pub fn agent_for_ssh(env: Option<&str>, link: &std::path::Path, link_exists: bool) -> Option<PathBuf> {
    match env {
        Some(s) if !s.is_empty() => None,
        _ if link_exists => Some(link.to_path_buf()),
        _ => None,
    }
}

/// A command (ssh, rsync) that reaches other hosts, with an agent.
pub fn command(argv: &[String]) -> std::process::Command {
    let mut c = std::process::Command::new(&argv[0]);
    c.args(&argv[1..]);
    let link = crate::paths::agent_link();
    let env = std::env::var("SSH_AUTH_SOCK").ok();
    if let Some(sock) = agent_for_ssh(env.as_deref(), &link, link.exists()) {
        c.env("SSH_AUTH_SOCK", sock);
    }
    c
}

fn ssh_command(argv: &[String]) -> std::process::Command {
    command(argv)
}

/// Runs ccfarm on another host with `args`, its output passed through.
pub fn forward(address: &str, args: &[String]) -> Result<()> {
    let exe = crate::paths::self_exe();
    let argv = ssh_argv(address, &exe.to_string_lossy(), args);
    let st = ssh_command(&argv)
        .status()
        .with_context(|| format!("cannot run ssh to {}", address))?;
    if !st.success() {
        bail!("ccfarm on {} failed", address);
    }
    Ok(())
}

/// Runs ccfarm on another host with `args`, writing `input` to its
/// standard input; its output is passed through.
pub fn forward_with_input(address: &str, args: &[String], input: &str) -> Result<()> {
    use std::io::Write;
    let exe = crate::paths::self_exe();
    let argv = ssh_argv(address, &exe.to_string_lossy(), args);
    let mut child = ssh_command(&argv)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot run ssh to {}", address))?;
    if let Some(mut i) = child.stdin.take() {
        i.write_all(input.as_bytes())?;
    }
    if !child.wait()?.success() {
        bail!("ccfarm on {} failed", address);
    }
    Ok(())
}

/// Runs ccfarm on another host and returns its standard output.
pub fn capture_remote(address: &str, args: &[String]) -> Result<String> {
    let exe = crate::paths::self_exe();
    let argv = ssh_argv(address, &exe.to_string_lossy(), args);
    let out = ssh_command(&argv)
        .stdin(std::process::Stdio::null())
        .output()
        .with_context(|| format!("cannot run ssh to {}", address))?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Splits session names by where their commands run: the local ones, and
/// per remote host its name, address and names, in the order given.
pub fn partition(cfg: &Config, names: &[String]) -> (Vec<String>, Vec<(String, String, Vec<String>)>) {
    let me = this_machine();
    partition_with(cfg, local_host(&cfg.hosts, &me).map(|h| h.name.as_str()), &load_placement(), names)
}

pub fn partition_with(
    cfg: &Config,
    me: Option<&str>,
    placement: &Placement,
    names: &[String],
) -> (Vec<String>, Vec<(String, String, Vec<String>)>) {
    let sessions = cfg.resolve_with(me, placement);
    let me = me.and_then(|m| local_host(&cfg.hosts, m));
    let mut local = Vec::new();
    let mut remote: Vec<(String, String, Vec<String>)> = Vec::new();
    for n in names {
        let w = crate::config::sanitize_window(n);
        let host = sessions.iter().find(|s| s.name == *n || s.window == w).and_then(|s| s.host.clone());
        match route(&cfg.hosts, me, host.as_deref()) {
            Route::Local => local.push(n.clone()),
            Route::Remote { host, address } => match remote.iter_mut().find(|r| r.0 == host) {
                Some(r) => r.2.push(n.clone()),
                None => remote.push((host, address, vec![n.clone()])),
            },
        }
    }
    (local, remote)
}

/// What `up` says on a host where no session lives: where they are, for a
/// host of the farm (it still starts its tmux and watchers, ready for
/// sessions to move in); an error anywhere else, as there is nothing to do.
pub fn nothing_here(hosts: &[HostCfg], me: Option<&str>, all: &[crate::config::Session]) -> Result<String> {
    let Some(me) = me.filter(|_| !hosts.is_empty()) else {
        bail!("none of the configured folders exists");
    };
    let mut counts: Vec<(String, usize)> = Vec::new();
    for s in all.iter().filter(|s| !s.local) {
        let h = s.host.clone().unwrap_or_default();
        match counts.iter_mut().find(|c| c.0 == h) {
            Some(c) => c.1 += 1,
            None => counts.push((h, 1)),
        }
    }
    let list: Vec<String> = counts.iter().map(|(h, n)| format!("{} ({})", h, n)).collect();
    Ok(format!("No session lives on {} yet; the others live on {}.", me, list.join(", ")))
}

/// One row of `ccfarm list`, as hosts exchange it.
#[derive(Debug, PartialEq, Clone)]
pub struct Row {
    pub name: String,
    pub kib: u64,
    pub idle_secs: u64,
    pub state: String,
}

pub fn format_rows(rows: &[Row]) -> String {
    rows.iter()
        .map(|r| format!("{}\t{}\t{}\t{}\n", r.name.replace(['\t', '\n'], " "), r.kib, r.idle_secs, r.state.replace(['\t', '\n'], " ")))
        .collect()
}

pub fn parse_rows(text: &str) -> Vec<Row> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.splitn(4, '\t');
            Some(Row {
                name: f.next()?.to_string(),
                kib: f.next()?.parse().ok()?,
                idle_secs: f.next()?.parse().ok()?,
                state: f.next()?.to_string(),
            })
        })
        .collect()
}

/// Copies the sessions file and the placement to every other host, so
/// each one routes commands the same way.
pub fn sync(cfg: &Config) -> Result<()> {
    let me_name = this_machine();
    let me = local_host(&cfg.hosts, &me_name);
    for h in &cfg.hosts {
        if me.map_or(false, |m| m.name == h.name) {
            continue;
        }
        for (src, dst) in [
            (crate::paths::config_file(), "~/.config/ccfarm/"),
            (placement_file(), "~/.local/state/ccfarm/"),
        ] {
            if !src.exists() {
                continue;
            }
            let ok = command(&["ssh".into(), "-o".into(), "BatchMode=yes".into(), "-o".into(), "ConnectTimeout=5".into(), h.address.clone(), "mkdir".into(), "-p".into(), dst.into()])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
                && command(&["rsync".into(), "-a".into(), "-e".into(), "ssh -o BatchMode=yes".into(), src.to_string_lossy().into_owned(), format!("{}:{}", h.address, dst)])
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
            if !ok {
                bail!("cannot copy {} to {}", src.display(), h.name);
            }
        }
        println!("{}: sessions file and placement copied.", h.name);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts() -> Vec<HostCfg> {
        vec![
            HostCfg { name: "alpha".into(), address: "192.0.2.10".into() },
            HostCfg { name: "beta".into(), address: "192.0.2.11".into() },
        ]
    }

    #[test]
    fn placement_survives_a_round_trip_with_odd_names() {
        let mut p = Placement::new();
        p.insert("Caf_".into(), "beta".into());
        p.insert("odd name \"x\"".into(), "alpha".into());
        assert_eq!(parse_placement(&format_placement(&p)), p);
    }

    #[test]
    fn a_missing_or_broken_placement_is_empty() {
        assert!(parse_placement("").is_empty());
        assert!(parse_placement("not toml [").is_empty());
    }

    #[test]
    fn this_machine_is_found_among_the_hosts_regardless_of_case() {
        let h = hosts();
        assert_eq!(local_host(&h, "Beta").map(|h| h.name.as_str()), Some("beta"));
        assert!(local_host(&h, "elsewhere").is_none());
    }

    #[test]
    fn a_session_lives_on_its_pin_then_its_placement_then_the_first_host() {
        let h = hosts();
        let mut p = Placement::new();
        p.insert("builder".into(), "beta".into());
        assert_eq!(host_of(&h, &p, "builder", None).as_deref(), Some("beta"));
        assert_eq!(host_of(&h, &p, "builder", Some("alpha")).as_deref(), Some("alpha"));
        assert_eq!(host_of(&h, &p, "other", None).as_deref(), Some("alpha"));
    }

    #[test]
    fn a_placement_on_a_host_no_longer_listed_falls_back_to_the_first() {
        let h = hosts();
        let mut p = Placement::new();
        p.insert("x".into(), "gone".into());
        assert_eq!(host_of(&h, &p, "x", None).as_deref(), Some("alpha"));
        assert_eq!(host_of(&h, &p, "x", Some("gone")).as_deref(), Some("alpha"));
    }

    #[test]
    fn without_hosts_no_session_has_one() {
        assert_eq!(host_of(&[], &Placement::new(), "x", Some("alpha")), None);
    }

    #[test]
    fn commands_for_sessions_elsewhere_go_to_that_host() {
        let h = hosts();
        let me = local_host(&h, "alpha");
        assert_eq!(route(&h, me, Some("alpha")), Route::Local);
        assert_eq!(
            route(&h, me, Some("beta")),
            Route::Remote { host: "beta".into(), address: "192.0.2.11".into() }
        );
    }

    #[test]
    fn without_hosts_or_off_the_list_everything_is_local() {
        let h = hosts();
        assert_eq!(route(&[], None, None), Route::Local);
        assert_eq!(route(&h, None, Some("beta")), Route::Local);
    }

    #[test]
    fn the_ssh_command_quotes_each_argument_for_the_remote_shell() {
        let argv = ssh_argv(
            "192.0.2.11",
            "/home/u/.local/bin/ccfarm",
            &["send".into(), "Café".into(), "it's $HOME; rm -rf x".into()],
        );
        assert_eq!(&argv[..7], ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "192.0.2.11", "--"]);
        assert_eq!(
            argv[7],
            r#"'/home/u/.local/bin/ccfarm' 'send' 'Café' 'it'\''s $HOME; rm -rf x'"#
        );
    }

    #[test]
    fn names_are_split_between_this_host_and_the_others() {
        let cfg: Config = toml::from_str(
            "[[host]]\nname = \"alpha\"\naddress = \"a\"\n[[host]]\nname = \"beta\"\naddress = \"r\"\n\
             [[session]]\npath = \"/tmp\"\nname = \"Café\"\n\
             [[session]]\npath = \"/tmp\"\nname = \"builder\"\n\
             [[session]]\npath = \"/tmp\"\nname = \"mailer\"\n",
        )
        .unwrap();
        let mut p = Placement::new();
        p.insert("Caf_".into(), "beta".into());
        p.insert("mailer".into(), "beta".into());
        let names: Vec<String> = ["Café", "builder", "mailer", "unknown"].iter().map(|s| s.to_string()).collect();
        let (local, remote) = partition_with(&cfg, Some("alpha"), &p, &names);
        // An unknown name stays here, for the local command to report it.
        assert_eq!(local, ["builder", "unknown"]);
        assert_eq!(remote, vec![("beta".to_string(), "r".to_string(), vec!["Café".to_string(), "mailer".to_string()])]);
        // Seen from beta, it is the other way round.
        let (local, remote) = partition_with(&cfg, Some("beta"), &p, &names);
        assert_eq!(local, ["Café", "mailer", "unknown"]);
        assert_eq!(remote[0].0, "alpha");
        assert_eq!(remote[0].2, ["builder"]);
    }

    #[test]
    fn without_an_agent_in_the_environment_ssh_gets_the_stable_link() {
        let link = std::path::Path::new("/home/u/.ssh/agent.sock");
        assert_eq!(agent_for_ssh(None, link, true), Some(link.to_path_buf()));
        assert_eq!(agent_for_ssh(Some(""), link, true), Some(link.to_path_buf()));
        assert_eq!(agent_for_ssh(Some("/run/x"), link, true), None);
        assert_eq!(agent_for_ssh(None, link, false), None);
    }

    fn session(name: &str, host: Option<&str>, local: bool) -> crate::config::Session {
        crate::config::Session {
            dir: "/tmp".into(),
            name: name.into(),
            window: name.into(),
            model: None,
            chrome: None,
            auto_suspend: true,
            host: host.map(str::to_string),
            local,
            prefer: None,
        }
    }

    #[test]
    fn a_host_with_no_sessions_yet_is_told_where_they_are() {
        let all = vec![
            session("a", Some("alpha"), false),
            session("b", Some("alpha"), false),
            session("c", Some("other"), false),
        ];
        let note = nothing_here(&hosts(), Some("beta"), &all).unwrap();
        assert_eq!(note, "No session lives on beta yet; the others live on alpha (2), other (1).");
    }

    #[test]
    fn a_single_machine_with_no_folders_is_still_an_error() {
        assert!(nothing_here(&[], None, &[]).is_err());
        // A machine that is not one of the hosts is not part of the farm.
        assert!(nothing_here(&hosts(), None, &[session("a", Some("alpha"), false)]).is_err());
    }

    #[test]
    fn list_rows_survive_a_round_trip_and_junk_lines_are_skipped() {
        let rows = vec![
            Row { name: "Cool Candle & Co".into(), kib: 340000, idle_secs: 61, state: "busy: working".into() },
            Row { name: "x".into(), kib: 0, idle_secs: 0, state: "suspended".into() },
        ];
        let text = format!("garbage\n{}", format_rows(&rows));
        assert_eq!(parse_rows(&text), rows);
    }
}
