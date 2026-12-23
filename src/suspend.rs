//! Suspending and restoring sessions to free memory.
//!
//! Suspending replaces the window's process (the restart loop and its
//! `claude`) with a small waiting screen, through `respawn-pane -k`. The
//! conversation is already on disk, so nothing is lost but what was running
//! at that moment, which is why busy sessions are refused. Restoring puts
//! the restart loop back, and it resumes the conversation by id. Both work
//! on windows started by older ccfarm builds, since only tmux is involved.

use crate::config::{self, Config, Session};
use crate::leftovers as lo;
use crate::outbox;
use crate::transcripts;
use crate::tmux::{self, Pane};
use anyhow::{bail, Result};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The pane runs the waiting screen rather than the restart loop.
fn is_suspended(p: &Pane) -> bool {
    p.start_command.contains("'parked'")
}

/// Why a session must not be suspended now, if it must not. Two sources:
/// the pane (Claude Code mid-turn, or background shells in its status
/// line — a heuristic on its wording, like rc-watch) and the transcript
/// (background tasks that have not reported back, a pending wake-up, or a
/// turn left unanswered), which also covers work that leaves no trace on
/// screen.
fn busy_reason(s: &Session, p: &Pane) -> Option<String> {
    busy_reason_with(p, activity_of(s, p).as_ref())
}

/// `busy_reason`, with the session's activity already read.
fn busy_reason_with(p: &Pane, a: Option<&transcripts::Activity>) -> Option<String> {
    let live = shells_matter(a.as_ref().and_then(|a| a.last_message), std::time::SystemTime::now());
    if let Some(text) = tmux::capture_pane(&p.window_id, 0) {
        // A permission prompt, a question or the folder trust dialog waits
        // for you with no "esc to interrupt" on screen.
        if crate::stuck::awaiting(&text).is_some() {
            return Some("waiting for your answer".into());
        }
        let tail: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).rev().take(6).collect();
        for l in tail {
            if l.contains("esc to interrupt") {
                return Some("working".into());
            }
            let words: Vec<&str> = l.split(|c: char| c.is_whitespace() || c == '·' || c == ',').filter(|w| !w.is_empty()).collect();
            if live && words.windows(2).any(|w| w[0].parse::<u32>().map_or(false, |n| n > 0) && w[1].starts_with("shell")) {
                return Some("background shells".into());
            }
        }
    }
    let a = a?;
    // A shell or monitor that died or timed out may never report back:
    // only one with a live process counts.
    if live && !a.pending_tasks.is_empty() && tool_shells(p.pid) > 0 {
        return Some(format!("{} background task(s)", a.pending_tasks.len()));
    }
    if !a.pending_agents.is_empty() {
        return Some(format!("{} background agent(s)", a.pending_agents.len()));
    }
    if a.wakeup_pending {
        return Some("wake-up scheduled".into());
    }
    let recent = a.last_message.and_then(|t| t.elapsed().ok()).map_or(false, |d| d.as_secs() < 6 * 3600);
    if a.turn_open && recent {
        return Some("turn unfinished".into());
    }
    None
}

/// How long a conversation may stay silent before the background shells it
/// left running stop counting as work: a forgotten preview server or a
/// wait loop that never ends would otherwise keep the session "busy" for
/// days, beyond the reach of suspend and restart.
const STALE_SHELLS: Duration = Duration::from_secs(6 * 3600);

/// Whether background shells and tasks still keep the session busy, given
/// the last message in its transcript. With no transcript to go by they
/// do, to stay on the safe side.
fn shells_matter(last_message: Option<std::time::SystemTime>, now: std::time::SystemTime) -> bool {
    last_message.map_or(true, |t| now.duration_since(t).map_or(true, |d| d < STALE_SHELLS))
}

fn is_busy(s: &Session, p: &Pane) -> bool {
    busy_reason(s, p).is_some()
}

/// Shells Claude Code's Bash tool runs (they source its shell snapshot)
/// still alive under `pid`, background tasks and monitors included.
fn tool_shells(pid: u32) -> usize {
    let parents = parents();
    let mut count = 0;
    let mut stack = vec![pid];
    while let Some(p) = stack.pop() {
        let cmd = std::fs::read(format!("/proc/{}/cmdline", p)).unwrap_or_default();
        if String::from_utf8_lossy(&cmd).contains("/shell-snapshots/") {
            count += 1;
        }
        stack.extend(parents.iter().filter(|(_, pp)| **pp == p).map(|(c, _)| *c));
    }
    count
}

/// Seconds since `pid` started and its start time in clock ticks since boot
/// (with the pid, a key no later process shares), from /proc.
fn proc_start(pid: u32) -> Option<(u64, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    // Fields resume after the last ')': state is the 3rd, starttime the 22nd.
    let rest = stat.rsplit_once(')')?.1;
    let ticks: u64 = rest.split_whitespace().nth(19)?.parse().ok()?;
    let uptime: f64 = std::fs::read_to_string("/proc/uptime").ok()?.split_whitespace().next()?.parse().ok()?;
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let hz = if hz > 0 { hz as u64 } else { 100 };
    Some(((uptime as u64).saturating_sub(ticks / hz), ticks))
}

/// The Bash tool shells alive under `pid` (one per task, not its
/// subshells).
fn live_shells(pid: u32, parents: &HashMap<u32, u32>) -> Vec<lo::Leftover> {
    let mut found: Vec<(u32, String)> = Vec::new();
    let mut stack = vec![pid];
    while let Some(p) = stack.pop() {
        let cmd = std::fs::read(format!("/proc/{}/cmdline", p)).unwrap_or_default();
        if let Some(c) = lo::tool_command(&String::from_utf8_lossy(&cmd)) {
            found.push((p, c));
        }
        stack.extend(parents.iter().filter(|(_, pp)| **pp == p).map(|(c, _)| *c));
    }
    let pids: Vec<u32> = found.iter().map(|(p, _)| *p).collect();
    let top = lo::outermost(&pids, parents);
    found
        .into_iter()
        .filter(|(p, _)| top.contains(p))
        .filter_map(|(p, what)| {
            let (age_secs, ticks) = proc_start(p)?;
            Some(lo::Leftover { kind: lo::Kind::Shell, id: p.to_string(), age_secs, what, key: format!("pid:{}:{}", p, ticks) })
        })
        .collect()
}

/// Processes of this user left running on their own: reparented to
/// systemd (or init) because whatever started them is gone, and not a
/// service of their own. Each with the paths that may say whose they are:
/// its working folder and the absolute paths in its command line.
fn detached(parents: &HashMap<u32, u32>) -> Vec<(Vec<String>, lo::Leftover)> {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::getuid() };
    let comm = |p: u32| std::fs::read_to_string(format!("/proc/{}/comm", p)).unwrap_or_default().trim().to_string();
    let mut out = Vec::new();
    for (&pid, &ppid) in parents {
        if std::fs::metadata(format!("/proc/{}", pid)).map_or(true, |m| m.uid() != uid) {
            continue;
        }
        if ppid != 1 && comm(ppid) != "systemd" {
            continue;
        }
        // Services are no leftovers.
        let cgroup = std::fs::read_to_string(format!("/proc/{}/cgroup", pid)).unwrap_or_default();
        if cgroup.trim_end().ends_with(".service") {
            continue;
        }
        let raw = std::fs::read(format!("/proc/{}/cmdline", pid)).unwrap_or_default();
        let cmdline = String::from_utf8_lossy(&raw).to_string();
        if cmdline.is_empty() || !lo::could_be_leftover(&comm(pid), &cmdline) {
            continue;
        }
        let mut paths: Vec<String> = cmdline.split('\0').filter(|a| a.starts_with('/')).map(String::from).collect();
        if let Ok(cwd) = std::fs::read_link(format!("/proc/{}/cwd", pid)) {
            let cwd = cwd.display().to_string();
            paths.push(cwd.trim_end_matches(" (deleted)").to_string());
        }
        let Some((age_secs, ticks)) = proc_start(pid) else { continue };
        let what = lo::tool_command(&cmdline).unwrap_or_else(|| lo::one_line(&cmdline));
        out.push((paths, lo::Leftover { kind: lo::Kind::Process, id: pid.to_string(), age_secs, what, key: format!("pid:{}:{}", pid, ticks) }));
    }
    out
}

/// Running docker containers, or none when docker is missing or refuses.
fn containers() -> Vec<lo::Container> {
    use std::process::Command;
    let Ok(ids) = Command::new("docker").args(["ps", "-q"]).output() else { return Vec::new() };
    let ids: Vec<String> = String::from_utf8_lossy(&ids.stdout).split_whitespace().map(String::from).collect();
    if ids.is_empty() {
        return Vec::new();
    }
    let format = "{{.Name}}|{{.State.StartedAt}}|{{.Config.Image}}|{{index .Config.Labels \"com.docker.compose.project.working_dir\"}}|{{range .Mounts}}{{.Source}};{{end}}";
    let Ok(out) = Command::new("docker").arg("inspect").arg("--format").arg(format).args(&ids).output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout).lines().filter_map(lo::parse_container).collect()
}

/// Everything each session has left running, by index into `farm`. When
/// two sessions share a folder, a running one takes it.
fn leftovers_of(farm: &[(Session, Pane)]) -> HashMap<usize, Vec<lo::Leftover>> {
    let parents = parents();
    // Running sessions first, so they win ties over suspended ones.
    let mut order: Vec<usize> = (0..farm.len()).collect();
    order.sort_by_key(|&i| is_suspended(&farm[i].1));
    let dirs: Vec<String> = order.iter().map(|&i| farm[i].0.dir.display().to_string()).collect();
    let tmp_root = format!("/tmp/claude-{}", unsafe { libc::getuid() });
    let home = crate::paths::home().display().to_string();
    let mut out: HashMap<usize, Vec<lo::Leftover>> = HashMap::new();
    for (i, (_, p)) in farm.iter().enumerate() {
        if !is_suspended(p) {
            let shells = live_shells(p.pid, &parents);
            if !shells.is_empty() {
                out.entry(i).or_default().extend(shells);
            }
        }
    }
    for (paths, item) in detached(&parents) {
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        if let Some(j) = lo::owner_by_path(&refs, &dirs, &tmp_root, &home) {
            out.entry(order[j]).or_default().push(item);
        }
    }
    let now = std::time::SystemTime::now();
    for c in containers() {
        let mut paths: Vec<&str> = c.mounts.iter().map(String::as_str).collect();
        if let Some(d) = &c.compose_dir {
            paths.push(d);
        }
        let owner = lo::owner_by_path(&paths, &dirs, &tmp_root, &home).or_else(|| lo::owner_by_name(&c.name, &dirs));
        let Some(j) = owner else { continue };
        let age_secs = c.started.and_then(|t| now.duration_since(t).ok()).map_or(0, |d| d.as_secs());
        let what = match &c.compose_dir {
            Some(d) => format!("{} (compose in {})", c.image, d),
            None => c.image.clone(),
        };
        out.entry(order[j]).or_default().push(lo::Leftover {
            kind: lo::Kind::Container,
            id: c.name.clone(),
            age_secs,
            what,
            key: format!("container:{}", c.name),
        });
    }
    out
}

fn kept_file() -> std::path::PathBuf {
    crate::paths::state_dir().join("keep.txt")
}

/// `ccfarm leftovers`: what each session has left running (background
/// shells, detached processes, docker containers), oldest first, with the
/// key `ccfarm keep` takes.
pub fn leftovers() -> Result<()> {
    let farm = farm()?;
    let kept = lo::parse_kept(&std::fs::read_to_string(kept_file()).unwrap_or_default());
    let mut all = leftovers_of(&farm);
    let mut idx: Vec<usize> = all.keys().copied().collect();
    idx.sort_by_key(|&i| farm[i].0.name.clone());
    for i in idx {
        let list = all.get_mut(&i).unwrap();
        list.sort_by(|a, b| b.age_secs.cmp(&a.age_secs));
        for it in list.iter() {
            let kind = match it.kind {
                lo::Kind::Shell => "shell",
                lo::Kind::Process => "process",
                lo::Kind::Container => "container",
            };
            let mark = if kept.contains(&it.key) { " (kept)" } else { "" };
            println!("{:<28} {:<9} {:>7}  {}  [{}]{}", farm[i].0.name, kind, lo::age(it.age_secs), it.what, it.key, mark);
        }
    }
    Ok(())
}

/// `ccfarm keep <key>`: never ask about that thing again.
pub fn keep(key: &str) -> Result<()> {
    use std::io::Write;
    if !(key.starts_with("pid:") || key.starts_with("container:")) {
        bail!("'{}' is not a key: they look like pid:123:456 or container:<name> (see ccfarm leftovers)", key);
    }
    std::fs::create_dir_all(crate::paths::state_dir())?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(kept_file())?;
    writeln!(f, "{}", key)?;
    println!("{}: kept; it will not be asked about again.", key);
    Ok(())
}

/// mem-watch's look, every minute, for sessions stuck on a question: one
/// that has waited STUCK_SECS is reported, once per wait, to the always-on
/// sessions (`auto_suspend = false`, the concierge) and to the desktop.
fn stuck_check(cfg: &Config, watch: &mut crate::stuck::Watch) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let farm = farm_of(cfg);
    for (s, p) in farm.iter().filter(|(_, p)| !is_suspended(p)) {
        let what = tmux::capture_pane(&p.window_id, 0).and_then(|t| crate::stuck::awaiting(&t));
        if !watch.step(&s.window, what.is_some(), now) {
            continue;
        }
        let what = what.unwrap_or("a question");
        let text = crate::stuck::message(&s.name, what, crate::stuck::STUCK_SECS);
        for (c, _) in farm.iter().filter(|(c, _)| !c.auto_suspend && c.window != s.window) {
            if outbox::enqueue(&c.window, &text).is_ok() {
                let _ = start_flush(&c.window);
            }
        }
        let _ = std::process::Command::new("notify-send")
            .args(["-a", "ccfarm", &format!("ccfarm: '{}' waits for an answer", s.name), &format!("Stuck on {}.", what)])
            .status();
        println!("[mem-watch] {} '{}' stuck on {}: told.", stamp(), s.name, what);
        outbox::log(&format!("{}: stuck on {}, reported", s.name, what));
    }
}

/// mem-watch's hourly look for leftovers: a session that has had some
/// running for hours, and is not in use right now, is asked (through its
/// outbox) to stop the ones it no longer needs. Each thing at most once a
/// day, kept ones never. A suspended session is woken to be asked, at most
/// MAX_WAKES per look.
fn leftover_check(cfg: &Config) {
    let record = crate::paths::state_dir().join("leftovers.tsv");
    let mut asked = lo::parse_asked(&std::fs::read_to_string(&record).unwrap_or_default());
    let kept = lo::parse_kept(&std::fs::read_to_string(kept_file()).unwrap_or_default());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let farm = farm_of(cfg);
    let mut wakes = 0;
    for (i, items) in leftovers_of(&farm) {
        let (s, p) = &farm[i];
        let stale: Vec<lo::Leftover> = items
            .into_iter()
            .filter(|it| it.age_secs >= lo::STALE_SECS && lo::due(&it.key, now, &asked, &kept))
            .collect();
        if stale.is_empty() {
            continue;
        }
        if is_suspended(p) {
            if wakes >= lo::MAX_WAKES {
                continue;
            }
            wakes += 1;
        } else {
            let quiet = activity_of(s, p)
                .and_then(|a| a.last_message)
                .and_then(|t| t.elapsed().ok())
                .map_or(true, |d| d.as_secs() >= lo::QUIET_SECS);
            if !quiet {
                continue;
            }
        }
        if outbox::enqueue(&s.window, &lo::message(&stale)).is_ok() {
            let _ = start_flush(&s.window);
            for it in &stale {
                asked.insert(it.key.clone(), now);
            }
            println!("[mem-watch] {} asked '{}' about {} leftover(s).", stamp(), s.name, stale.len());
            outbox::log(&format!("{}: asked about {} leftover(s)", s.name, stale.len()));
        }
    }
    let _ = std::fs::create_dir_all(crate::paths::state_dir());
    let _ = std::fs::write(&record, lo::format_asked(&asked, now));
}

/// Whether the session was used in the last `secs`, judged cheaply: its
/// claude started then, a key was pressed in a tab showing it, or one of its
/// folder's transcripts was written then. Any of these means it cannot have
/// been idle that long (a write without a message only errs on the side of
/// keeping the session).
fn touched_within(s: &Session, p: &Pane, secs: u64) -> bool {
    let recent = |t: std::time::SystemTime| t.elapsed().map_or(true, |d| d.as_secs() < secs);
    started(p).map_or(false, recent)
        || tmux::last_input(&p.window_id).map_or(false, recent)
        || transcripts::newest_write(&s.dir).map_or(false, recent)
}

/// When the pane's current process started.
fn started(p: &Pane) -> Option<std::time::SystemTime> {
    std::fs::metadata(format!("/proc/{}", p.pid)).and_then(|m| m.modified()).ok()
}

fn activity_of(s: &Session, p: &Pane) -> Option<transcripts::Activity> {
    let (id, _) = transcripts::latest(&s.dir, &s.name, &[])?;
    let since = started(p).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    Some(transcripts::activity(&transcripts::transcript_path(&s.dir, &id), since))
}

/// Parent of every process, from /proc.
pub(crate) fn parents() -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    let Ok(dir) = std::fs::read_dir("/proc") else { return map };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else { continue };
        // The command name may hold spaces and parentheses: fields resume
        // after the last ')'. They are then: state, ppid, ...
        let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else { continue };
        if let Some(ppid) = rest.split_whitespace().nth(1).and_then(|s| s.parse().ok()) {
            map.insert(pid, ppid);
        }
    }
    map
}

/// Resident plus swapped memory of `pid` and all its descendants, in KiB.
/// Swap counts too: what a suspended session gives back is both.
fn tree_kib(pid: u32, parents: &HashMap<u32, u32>) -> u64 {
    let mut total = 0;
    let mut stack = vec![pid];
    while let Some(p) = stack.pop() {
        if let Ok(status) = std::fs::read_to_string(format!("/proc/{}/status", p)) {
            for l in status.lines() {
                if l.starts_with("VmRSS:") || l.starts_with("VmSwap:") {
                    total += l.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                }
            }
        }
        stack.extend(parents.iter().filter(|(_, pp)| **pp == p).map(|(c, _)| *c));
    }
    total
}

fn mib(kib: u64) -> String {
    format!("{} MB", kib / 1024)
}

/// The windows of the configured sessions, with their session.
fn farm_of(cfg: &Config) -> Vec<(Session, Pane)> {
    let panes = tmux::panes_full(&crate::tmux_session());
    cfg.resolve()
        .into_iter()
        .filter_map(|s| {
            let p = panes.iter().find(|p| p.window_name == s.window)?.clone();
            Some((s, p))
        })
        .collect()
}

fn farm() -> Result<Vec<(Session, Pane)>> {
    Ok(farm_of(&Config::load(None)?))
}

fn pick<'a>(farm: &'a [(Session, Pane)], name: &str) -> Result<&'a (Session, Pane)> {
    let w = config::sanitize_window(name);
    farm.iter()
        .find(|(s, _)| s.name == name || s.window == w)
        .ok_or_else(|| anyhow::anyhow!("no running session called '{}'", name))
}

/// Seconds since the session was last used: the latest of its last
/// message, its start (a session just restored is in use, however old its
/// last message), and the last key pressed in a tab showing it (reading,
/// scrolling or typing a prompt not sent yet). Not the transcript's
/// modification time: resuming a conversation writes to it too, so after a
/// reboot every session would look freshly used.
fn idle_secs(s: &Session, p: &Pane) -> u64 {
    idle_secs_with(s, p, activity_of(s, p).as_ref())
}

/// `idle_secs`, with the session's activity already read.
fn idle_secs_with(s: &Session, p: &Pane, a: Option<&transcripts::Activity>) -> u64 {
    let message = a
        .and_then(|a| a.last_message)
        .or_else(|| transcripts::latest(&s.dir, &s.name, &[]).map(|(_, t)| t));
    // A suspended window shows the waiting screen: its start and its tabs
    // say when it was suspended or attached, not used.
    let live = if is_suspended(p) { None } else { Some(p) };
    let start = live.and_then(started);
    let input = live.and_then(|p| tmux::last_input(&p.window_id));
    let last = [message, start, input].into_iter().flatten().max();
    last.and_then(|t| t.elapsed().ok()).map_or(0, |d| d.as_secs())
}

/// Seconds since the pane's process started: a session just created or
/// restored gets a grace period before mem-watch may take it again, so an
/// order on its way (`ccfarm send`) is not lost.
fn age_secs(p: &Pane) -> u64 {
    started(p).and_then(|t| t.elapsed().ok()).map_or(0, |d| d.as_secs())
}

fn ago(secs: u64) -> String {
    match secs {
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        s => format!("{}d", s / 86400),
    }
}

/// This host's rows of `ccfarm list`.
/// Whether `s` is the session asked for (by name or window), or all are.
fn wanted(s: &Session, only: Option<&str>) -> bool {
    only.map_or(true, |o| s.name == o || s.window == o)
}

/// This host's rows of `ccfarm list`, or only the row of `only`. Each
/// session's transcript is read once: it is the slow part.
fn rows_of(cfg: &Config, only: Option<&str>) -> Vec<crate::farm::Row> {
    let parents = parents();
    farm_of(cfg)
        .iter()
        .filter(|(s, _)| wanted(s, only))
        .map(|(s, p)| {
            let a = activity_of(s, p);
            crate::farm::Row {
                name: s.name.clone(),
                kib: tree_kib(p.pid, &parents),
                idle_secs: idle_secs_with(s, p, a.as_ref()),
                state: if is_suspended(p) {
                    "suspended".to_string()
                } else {
                    busy_reason_with(p, a.as_ref()).map_or("idle".into(), |r| format!("busy: {}", r))
                },
            }
        })
        .collect()
}

/// The rows of every host of the farm, this one's read here and the others'
/// asked over ssh; a host that cannot be reached carries its error.
/// Only the rows of `only`, if given. The other hosts are asked all at
/// once, while this one's rows are read.
pub fn farm_rows(cfg: &Config, only: Option<&str>) -> Vec<(Option<String>, std::result::Result<Vec<crate::farm::Row>, String>)> {
    if cfg.hosts.is_empty() {
        return vec![(None, Ok(rows_of(cfg, only)))];
    }
    let me = crate::farm::this_machine();
    let me = crate::farm::local_host(&cfg.hosts, &me).map(|h| h.name.clone());
    let mut args = vec!["list".to_string(), "--rows".to_string()];
    if let Some(o) = only {
        args.extend(["--only".to_string(), o.to_string()]);
    }
    std::thread::scope(|scope| {
        let remote: Vec<_> = cfg
            .hosts
            .iter()
            .filter(|h| me.as_deref() != Some(h.name.as_str()))
            .map(|h| {
                let args = &args;
                (h.name.clone(), scope.spawn(move || {
                    crate::farm::capture_remote(&h.address, args)
                        .map(|t| crate::farm::parse_rows(&t))
                        .map_err(|e| e.to_string())
                }))
            })
            .collect();
        let mut mine = Some(rows_of(cfg, only));
        let mut remote: std::collections::HashMap<String, _> = remote.into_iter().collect();
        cfg.hosts
            .iter()
            .map(|h| {
                let rows = match remote.remove(&h.name) {
                    Some(t) => t.join().unwrap_or_else(|_| Err("crashed".to_string())),
                    None => Ok(mine.take().unwrap_or_default()),
                };
                (Some(h.name.clone()), rows)
            })
            .collect()
    })
}

/// The last `last` exchanges of a session of this host, from its current
/// transcript (only its tail is read).
pub fn exchanges(name: &str, last: usize) -> Result<Vec<crate::reply::Exchange>> {
    let cfg = Config::load(None)?;
    let w = config::sanitize_window(name);
    let s = cfg
        .resolve()
        .into_iter()
        .find(|s| s.name == name || s.window == w)
        .ok_or_else(|| anyhow::anyhow!("no session called '{}' on this host", name))?;
    let Some((id, _)) = transcripts::latest(&s.dir, &s.name, &[]) else { return Ok(Vec::new()) };
    let lines = transcripts::tail_lines(&transcripts::transcript_path(&s.dir, &id), 4 << 20);
    let all = crate::reply::exchanges(lines);
    Ok(all[all.len().saturating_sub(last)..].to_vec())
}

/// Every exchange of a session of this host from `since` (seconds since
/// the epoch) on, from its current transcript: read back only that far.
pub fn exchanges_since(name: &str, since: u64) -> Result<Vec<crate::reply::Exchange>> {
    let cfg = Config::load(None)?;
    let w = config::sanitize_window(name);
    let s = cfg
        .resolve()
        .into_iter()
        .find(|s| s.name == name || s.window == w)
        .ok_or_else(|| anyhow::anyhow!("no session called '{}' on this host", name))?;
    let Some((id, _)) = transcripts::latest(&s.dir, &s.name, &[]) else { return Ok(Vec::new()) };
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(since);
    let lines = transcripts::lines_since(&transcripts::transcript_path(&s.dir, &id), when).unwrap_or_default();
    Ok(crate::reply::exchanges(lines).into_iter().filter(|e| e.at.map_or(false, |t| t >= since)).collect())
}

/// Cuts the turn a session of this host is running, as Escape does.
/// The question `name` waits on, as JSON (null if none): what
/// `ccfarm prompt` prints for the MCP server.
pub fn prompt(name: &str) -> Result<()> {
    let farm = farm()?;
    let (_, p) = pick(&farm, name)?;
    let q = if is_suspended(p) { None } else { tmux::capture_pane(&p.window_id, 200).as_deref().and_then(crate::prompt::parse) };
    println!("{}", serde_json::to_string(&q)?);
    Ok(())
}

/// Picks `option` in the question `name` waits on, if it is still the one
/// `expect` names, and checks the question went away.
pub fn answer(name: &str, option: u32, expect: &str) -> Result<()> {
    let farm = farm()?;
    let (s, p) = pick(&farm, name)?;
    if is_suspended(p) {
        bail!("'{}' is suspended: it waits on no question", s.name);
    }
    let screen = tmux::capture_pane(&p.window_id, 200).unwrap_or_default();
    let keys = crate::prompt::plan(&screen, option, expect).map_err(|e| anyhow::anyhow!("'{}': {}", s.name, e))?;
    let label = crate::prompt::parse(&screen).and_then(|q| q.options.into_iter().find(|o| o.number == option)).map(|o| o.label).unwrap_or_default();
    for k in keys {
        tmux::send_key(&p.window_id, k)?;
        std::thread::sleep(Duration::from_millis(150));
    }
    // How it ended up: the question must be gone.
    let mut now = None;
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(500));
        let screen = tmux::capture_pane(&p.window_id, 200).unwrap_or_default();
        match crate::prompt::parse(&screen) {
            Some(q) if q.fingerprint == expect => continue,
            q => {
                now = Some(q);
                break;
            }
        }
    }
    let Some(next) = now else {
        bail!("'{}': option {} was sent, but the question is still on its screen", s.name, option);
    };
    let state = match next {
        Some(q) => format!("it now waits on another question: {}", q.text.lines().last().unwrap_or("")),
        None => match busy_reason(s, p) {
            Some(why) => format!("it is {}", why),
            None => "it is free".into(),
        },
    };
    println!("{}: answered {} ({}); {}.", s.name, option, label, state);
    Ok(())
}

pub fn interrupt(name: &str) -> Result<()> {
    let farm = farm()?;
    let (s, p) = pick(&farm, name)?;
    if is_suspended(p) {
        bail!("'{}' is suspended: nothing to interrupt", s.name);
    }
    tmux::send_escape(&p.window_id);
    println!("{}: interrupted.", s.name);
    Ok(())
}

/// `ccfarm list`: the sessions of this host and, when the farm has
/// several, those of every other host too, asked over ssh. `rows_only`
/// prints this host's rows in the form hosts exchange.
pub fn list(rows_only: bool, only: Option<&str>) -> Result<()> {
    let cfg = Config::load(None)?;
    if rows_only {
        print!("{}", crate::farm::format_rows(&rows_of(&cfg, only)));
        return Ok(());
    }
    if cfg.hosts.is_empty() {
        let mine = rows_of(&cfg, None);
        if mine.is_empty() {
            println!("No sessions running.");
            return Ok(());
        }
        println!("{:<44} {:>8} {:>7}  {}", "SESSION", "MEMORY", "IDLE", "STATE");
        for r in &mine {
            println!("{:<44} {:>8} {:>7}  {}", r.name, mib(r.kib), ago(r.idle_secs), r.state);
        }
        println!("{:<44} {:>8}", "", mib(mine.iter().map(|r| r.kib).sum()));
        return Ok(());
    }
    println!("{:<44} {:>8} {:>7}  {:<10} {}", "SESSION", "MEMORY", "IDLE", "HOST", "STATE");
    let mut totals = Vec::new();
    for (host, rows) in farm_rows(&cfg, None) {
        let host = host.unwrap_or_default();
        let rows = match rows {
            Ok(r) => r,
            Err(e) => {
                println!("{:<44} {:>8} {:>7}  {:<10} unreachable: {}", "", "", "", host, e);
                continue;
            }
        };
        for r in &rows {
            println!("{:<44} {:>8} {:>7}  {:<10} {}", r.name, mib(r.kib), ago(r.idle_secs), host, r.state);
        }
        totals.push((host, rows.iter().map(|r| r.kib).sum::<u64>()));
    }
    for (h, kib) in totals {
        println!("{:<44} {:>8} {:>7}  {}", "", mib(kib), "", h);
    }
    Ok(())
}

pub fn suspend(names: &[String], idle: bool, force: bool) -> Result<()> {
    if names.is_empty() && !idle {
        bail!("name the sessions to suspend, or pass --idle for every idle one");
    }
    let farm = farm()?;
    let caller = tmux::caller_window();
    let targets: Vec<&(Session, Pane)> = if idle {
        farm.iter().collect()
    } else {
        names.iter().map(|n| pick(&farm, n)).collect::<Result<_>>()?
    };

    let parents = parents();
    let mut freed = 0;
    for (s, p) in targets {
        if is_suspended(p) {
            if !idle {
                println!("{}: already suspended.", s.name);
            }
            continue;
        }
        // Suspending the caller would kill the very command doing it.
        if caller.as_deref() == Some(p.window_id.as_str()) {
            if !idle {
                println!("{}: that is this session; not suspending it.", s.name);
            }
            continue;
        }
        if let Some(why) = busy_reason(s, p).filter(|_| !force) {
            println!("{}: busy ({}), left alone (--force to suspend it anyway).", s.name, why);
            continue;
        }
        let kib = park(s, p, &parents)?;
        freed += kib;
        println!("{}: suspended, ~{} freed.", s.name, mib(kib));
    }
    if freed > 0 {
        println!("Total freed: ~{}.", mib(freed));
    }
    Ok(())
}

/// Swaps the window's process for the waiting screen; returns the memory
/// it held.
fn park(s: &Session, p: &Pane, parents: &HashMap<u32, u32>) -> Result<u64> {
    let kib = tree_kib(p.pid, parents);
    tmux::respawn_pane(&p.window_id, &crate::self_command(&["parked", &s.name]))?;
    mark(&s.window, true);
    // Its tab goes too: `ccfarm view` quits when its view session is
    // killed, and the terminal closes the tab. Waking it opens it again.
    crate::ui::close_view(&s.name, &s.window);
    Ok(kib)
}

/// Suspended sessions are remembered on disk, so that after a reboot `up`
/// starts them suspended again instead of loading every one.
fn mark_path(root: &std::path::Path, window: &str) -> std::path::PathBuf {
    root.join("suspended").join(window)
}

pub fn mark(window: &str, suspended: bool) {
    mark_at(&crate::paths::state_dir(), window, suspended)
}

fn mark_at(root: &std::path::Path, window: &str, suspended: bool) {
    let path = mark_path(root, window);
    if suspended {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&path, "");
    } else {
        let _ = std::fs::remove_file(&path);
    }
}

pub fn was_suspended(window: &str) -> bool {
    was_suspended_at(&crate::paths::state_dir(), window)
}

fn was_suspended_at(root: &std::path::Path, window: &str) -> bool {
    mark_path(root, window).exists()
}

/// A session's claude is starting, however it was woken (`restore`, `send`,
/// its outbox, `up`): it is no longer suspended, and a reboot must not bring
/// it back suspended.
pub fn awake(name: &str) {
    awake_at(&crate::paths::state_dir(), name)
}

fn awake_at(root: &std::path::Path, name: &str) {
    mark_at(root, &config::sanitize_window(name), false)
}

/// Windows of the farm that are suspended now, for `up` to open no tab.
pub fn suspended_windows() -> Vec<String> {
    tmux::panes_full(&crate::tmux_session())
        .into_iter()
        .filter(is_suspended)
        .map(|p| p.window_name)
        .collect()
}

pub fn restore(names: &[String], all: bool, tabs: bool) -> Result<()> {
    if names.is_empty() && !all {
        bail!("name the sessions to restore, or pass --all");
    }
    let farm = farm()?;
    let targets: Vec<&(Session, Pane)> = if all {
        farm.iter().filter(|(_, p)| is_suspended(p)).collect()
    } else {
        names.iter().map(|n| pick(&farm, n)).collect::<Result<_>>()?
    };
    for (s, p) in targets {
        if !is_suspended(p) {
            println!("{}: not suspended.", s.name);
            continue;
        }
        tmux::respawn_pane(&p.window_id, &crate::keepalive_command(s))?;
        mark(&s.window, false);
        println!("{}: restored.", s.name);
        // Its tab was closed on suspending: back it comes, at the end of the
        // terminal window (no emulator takes a position for a new tab).
        if tabs && crate::ui::desktop() {
            if let Some(term) = crate::ui::detect_terminal() {
                crate::ui::open_tabs(&term, &[crate::ui::Tab { title: s.name.clone(), window: s.window.clone() }]);
            }
        }
    }
    Ok(())
}

/// `ccfarm restart`: suspends each session (unless it already is) and
/// starts it again, resuming its conversation; busy ones are left alone
/// unless `force`. `fork` resumes a copy of the conversation instead (same
/// history, new session id), which reloads what Claude Code keeps per id,
/// such as a claude.ai connector's tool list.
pub fn restart(names: &[String], force: bool, fork: bool) -> Result<()> {
    if names.is_empty() {
        bail!("name the sessions to restart");
    }
    let farm = farm()?;
    let caller = tmux::caller_window();
    let parents = parents();
    let targets: Vec<&(Session, Pane)> = names.iter().map(|n| pick(&farm, n)).collect::<Result<_>>()?;
    for (s, p) in targets {
        if caller.as_deref() == Some(p.window_id.as_str()) {
            println!("{}: that is this session; not restarting it.", s.name);
            continue;
        }
        if !is_suspended(p) {
            if let Some(why) = busy_reason(s, p).filter(|_| !force) {
                println!("{}: busy ({}), left alone (--force to restart it anyway).", s.name, why);
                continue;
            }
            park(s, p, &parents)?;
        }
        if fork {
            std::fs::create_dir_all(crate::paths::state_dir())?;
            std::fs::write(crate::keepalive::fork_flag(&s.dir, &s.name), "")?;
        }
        tmux::respawn_pane(&p.window_id, &crate::keepalive_command(s))?;
        mark(&s.window, false);
        println!("{}: restarted{}.", s.name, if fork { " as a copy of its conversation" } else { "" });
        if crate::ui::desktop() {
            if let Some(term) = crate::ui::detect_terminal() {
                crate::ui::open_tabs(&term, &[crate::ui::Tab { title: s.name.clone(), window: s.window.clone() }]);
            }
        }
    }
    Ok(())
}

// ===================================================================
// move: a session changes host
// ===================================================================

fn now_text() -> String {
    std::process::Command::new("date")
        .arg("+%Y-%m-%d %H:%M")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// What outside the folder names it here: crontab, systemd user units,
/// Claude scheduled tasks.
fn ties_here(dir: &std::path::Path) -> Vec<String> {
    let home = crate::paths::home();
    let crontab = std::process::Command::new("crontab")
        .arg("-l")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let read_dir = |d: std::path::PathBuf, file: Option<&str>| -> Vec<(String, String)> {
        std::fs::read_dir(d)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let path = match file {
                    Some(f) => e.path().join(f),
                    None => e.path(),
                };
                let text = std::fs::read_to_string(&path).ok()?;
                Some((e.file_name().to_string_lossy().into_owned(), text))
            })
            .collect()
    };
    let units = read_dir(home.join(".config/systemd/user"), None);
    let tasks = read_dir(home.join(".claude/scheduled-tasks"), Some("SKILL.md"));
    crate::moving::ties(dir, &home, &crontab, &units, &tasks)
}

/// Stops this session's docker containers (by compose folder or mounts),
/// returning their names.
fn stop_containers(dir: &std::path::Path) -> Vec<String> {
    let d = dir.display().to_string();
    let inside = |p: &str| p == d || p.starts_with(&format!("{}/", d));
    let names: Vec<String> = containers()
        .into_iter()
        .filter(|c| c.compose_dir.as_deref().map_or(false, inside) || c.mounts.iter().any(|m| inside(m)))
        .map(|c| c.name.trim_start_matches('/').to_string())
        .collect();
    if !names.is_empty() {
        let _ = std::process::Command::new("docker").arg("stop").args(&names).output();
    }
    names
}

fn rsync_to(src: &std::path::Path, address: &str) -> Result<()> {
    let parent = src.parent().map(|p| p.display().to_string()).unwrap_or_else(|| "/".into());
    let ok = crate::farm::command(&["ssh".into(), "-o".into(), "BatchMode=yes".into(), address.into(), "mkdir".into(), "-p".into(), crate::shell_quote(&parent)])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        bail!("cannot create {} on {}", parent, address);
    }
    let argv = crate::moving::rsync_argv(src, address);
    let st = crate::farm::command(&argv).status()?;
    if !st.success() {
        bail!("rsync of {} to {} failed", src.display(), address);
    }
    Ok(())
}

/// `ccfarm place`: records where a session lives, on the first host (the
/// coordinator), and copies the placement to every other host.
pub fn place(name: &str, host: &str) -> Result<()> {
    let cfg = Config::load(None)?;
    let Some(coord) = cfg.hosts.first() else { bail!("the farm has no [[host]]") };
    let me = crate::farm::this_machine();
    if !coord.name.eq_ignore_ascii_case(&me) {
        return crate::farm::forward(&coord.address, &["place".into(), name.into(), host.into()]);
    }
    let s = cfg
        .resolve_all()
        .into_iter()
        .find(|s| s.name == name || s.window == config::sanitize_window(name))
        .ok_or_else(|| anyhow::anyhow!("no session called '{}'", name))?;
    let mut p = crate::farm::load_placement();
    p.insert(s.window.clone(), host.to_string());
    crate::farm::save_placement(&p)?;
    crate::farm::sync(&cfg)
}

/// `ccfarm move`: moves sessions to another host. Sessions that share a
/// folder move together or not at all. Each folder's sessions are
/// suspended here (left alone if busy, unless `force`), its containers
/// stopped, the folder and its conversations copied over, the placement
/// updated, and the sessions set up on the new host as they were: awake or
/// suspended.
pub fn move_sessions(names: &[String], to: &str, force: bool) -> Result<()> {
    let cfg = Config::load(None)?;
    let target = cfg
        .hosts
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(to))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no [[host]] called '{}'", to))?;
    let all = cfg.resolve_all();
    let mut chosen: Vec<Session> = Vec::new();
    for n in names {
        let w = config::sanitize_window(n);
        let s = all
            .iter()
            .find(|s| s.name == *n || s.window == w)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no session called '{}'", n))?;
        if !chosen.iter().any(|c| c.window == s.window) {
            chosen.push(s);
        }
    }
    let pairs: Vec<(String, std::path::PathBuf)> = all.iter().map(|x| (x.name.clone(), x.dir.clone())).collect();
    let chosen_names: Vec<String> = chosen.iter().map(|s| s.name.clone()).collect();
    let left = crate::moving::left_behind(&chosen_names, &pairs);
    if !left.is_empty() {
        let mut all_names: Vec<String> = chosen_names.clone();
        all_names.extend(left.iter().cloned());
        let quoted: Vec<String> = all_names.iter().map(|n| format!("\"{}\"", n)).collect();
        bail!(
            "{} shares a folder with what is being moved: moving them apart would split the folder in two. \
             Move them together: ccfarm move {} {}",
            left.join(", "),
            quoted.join(" "),
            target.name
        );
    }
    for s in &chosen {
        if let Some(pin) = cfg.sessions.iter().find(|c| c.name.as_deref() == Some(s.name.as_str())).and_then(|c| c.pin.clone()) {
            bail!("{} is pinned to {}", s.name, pin);
        }
    }
    let on_target = |s: &Session| s.host.as_deref().map_or(false, |h| h.eq_ignore_ascii_case(&target.name));
    for s in chosen.iter().filter(|s| on_target(s)) {
        println!("{}: already lives on {}.", s.name, target.name);
    }
    let chosen: Vec<Session> = chosen.into_iter().filter(|s| !on_target(s)).collect();

    // Sessions living on another host are moved from there.
    let mut failed = false;
    let mut elsewhere: Vec<(String, Vec<String>)> = Vec::new();
    for s in chosen.iter().filter(|s| !s.local) {
        let addr = cfg.hosts.iter().find(|h| Some(h.name.as_str()) == s.host.as_deref()).map(|h| h.address.clone()).unwrap_or_default();
        match elsewhere.iter_mut().find(|(a, _)| *a == addr) {
            Some((_, v)) => v.push(s.name.clone()),
            None => elsewhere.push((addr, vec![s.name.clone()])),
        }
    }
    for (addr, ns) in elsewhere {
        let mut args = vec!["move".to_string()];
        args.extend(ns);
        args.push(target.name.clone());
        if force {
            args.push("--force".into());
        }
        if let Err(e) = crate::farm::forward(&addr, &args) {
            eprintln!("{}", e);
            failed = true;
        }
    }
    let local: Vec<String> = chosen.iter().filter(|s| s.local).map(|s| s.name.clone()).collect();
    for (_, group) in crate::moving::folders(&local, &pairs) {
        let sessions: Vec<Session> = group.iter().filter_map(|n| chosen.iter().find(|s| s.name == *n).cloned()).collect();
        if let Err(e) = move_folder(&cfg, &target, &sessions, force) {
            eprintln!("{}", e);
            failed = true;
        }
    }
    if failed {
        bail!("not everything was moved");
    }
    Ok(())
}

/// Moves the sessions of one folder, all of them, from this host.
fn move_folder(cfg: &Config, target: &crate::config::HostCfg, sessions: &[Session], force: bool) -> Result<()> {
    let farm = farm_of(cfg);
    let names: Vec<String> = sessions.iter().map(|s| s.name.clone()).collect();
    let label = names.join(" + ");
    let mut here: Vec<(Session, Pane, bool)> = Vec::new();
    for s in sessions {
        let (s, p) = pick(&farm, &s.name)?.clone();
        if tmux::caller_window().as_deref() == Some(p.window_id.as_str()) {
            bail!("{}: that is this session; move it from another one", s.name);
        }
        let suspended = is_suspended(&p);
        if !suspended && !force {
            if let Some(why) = busy_reason(&s, &p) {
                bail!("{}: busy ({}), nothing moved (--force to move it anyway)", s.name, why);
            }
        }
        here.push((s, p, suspended));
    }
    let parents = parents();
    for (s, p, suspended) in &here {
        if !suspended {
            park(s, p, &parents)?;
            println!("{}: suspended for the move.", s.name);
        }
    }
    let undo = |e: anyhow::Error| -> anyhow::Error {
        for (s, p, suspended) in &here {
            if !suspended {
                let _ = tmux::respawn_pane(&p.window_id, &crate::keepalive_command(s));
                mark(&s.window, false);
            }
        }
        e
    };

    let dir = here[0].0.dir.clone();
    let stopped = stop_containers(&dir);
    if !stopped.is_empty() {
        println!("{}: stopped its containers: {}.", label, stopped.join(", "));
    }
    let ties = ties_here(&dir);
    println!("{}: copying {} to {}…", label, dir.display(), target.name);
    rsync_to(&dir, &target.address).map_err(&undo)?;
    let conv = crate::transcripts::project_dir(&dir);
    if conv.exists() {
        rsync_to(&conv, &target.address).map_err(&undo)?;
    }
    let entry = std::fs::read_to_string(crate::paths::home().join(".claude.json"))
        .ok()
        .and_then(|t| crate::moving::project_entry(&t, &dir.display().to_string()))
        .map(|v| v.to_string())
        .unwrap_or_default();

    let me = crate::farm::this_machine();
    let mut placed: Vec<&Session> = Vec::new();
    for (s, _, suspended) in &here {
        let fork = crate::keepalive::fork_flag(&s.dir, &s.name);
        let mut args = vec!["adopt".to_string(), s.name.clone()];
        if *suspended {
            args.push("--suspended".into());
        }
        if fork.exists() {
            args.push("--fork".into());
        }
        let step = place(&s.name, &target.name)
            .and_then(|_| crate::farm::forward_with_input(&target.address, &args, &entry));
        if let Err(e) = step {
            // Back home, every one of them.
            let _ = place(&s.name, &me);
            for q in &placed {
                let _ = place(&q.name, &me);
                let _ = crate::farm::forward(&target.address, &["stop".into(), q.name.clone()]);
            }
            return Err(undo(e));
        }
        placed.push(s);
    }

    // Gone from here: their windows, tabs and marks.
    for (s, _, suspended) in &here {
        crate::ui::close_view(&s.name, &s.window);
        tmux::kill_window(&crate::tmux_session(), &s.window);
        mark(&s.window, false);
        let _ = std::fs::remove_file(crate::keepalive::fork_flag(&s.dir, &s.name));
        println!("{}: now lives on {}{}.", s.name, target.name, if *suspended { ", suspended" } else { "" });
        let queued = outbox::pending(&s.window).len();
        if queued > 0 {
            println!("  {} queued message(s) stayed here, in the outbox of '{}'.", queued, s.window);
        }
    }
    let _ = std::fs::write(dir.join(crate::moving::MOVED_MARK), crate::moving::moved_note(&target.name, &now_text()));
    if !ties.is_empty() {
        println!("  These still name its folder on this host and stay here:");
        for t in ties {
            println!("    - {}", t);
        }
    }
    Ok(())
}

/// `ccfarm adopt`: the receiving end of a move. Takes the project's Claude
/// Code settings from stdin (trusting the folder), drops the mark of a
/// previous move, and starts the session's window here.
pub fn adopt(name: &str, suspended: bool, fork: bool) -> Result<()> {
    use std::io::Read;
    let mut entry = String::new();
    std::io::stdin().read_to_string(&mut entry)?;
    let cfg = Config::load(None)?;
    let s = cfg
        .resolve()
        .into_iter()
        .find(|s| s.name == name || s.window == config::sanitize_window(name))
        .ok_or_else(|| anyhow::anyhow!("'{}' is not placed on this host", name))?;

    let cj = crate::paths::home().join(".claude.json");
    let old = std::fs::read_to_string(&cj).unwrap_or_default();
    let entry: Option<serde_json::Value> = serde_json::from_str(&entry).ok();
    let new = crate::moving::adopt_project(&old, &s.dir.display().to_string(), entry.as_ref())?;
    let tmp = cj.with_extension("json.ccfarm-tmp");
    std::fs::write(&tmp, new)?;
    std::fs::rename(&tmp, &cj)?;
    let _ = std::fs::remove_file(s.dir.join(crate::moving::MOVED_MARK));
    if fork {
        std::fs::create_dir_all(crate::paths::state_dir())?;
        std::fs::write(crate::keepalive::fork_flag(&s.dir, &s.name), "")?;
    }

    let session = cfg.tmux_session.clone();
    let command = if suspended {
        crate::self_command(&["parked", &s.name])
    } else {
        crate::keepalive_command(&s)
    };
    match tmux::window_id(&session, &s.window) {
        Some(id) => tmux::respawn_pane(&id, &command)?,
        None if tmux::has_session(&session) => tmux::new_window(&session, &s.window, &s.dir, &command)?,
        None => tmux::new_session_detached(&session, &s.window, &s.dir, &command)?,
    }
    tmux::respawn_on_kill(&session, &s.window);
    mark(&s.window, suspended);
    if !suspended && crate::ui::desktop() {
        if let Some(term) = crate::ui::detect_terminal() {
            crate::ui::open_tabs(&term, &[crate::ui::Tab { title: s.name.clone(), window: s.window.clone() }]);
        }
    }
    Ok(())
}

// ===================================================================
// mem-watch: automatic suspension
// ===================================================================

/// PSI "full" avg60 of the user's systemd manager cgroup, the one
/// systemd-oomd watches; the system-wide figure as a fallback. The 60 s
/// average, not the 10 s one: short spikes are routine and suspending on
/// them takes sessions away for nothing.
fn pressure() -> f64 {
    let uid = unsafe { libc::getuid() };
    let cg = format!(
        "/sys/fs/cgroup/user.slice/user-{0}.slice/user@{0}.service/memory.pressure",
        uid
    );
    let text = std::fs::read_to_string(&cg)
        .or_else(|_| std::fs::read_to_string("/proc/pressure/memory"))
        .unwrap_or_default();
    text.lines()
        .find(|l| l.starts_with("full"))
        .and_then(|l| l.split_whitespace().find_map(|f| f.strip_prefix("avg60=")))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0)
}

/// MemAvailable + SwapFree, in MB.
fn available_mb() -> u64 {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let field = |k: &str| {
        text.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    (field("MemAvailable:") + field("SwapFree:")) / 1024
}

fn stamp() -> String {
    let out = std::process::Command::new("date").arg("+%H:%M:%S").output();
    out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

pub fn memwatch() -> ! {
    use std::time::{Duration, Instant};
    println!("[mem-watch] Suspends idle sessions under memory pressure (see [auto_suspend]).");
    let mut last_sweep = Instant::now() - Duration::from_secs(3600);
    let every = Duration::from_secs(lo::EVERY_SECS);
    // The first look waits ten minutes, so sessions just started settle.
    let mut stuck = crate::stuck::Watch::default();
    let mut last_stuck = Instant::now();
    let mut last_shells = Instant::now().checked_sub(every - Duration::from_secs(600)).unwrap_or_else(Instant::now);
    loop {
        let cfg = match Config::load(None) {
            Ok(c) => c,
            Err(_) => {
                std::thread::sleep(Duration::from_secs(30));
                continue;
            }
        };
        if last_shells.elapsed() >= every {
            last_shells = Instant::now();
            leftover_check(&cfg);
        }
        if last_stuck.elapsed() >= Duration::from_secs(crate::stuck::EVERY_SECS) {
            last_stuck = Instant::now();
            stuck_check(&cfg, &mut stuck);
        }
        let a = cfg.auto_suspend.clone();
        if !a.enabled {
            std::thread::sleep(Duration::from_secs(30));
            continue;
        }

        let (psi, avail) = (pressure(), available_mb());
        let pressed = psi > a.max_pressure || avail < a.min_available_mb;
        let sweep = a.idle_minutes > 0 && last_sweep.elapsed() >= Duration::from_secs(60);
        if !pressed && !sweep {
            std::thread::sleep(Duration::from_secs(5));
            continue;
        }

        // Candidates: running for a while, not busy, most idle first. A
        // session touched more recently than any suspension could need is
        // left out on a stat alone, before the costly checks, which read
        // transcripts of hundreds of MB: done on every session every minute,
        // they kept a core busy, and under memory pressure they hit the disk.
        let need = if pressed { a.min_idle_minutes * 60 } else { a.idle_minutes * 60 };
        let mut idle: Vec<(u64, Session, Pane)> = farm_of(&cfg)
            .into_iter()
            .filter(|(s, p)| s.auto_suspend && !is_suspended(p) && age_secs(p) >= 600)
            .filter(|(s, p)| !touched_within(s, p, need))
            .filter(|(s, p)| !is_busy(s, p))
            .map(|(s, p)| (idle_secs(&s, &p), s, p))
            .collect();
        idle.sort_by(|x, y| y.0.cmp(&x.0));
        let parents = parents();

        if pressed {
            // One at a time, most idle first, and never one used recently:
            // freeing a session that was about to be needed is worse than
            // the pressure.
            let floor = a.min_idle_minutes * 60;
            let victim = idle.iter().find(|(t, ..)| *t >= floor);
            match victim {
                Some((t, s, p)) => match park(s, p, &parents) {
                    Ok(kib) => println!(
                        "[mem-watch] {} pressure {:.1}%, {} MB free: suspended '{}' (idle {}, ~{}).",
                        stamp(), psi, avail, s.name, ago(*t), mib(kib)
                    ),
                    Err(e) => println!("[mem-watch] could not suspend '{}': {}", s.name, e),
                },
                None => println!(
                    "[mem-watch] {} pressure {:.1}%, {} MB free, but no session is idle enough.",
                    stamp(), psi, avail
                ),
            }
            std::thread::sleep(Duration::from_secs(20));
            continue;
        }

        last_sweep = Instant::now();
        for (t, s, p) in idle.iter().filter(|(t, ..)| *t >= a.idle_minutes * 60) {
            if let Ok(kib) = park(s, p, &parents) {
                println!("[mem-watch] {} suspended '{}': idle {} (~{}).", stamp(), s.name, ago(*t), mib(kib));
            }
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Claude Code is up and waiting at its prompt: the input box, a line
/// starting with '❯' between two rules, is on screen and it is not mid-turn.
fn is_ready(target: &str) -> bool {
    let Some(text) = tmux::capture_pane(target, 0) else { return false };
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    !text.contains("esc to interrupt")
        && lines.windows(3).any(|w| w[0].starts_with('─') && w[1].starts_with('❯') && w[2].starts_with('─'))
}

/// Types `text` into the session in `target` once Claude Code is ready for
/// it (a restored session takes a few seconds to load its conversation).
pub fn deliver(target: &str, text: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut ready_since: Option<Instant> = None;
    loop {
        if Instant::now() > deadline {
            bail!("Claude Code did not reach its prompt in time; message not sent");
        }
        // Ready on two looks in a row, so a half-drawn screen does not count.
        if is_ready(target) {
            let since = *ready_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(1500) {
                break;
            }
        } else {
            ready_since = None;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    type_in(target, text)
}

/// The farm session whose window this process runs in, if any: a Claude
/// Code tool call inherits TMUX_PANE from the window ccfarm started it in.
fn caller_session(farm: &[(Session, Pane)]) -> Option<&Session> {
    let w = tmux::caller_window()?;
    farm.iter().find(|(_, p)| p.window_id == w).map(|(s, _)| s)
}

/// The name of the farm session this command runs in, if any.
pub fn caller_name() -> Option<String> {
    let farm = farm().ok()?;
    caller_session(&farm).map(|s| s.name.clone())
}

/// What a message from another session starts with, so the receiver
/// knows it is not its user talking and how to answer.
fn from_header(sender: &str) -> String {
    format!(
        "[ccfarm: message from the session \"{0}\", not from the user; reply with: ccfarm send \"{0}\" \"...\"]",
        sender
    )
}

/// What gets typed into the session: the message, after a header naming
/// the sending session unless `as_user`. A long or multi-line message is
/// saved whole in a file in `dir` and only a line pointing at it is typed.
fn compose(sender: Option<&str>, text: &str, as_user: bool, dir: &std::path::Path) -> Result<String> {
    let body = if crate::longmsg::needs_file(text) {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
        let path = crate::longmsg::store(dir, text, nanos)?;
        crate::longmsg::pointer(&path, text, as_user)
    } else {
        text.to_string()
    };
    Ok(match sender {
        Some(c) if !as_user => format!("{} {}", from_header(c), body),
        _ => body,
    })
}

/// How long `send` waits to report a delivery before leaving the message
/// queued: a sender must never be held up by a busy session.
const SEND_WAIT: Duration = Duration::from_secs(4);

/// `ccfarm send`: wakes the session if needed and gives it an order. Sent
/// from inside another farm session, the message says who it comes from,
/// unless `as_user` (the sender relays its user's own words). The message
/// goes through the session's outbox: if the session is busy or still
/// loading, it stays queued and is typed in as soon as the session is free.
pub fn send(name: &str, text: &str, as_user: bool, from: Option<&str>) -> Result<()> {
    let farm = farm()?;
    let (s, p) = pick(&farm, name)?;
    let sender = caller_session(&farm).map(|c| c.name.clone()).or_else(|| from.map(str::to_string));
    if sender.as_deref().map_or(false, |c| config::sanitize_window(c) == s.window) {
        bail!("'{}' is this very session", s.name);
    }
    let dir = crate::longmsg::dir();
    crate::longmsg::purge(&dir, crate::longmsg::KEEP);
    let text = compose(sender.as_deref(), text, as_user, &dir)?;
    if is_suspended(p) {
        tmux::respawn_pane(&p.window_id, &crate::keepalive_command(s))?;
        println!("{}: restored.", s.name);
    }
    let msg = outbox::enqueue(&s.window, &text)?;
    start_flush(&s.window)?;
    let t = Instant::now();
    while t.elapsed() < SEND_WAIT {
        if !msg.exists() {
            println!("{}: message sent.", s.name);
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    println!(
        "{}: not free yet; message queued, it will be typed in as soon as the session is free.",
        s.name
    );
    Ok(())
}

/// Starts the outbox worker of `window` from the tmux server, so it
/// outlives the sender (and a parked window that restoring kills).
fn start_flush(window: &str) -> Result<()> {
    tmux::run_background(&crate::self_command(&["flush", window]))
}

/// `ccfarm flush <window>`: types the session's queued messages in, oldest
/// first, each once the session is free; wakes it up if it is suspended.
/// Runs detached, so it never fails out loud: tmux would show the error on
/// whatever screen is active. It logs instead.
pub fn flush(window: &str) -> Result<()> {
    let Some(mut lock) = outbox::lock(window) else { return Ok(()) }; // another worker has it
    let mut ready_since: Option<(String, Instant)> = None;
    loop {
        let queue = outbox::pending(window);
        let Some(msg) = queue.first() else {
            drop(lock);
            // Something queued between the look and the unlock would wait
            // for a worker that is gone: look once more.
            if outbox::pending(window).is_empty() {
                return Ok(());
            }
            match outbox::lock(window) {
                Some(l) => lock = l,
                None => return Ok(()),
            }
            continue;
        };
        if outbox::age(msg) > outbox::MAX_AGE {
            outbox::log(&format!("{}: dropped a message not delivered in 24 h: {}", window, msg.display()));
            let _ = std::fs::remove_file(msg);
            continue;
        }
        // The window can be gone for a moment (restarting, being renamed)
        // or for good; the age limit covers the second case.
        let farm = farm().unwrap_or_default();
        let Some((s, p)) = farm.iter().find(|(s, _)| s.window == window) else {
            std::thread::sleep(Duration::from_secs(5));
            continue;
        };
        if is_suspended(p) {
            if tmux::respawn_pane(&p.window_id, &crate::keepalive_command(s)).is_ok() {
                outbox::log(&format!("{}: restored to deliver a queued message", s.name));
            }
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        // Ready on looks 1.5 s apart, so a half-drawn screen does not count.
        if !is_ready(&p.window_id) {
            ready_since = None;
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        let since = match &ready_since {
            Some((w, t)) if *w == p.window_id => *t,
            _ => {
                let now = Instant::now();
                ready_since = Some((p.window_id.clone(), now));
                now
            }
        };
        if since.elapsed() < Duration::from_millis(1500) {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        // Not while the user is typing there: keys would interleave.
        if tmux::last_input(&p.window_id)
            .and_then(|t| t.elapsed().ok())
            .map_or(false, |e| e < Duration::from_secs(4))
        {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        let Ok(text) = std::fs::read_to_string(msg) else {
            let _ = std::fs::remove_file(msg);
            continue;
        };
        if type_in(&p.window_id, &text).is_ok() {
            let _ = std::fs::remove_file(msg);
            outbox::log(&format!("{}: delivered a queued message", s.name));
        }
        // Give Claude Code time to show it is busy before the next one.
        ready_since = None;
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// Whether `text`, typed into the session, is still sitting in its input
/// box instead of having been submitted: the input box is the last block
/// framed by two '─' rules whose first line starts with '❯'. A long text
/// may show there collapsed, as "[Pasted text …]".
fn unsent(screen: &str, text: &str) -> bool {
    let input = input_box(screen);
    if input.contains("[Pasted text") {
        return true;
    }
    // Its first words are enough, and survive the box's line wrapping.
    let head: String = text.split_whitespace().take(6).collect::<Vec<_>>().join(" ");
    !head.is_empty() && input.split_whitespace().collect::<Vec<_>>().join(" ").contains(&head)
}

/// The text in the input box, on one line ("" when there is no box).
fn input_box(screen: &str) -> String {
    let lines: Vec<&str> = screen.lines().collect();
    let Some(top) = (0..lines.len().saturating_sub(1))
        .rev()
        .find(|&i| lines[i].starts_with('─') && lines[i + 1].starts_with('❯'))
    else {
        return String::new();
    };
    lines[top + 1..]
        .iter()
        .take_while(|l| !l.starts_with('─'))
        .map(|l| l.trim_start_matches('❯').trim())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether the input box holds `text` itself, typed in by an earlier try
/// whose Enter got lost: to be submitted, not set aside as the user's
/// draft or typed again. A collapsed paste does not count: it may be the
/// user's.
fn left_over(screen: &str, text: &str) -> bool {
    unsent(screen, text) && !input_box(screen).contains("[Pasted text")
}

/// A line of `capture-pane -e` output as (all of its visible text, the
/// part of it not drawn dim). Claude Code draws its placeholder dim.
fn visible(line: &str) -> (String, String) {
    let (mut all, mut bright, mut dim) = (String::new(), String::new(), false);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            all.push(c);
            if !dim {
                bright.push(c);
            }
            continue;
        }
        if chars.next() != Some('[') {
            continue;
        }
        let mut params = String::new();
        for c in chars.by_ref() {
            if c.is_ascii_alphabetic() {
                if c == 'm' {
                    for p in params.split(';') {
                        match p {
                            "2" => dim = true,
                            "" | "0" | "22" => dim = false,
                            _ => {}
                        }
                    }
                }
                break;
            }
            params.push(c);
        }
    }
    (all, bright)
}

/// Whether the user has a draft in the input box: anything typed there,
/// not counting the dim placeholder. `screen` is `capture-pane -e` output.
fn draft(screen: &str) -> bool {
    let lines: Vec<(String, String)> = screen.lines().map(visible).collect();
    let Some(top) = (0..lines.len().saturating_sub(1))
        .rev()
        .find(|&i| lines[i].0.starts_with('─') && lines[i + 1].0.starts_with('❯'))
    else {
        return false;
    };
    lines[top + 1..]
        .iter()
        .take_while(|(all, _)| !all.starts_with('─'))
        .any(|(_, bright)| !bright.trim_start_matches('❯').trim().is_empty())
}

/// Types `text` and submits it. Claude Code takes a moment to absorb a
/// long text (it treats it as a paste), and an Enter sent meanwhile is
/// lost: so Enter is sent again until the text has left the input box.
///
/// A draft the user has in the box is set aside first with Claude Code's
/// stash (Ctrl+S), which puts it back by itself once the message is sent;
/// otherwise the message would be typed into the middle of it.
fn type_in(target: &str, text: &str) -> Result<()> {
    // Left in the box by an earlier try whose Enter got lost: only Enter.
    let already = tmux::capture_pane(target, 0).map_or(false, |s| left_over(&s, text));
    if already {
        tmux::send_enter(target)?;
    } else if tmux::capture_pane_escaped(target).map_or(false, |s| draft(&s)) {
        tmux::send_key(target, "C-s")?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while tmux::capture_pane_escaped(target).map_or(true, |s| draft(&s)) {
            if Instant::now() > deadline {
                bail!("could not set the user's draft aside");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    if !already {
        tmux::paste_literal(target, &text.replace(['\r', '\n'], " "))?;
        std::thread::sleep(Duration::from_millis(300 + (text.len() as u64 / 10).min(1200)));
        tmux::send_enter(target)?;
    }
    // Enter again only when the text is plainly still waiting: in the box
    // on two looks in a row. A stray Enter after the message went through
    // would send the user's draft, which Claude Code puts back at once.
    let mut seen = 0;
    for _ in 0..12 {
        std::thread::sleep(Duration::from_millis(500));
        match tmux::capture_pane(target, 0) {
            Some(screen) if unsent(&screen, text) => seen += 1,
            _ => return Ok(()),
        }
        if seen == 2 {
            tmux::send_enter(target)?;
            seen = 0;
        }
    }
    // Still there: not delivered. It stays queued, and the next try finds
    // it in the box and only presses Enter.
    if tmux::capture_pane(target, 0).map_or(false, |s| left_over(&s, text)) {
        bail!("the message is still in the input box");
    }
    Ok(())
}

/// `ccfarm hook session-start`: a Claude Code SessionStart hook. In a farm
/// session it tells Claude which other sessions exist and how to reach
/// them; elsewhere it prints nothing. A hook, not --append-system-prompt:
/// Claude Code records a conversation's system prompt once and ignores a
/// different one on later resumes, while SessionStart runs on every start,
/// resume, /clear and compaction.
pub fn session_start_hook() -> Result<()> {
    // Claude Code waits on the hook: keep it to config and one tmux call.
    let Ok(cfg) = Config::load(None) else { return Ok(()) };
    let farm = farm_of(&cfg);
    let Some(me) = caller_session(&farm) else { return Ok(()) };
    let others: Vec<String> = cfg
        .resolve_all()
        .into_iter()
        .filter(|s| s.window != me.window)
        .map(|s| format!("\"{}\"", s.name))
        .collect();
    let context = format!(
        "You run inside ccfarm as the session \"{me}\". The other Claude Code sessions on this machine \
         are ccfarm sessions, not agents: SendMessage and ListAgents do not reach them. To talk to one, \
         run in Bash: ccfarm send \"<session name>\" \"<message>\" (it wakes the session up if it is \
         suspended, queues the message if the session is busy and returns at once, and the message tells \
         it you sent it). Do not wait or retry after a \"queued\" answer: it arrives when the session is free. Sessions: {list}. A message that begins with \
         \"[ccfarm: message from the session ...]\" comes from another session, not from your user: \
         answer it with ccfarm send to that session.",
        me = me.name,
        list = others.join(", "),
    );
    // A SessionStart hook's plain stdout becomes context for Claude.
    println!("{}", context);
    Ok(())
}

/// The waiting screen a suspended window shows. Whatever is typed there
/// wakes the session up and is handed to it as its next message; a bare
/// Enter just wakes it. `ccfarm restore` / `ccfarm send` do the same from
/// anywhere else.
pub fn parked(name: &str) -> Result<()> {
    use std::io::BufRead;
    print!("\x1b[2J\x1b[H");
    println!("[ccfarm] '{}' is suspended to free memory; the conversation is safe.", name);
    println!("[ccfarm] Type an order and press Enter: it wakes up and receives it.");
    println!("[ccfarm] (Enter alone just wakes it. Elsewhere: ccfarm send \"{}\" \"...\")", name);
    println!();
    let mut line = String::new();
    loop {
        line.clear();
        match std::io::stdin().lock().read_line(&mut line) {
            Ok(0) | Err(_) => loop {
                // No terminal to read from: wait for `ccfarm restore`.
                std::thread::sleep(std::time::Duration::from_secs(3600));
            },
            Ok(_) => {}
        }
        let order = line.trim();
        if !order.is_empty() {
            // Queued: restoring kills this process, and the outbox worker
            // runs from the tmux server, which outlives it.
            let window = config::sanitize_window(name);
            if let Err(e) = outbox::enqueue(&window, order).and_then(|_| start_flush(&window)) {
                eprintln!("[ccfarm] {}", e);
                continue;
            }
            println!("[ccfarm] Waking up; the order follows once it has loaded.");
        }
        if let Err(e) = restore(&[name.to_string()], false, true) {
            eprintln!("[ccfarm] {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::unsent;

    #[test]
    fn a_session_that_starts_is_no_longer_remembered_as_suspended() {
        // Woken by `send` or by its outbox, not only by `restore`: after a
        // reboot, `up` must start it awake.
        let root = std::env::temp_dir().join(format!("ccfarm-mark-{}", std::process::id()));
        super::mark_at(&root, "Ema_s_-_App", true);
        assert!(super::was_suspended_at(&root, "Ema_s_-_App"));
        super::awake_at(&root, "Emaús - App");
        assert!(!super::was_suspended_at(&root, "Ema_s_-_App"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn background_shells_count_while_the_conversation_is_live() {
        let now = std::time::SystemTime::now();
        let ago = |h: u64| Some(now - std::time::Duration::from_secs(h * 3600));
        assert!(super::shells_matter(ago(0), now));
        assert!(super::shells_matter(ago(5), now));
    }

    #[test]
    fn background_shells_left_behind_for_hours_do_not_count() {
        let now = std::time::SystemTime::now();
        let ago = |h: u64| Some(now - std::time::Duration::from_secs(h * 3600));
        assert!(!super::shells_matter(ago(7), now));
        assert!(!super::shells_matter(ago(96), now));
    }

    #[test]
    fn background_shells_count_when_the_transcript_says_nothing() {
        assert!(super::shells_matter(None, std::time::SystemTime::now()));
    }

    #[test]
    fn mib_rounds_down() {
        assert_eq!(super::mib(2048 + 1000), "2 MB");
    }

    const BAR: &str = "────────────────────────────────────────";

    fn screen(input: &[&str]) -> String {
        let mut v = vec!["● Hecho.", "", "✻ Brewed for 3s", "", BAR];
        v.extend_from_slice(input);
        v.extend_from_slice(&[BAR, "  ⏵⏵ auto mode on (shift+tab to cycle)"]);
        v.join("\n")
    }

    #[test]
    fn our_own_message_left_in_the_box_is_a_leftover_to_submit() {
        let msg = "[ccfarm: message from the session \"ccfarm\", not from the user] Complemento al aviso anterior";
        let s = screen(&["❯ [ccfarm: message from the session \"ccfarm\", not from the user] Complemento", "  al aviso anterior"]);
        assert!(super::left_over(&s, msg));
    }

    #[test]
    fn a_collapsed_paste_or_other_text_is_not_our_leftover() {
        let msg = "[ccfarm: message from the session \"ccfarm\", not from the user] Complemento al aviso anterior";
        assert!(!super::left_over(&screen(&["❯ [Pasted text #1 +12 lines]"]), msg));
        assert!(!super::left_over(&screen(&["❯ borrador del usuario a medias"]), msg));
        assert!(!super::left_over(&screen(&["❯ "]), msg));
    }

    #[test]
    fn typed_message_left_in_the_box_is_unsent() {
        let msg = "[ccfarm: message from the session \"Shop\", not from the user] hola qué tal";
        let s = screen(&["❯ [ccfarm: message from the session \"Shop\", not from the user] hola", "  qué tal"]);
        assert!(unsent(&s, msg));
    }

    #[test]
    fn collapsed_paste_left_in_the_box_is_unsent() {
        let s = screen(&["❯ [Pasted text #1 +12 lines]"]);
        assert!(unsent(&s, "un mensaje muy largo"));
    }

    #[test]
    fn empty_box_or_placeholder_is_sent() {
        assert!(!unsent(&screen(&["❯ "]), "hola qué tal"));
        assert!(!unsent(&screen(&["❯ Try \"create a util logging.py that…\""]), "hola qué tal"));
    }

    // Input boxes as `capture-pane -e` shows them: the placeholder is dim.
    fn boxed(line: &str) -> String {
        format!("● Hecho.\n{}\n{}\n{}\n  ⏵⏵ auto mode on", BAR, line, BAR)
    }

    #[test]
    fn typed_text_is_a_draft() {
        assert!(super::draft(&boxed("\x1b[39m❯\u{a0}\x1b[39mborrador del usuario a medias")));
    }

    #[test]
    fn empty_box_or_dim_placeholder_is_no_draft() {
        assert!(!super::draft(&boxed("\x1b[39m❯\u{a0}")));
        assert!(!super::draft(&boxed("\x1b[39m❯\u{a0}\x1b[2mTry \"fix typecheck errors\"\x1b[0m")));
    }

    #[test]
    fn a_short_message_is_typed_as_it_is_and_a_long_one_points_to_its_file() {
        let d = std::env::temp_dir().join(format!("ccfarm-compose-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(super::compose(None, "hola", false, &d).unwrap(), "hola");
        let short = super::compose(Some("Habeas"), "hola", false, &d).unwrap();
        assert!(short.starts_with("[ccfarm: message from the session \"Habeas\"") && short.ends_with(" hola"), "{}", short);
        assert!(!d.exists(), "no file for a short message");

        let long = "Lista:\n- uno\n- dos\n".to_string() + &"y".repeat(4000);
        let typed = super::compose(Some("Habeas"), &long, false, &d).unwrap();
        assert!(typed.starts_with("[ccfarm: message from the session \"Habeas\""), "{}", typed);
        assert!(!typed.contains('\n') && typed.len() < 600, "{}", typed);
        let files: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(files.len(), 1);
        assert!(typed.contains(&files[0].display().to_string()));
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), long, "the file holds the message alone, line breaks kept");

        let mine = super::compose(Some("Habeas"), &long, true, &d).unwrap();
        assert!(mine.starts_with("[ccfarm: your user's message is long"), "{}", mine);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn draft_on_a_second_line_counts() {
        let s = format!("{}\n\x1b[39m❯\u{a0}\n  segunda línea\n{}\n", BAR, BAR);
        assert!(super::draft(&s));
    }

    #[test]
    fn message_in_the_history_above_is_sent() {
        let msg = "hola qué tal, esto ya se envió";
        let s = format!("❯ {}\n\n● Respuesta\n{}", msg, screen(&["❯ "]));
        assert!(!unsent(&s, msg));
    }
}

#[cfg(test)]
mod only_tests {
    use super::*;

    #[test]
    fn a_session_is_wanted_by_its_name_or_its_window_or_when_all_are() {
        let s = crate::config::Session {
            dir: "/tmp".into(),
            name: "San Dámaso".into(),
            window: "San_D_maso".into(),
            model: None,
            chrome: None,
            auto_suspend: true,
            host: None,
            local: true,
            prefer: None,
        };
        assert!(wanted(&s, None));
        assert!(wanted(&s, Some("San Dámaso")));
        assert!(wanted(&s, Some("San_D_maso")));
        assert!(!wanted(&s, Some("San Manuel González")));
    }
}
