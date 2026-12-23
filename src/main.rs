//! ccfarm — orchestrator for Claude Code sessions on top of tmux.
//!
//! Claude processes ALWAYS live inside tmux. The interface depends on where
//! it is run from: over SSH it attaches in the current terminal; in a local
//! graphical session it opens one tab per session, each one a view onto its
//! tmux window.

mod agent;
mod autostart;
mod config;
mod farm;
mod keepalive;
mod outbox;
mod paths;
mod prompt;
mod rcwatch;
mod mcp;
mod reply;
mod stuck;
mod leftovers;
mod longmsg;
mod moving;
mod suspend;
mod tmux;
mod transcripts;
mod ui;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use config::{Config, Session};
use fs2::FileExt;
use std::path::PathBuf;
use std::process::Command;

#[derive(Parser)]
#[command(
    name = "ccfarm",
    version,
    about = "Orchestrator for Claude Code sessions on top of tmux",
    disable_help_subcommand = true
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum HookCmd {
    /// SessionStart: tells a farm session which other sessions exist and how to reach them
    SessionStart,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start (or resume) every session in the file
    Up {
        /// Alternative sessions file
        #[arg(short, long)]
        file: Option<PathBuf>,
        /// Start and open every session, waking up the suspended ones too
        #[arg(long)]
        all: bool,
        /// Only start the processes: open no tabs and do not attach
        #[arg(long)]
        no_tabs: bool,
    },
    /// Attach to tmux, evicting the previous client
    #[command(alias = "a")]
    Attach {
        /// Specific session to jump to (on whichever host it lives: that
        /// host opens it in a window on its desktop)
        name: Option<String>,
        /// Open it in a window on this host's desktop, even when asked over ssh
        #[arg(long)]
        desktop: bool,
    },
    /// Show the state of the sessions, on every host of the farm
    #[command(alias = "ls")]
    List {
        /// (internal) This host's rows only, for the host that asks
        #[arg(long, hide = true)]
        rows: bool,
        /// (internal) With --rows: only this session's row
        #[arg(long, hide = true)]
        only: Option<String>,
    },
    /// Copy the sessions file and the placement to the other hosts
    Sync,
    /// Move sessions to another host: suspend them, copy their folder and conversation, start them there.
    /// Sessions sharing a folder move together: ccfarm move "a" "b" <host>
    Move {
        /// The sessions, then the host
        #[arg(required = true, num_args = 2..)]
        args: Vec<String>,
        /// Move it even if it is busy, interrupting what it is doing
        #[arg(long)]
        force: bool,
    },
    /// (internal) Record where a session lives, on the coordinating host
    #[command(hide = true)]
    Place { name: String, host: String },
    /// (internal) Receiving end of a move
    #[command(hide = true)]
    Adopt {
        name: String,
        #[arg(long)]
        suspended: bool,
        #[arg(long)]
        fork: bool,
    },
    /// Close a session and its restart loop
    Stop { name: String },
    /// Free a session's memory: close its claude, keep the conversation
    Suspend {
        /// Sessions to suspend
        names: Vec<String>,
        /// Every idle session (never the one running this command)
        #[arg(long)]
        idle: bool,
        /// Suspend busy sessions too, interrupting what they are doing
        #[arg(long)]
        force: bool,
    },
    /// Suspend sessions and start them again, resuming their conversation
    Restart {
        /// Sessions to restart
        names: Vec<String>,
        /// Restart busy sessions too, interrupting what they are doing
        #[arg(long)]
        force: bool,
        /// Resume a copy of the conversation (same history, new session id): reloads what Claude Code ties to the id, such as a connector's tool list
        #[arg(long)]
        fork: bool,
    },
    /// Bring suspended sessions back, resuming their conversation
    Restore {
        /// Sessions to restore
        names: Vec<String>,
        /// Every suspended session
        #[arg(long)]
        all: bool,
    },
    /// Close everything
    Kill,
    /// Open the sessions file in $EDITOR
    Edit,
    /// Diagnostics: tmux, claude, ssh-agent, Remote Control
    Doctor,
    /// Install the persistent ssh-agent as a user service
    AgentInstall,
    /// Undo agent-install (only ever touches what ccfarm itself wrote)
    AgentUninstall,
    /// Start the farm (ccfarm up) on every login to the desktop
    AutostartInstall,
    /// Undo autostart-install (only ever removes ccfarm's own entry)
    AutostartUninstall,
    /// (internal) View of one window, used by the tabs
    #[command(hide = true)]
    View { window: String },
    /// (internal) Loop that keeps a session alive
    #[command(hide = true)]
    Keepalive {
        dir: PathBuf,
        name: String,
        #[arg(long)]
        model: Option<String>,
        /// Start claude with --chrome
        #[arg(long, conflicts_with = "no_chrome")]
        chrome: bool,
        /// Start claude with --no-chrome
        #[arg(long)]
        no_chrome: bool,
    },
    /// Give a session an order, waking it up first if it is suspended.
    /// Sent from another session, the message says who it comes from
    Send {
        name: String,
        /// The message; "-" or nothing reads it from standard input, with no length limit
        text: Option<String>,
        /// Relaying the user's own words: do not mark the sending session
        #[arg(long)]
        as_user: bool,
        /// (internal) The sending session, when the message comes from another host
        #[arg(long, hide = true)]
        from: Option<String>,
    },
    /// Claude Code hook entry points (configured in ~/.claude/settings.json)
    #[command(subcommand)]
    Hook(HookCmd),
    /// (internal) Types an order into a window once Claude Code is ready
    #[command(hide = true)]
    Deliver { target: String, text: String },
    /// (internal) Types a session's queued messages in once it is free
    #[command(hide = true)]
    Flush { window: String },
    /// MCP server on stdin/stdout, for a gateway that reaches this host over ssh
    Mcp {
        /// Who the gateway logged in, for the audit log
        #[arg(long)]
        who: Option<String>,
        /// Run as a restricted ssh key's command: who comes from the command
        /// asked for, which must be `ccfarm mcp --who <email>`
        #[arg(long, conflicts_with = "who")]
        ssh: bool,
    },
    /// (internal) A session's last exchanges, as JSON
    #[command(hide = true)]
    Reply {
        name: String,
        #[arg(long, default_value_t = 5)]
        last: usize,
        /// All the exchanges from this time on (seconds since the epoch), instead of the last ones
        #[arg(long)]
        since: Option<u64>,
    },
    /// (internal) Cuts the turn a session is running, as Escape does
    #[command(hide = true)]
    Interrupt { name: String },
    /// The question a session waits on, as JSON (null if none)
    Prompt { name: String },
    /// Answer the question a session waits on with one of its options
    Answer {
        name: String,
        /// Number of the option, as `prompt` gives it
        #[arg(long)]
        option: u32,
        /// The question's fingerprint, as `prompt` gives it: the answer goes
        /// only if that question is still the one on screen
        #[arg(long)]
        expect: String,
    },
    /// (internal) Waiting screen of a suspended session
    #[command(hide = true)]
    Parked { name: String },
    /// What each session has left running (background shells, detached processes, docker containers)
    Leftovers,
    /// Never ask about a leftover again: its key, as `leftovers` shows it
    Keep { key: String },
    /// (internal) Automatic suspension under memory pressure
    #[command(hide = true)]
    Memwatch,
    /// (internal) Remote Control watcher
    #[command(hide = true)]
    Rcwatch {
        /// Say once what it would do with each window, doing nothing
        #[arg(long)]
        dry_run: bool,
    },
}

/// Sends the command for the named sessions that live on other hosts to
/// those hosts, and returns the names left for this one.
fn elsewhere(names: &[String], cmd: &str, flags: &[&str]) -> Result<Vec<String>> {
    let Some(cfg) = Config::load(None).ok().filter(|c| !c.hosts.is_empty()) else {
        return Ok(names.to_vec());
    };
    let (local, remote) = farm::partition(&cfg, names);
    for (host, address, ns) in remote {
        let mut args = vec![cmd.to_string()];
        args.extend(flags.iter().map(|f| f.to_string()));
        args.extend(ns);
        if let Err(e) = farm::forward(&address, &args) {
            eprintln!("{}: {}", host, e);
        }
    }
    Ok(local)
}

/// The address of the host `name` lives on, if it is not this one.
fn remote_host(name: &str) -> Option<String> {
    let cfg = Config::load(None).ok().filter(|c| !c.hosts.is_empty())?;
    let (_, remote) = farm::partition(&cfg, &[name.to_string()]);
    remote.into_iter().next().map(|(_, address, _)| address)
}

fn tmux_session() -> String {
    std::env::var("CCFARM_SESSION").unwrap_or_else(|_| {
        Config::load(None)
            .map(|c| c.tmux_session)
            .unwrap_or_else(|_| "cc".into())
    })
}

fn main() {
    let cli = Cli::parse();
    // Started over ssh, or by a tmux server started over ssh: take the
    // desktop's variables, so tabs still open on this host's desktop.
    ui::borrow_desktop_env();
    let cmd = cli.cmd.unwrap_or(Cmd::Up { file: None, all: false, no_tabs: false });
    if let Err(e) = execute(cmd) {
        eprintln!("{}", e);
        std::process::exit(1);
    }
}

fn execute(cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Up { file, all, no_tabs } => up(file.as_deref(), all, !no_tabs),
        Cmd::Attach { name, desktop } => attach(name.as_deref(), desktop),
        Cmd::List { rows, only } => suspend::list(rows, only.as_deref()),
        Cmd::Sync => farm::sync(&Config::load(None)?),
        Cmd::Move { mut args, force } => {
            let host = args.pop().unwrap_or_default();
            suspend::move_sessions(&args, &host, force)
        }
        Cmd::Place { name, host } => suspend::place(&name, &host),
        Cmd::Adopt { name, suspended, fork } => suspend::adopt(&name, suspended, fork),
        Cmd::Stop { name } => {
            let local = elsewhere(&[name], "stop", &[])?;
            local.first().map_or(Ok(()), |n| stop(n))
        }
        Cmd::Suspend { names, idle, force } => {
            let local = elsewhere(&names, "suspend", if force { &["--force"] } else { &[] })?;
            if local.is_empty() && !idle {
                return Ok(());
            }
            suspend::suspend(&local, idle, force)
        }
        Cmd::Restore { names, all } => {
            let local = elsewhere(&names, "restore", &[])?;
            if local.is_empty() && !all {
                return Ok(());
            }
            suspend::restore(&local, all, true)
        }
        Cmd::Restart { names, force, fork } => {
            let mut flags = Vec::new();
            if force {
                flags.push("--force");
            }
            if fork {
                flags.push("--fork");
            }
            let local = elsewhere(&names, "restart", &flags)?;
            if local.is_empty() {
                return Ok(());
            }
            suspend::restart(&local, force, fork)
        }
        Cmd::Parked { name } => suspend::parked(&name),
        Cmd::Leftovers => suspend::leftovers(),
        Cmd::Keep { key } => suspend::keep(&key),
        Cmd::Memwatch => suspend::memwatch(),
        Cmd::Send { name, text, as_user, from } => {
            let text = message_text(text, std::io::stdin().lock())?;
            if let Some(cfg) = Config::load(None).ok().filter(|c| !c.hosts.is_empty()) {
                let (_, remote) = farm::partition(&cfg, std::slice::from_ref(&name));
                if let Some((_, address, _)) = remote.first() {
                    // The text goes on ssh's standard input: a command line
                    // has a length limit, stdin has none.
                    let mut args = vec!["send".to_string(), name.clone(), "-".to_string()];
                    if as_user {
                        args.push("--as-user".into());
                    } else if let Some(f) = from.or_else(suspend::caller_name) {
                        args.extend(["--from".to_string(), f]);
                    }
                    return farm::forward_with_input(address, &args, &text);
                }
            }
            suspend::send(&name, &text, as_user, from.as_deref())
        }
        Cmd::Hook(HookCmd::SessionStart) => suspend::session_start_hook(),
        Cmd::Deliver { target, text } => suspend::deliver(&target, &text),
        Cmd::Flush { window } => suspend::flush(&window),
        Cmd::Mcp { who, ssh: false } => mcp::run(who.as_deref()),
        Cmd::Mcp { ssh: true, .. } => {
            let asked = std::env::var("SSH_ORIGINAL_COMMAND").ok();
            match mcp::who_from_ssh(asked.as_deref()) {
                Ok(who) => mcp::run(Some(&who)),
                Err(e) => anyhow::bail!(e),
            }
        }
        Cmd::Reply { name, last, since } => {
            let args: Vec<String> = match since {
                Some(t) => vec!["--since".into(), t.to_string()],
                None => vec!["--last".into(), last.to_string()],
            };
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let local = elsewhere(std::slice::from_ref(&name), "reply", &args)?;
            if local.is_empty() {
                return Ok(());
            }
            let all = match since {
                Some(t) => suspend::exchanges_since(&name, t)?,
                None => suspend::exchanges(&name, last)?,
            };
            println!("{}", serde_json::to_string(&all)?);
            Ok(())
        }
        Cmd::Interrupt { name } => {
            let local = elsewhere(std::slice::from_ref(&name), "interrupt", &[])?;
            local.first().map_or(Ok(()), |n| suspend::interrupt(n))
        }
        Cmd::Prompt { name } => match remote_host(&name) {
            Some(address) => farm::forward(&address, &["prompt".into(), name]),
            None => suspend::prompt(&name),
        },
        Cmd::Answer { name, option, expect } => match remote_host(&name) {
            Some(address) => farm::forward(&address, &["answer".into(), "--option".into(), option.to_string(), "--expect".into(), expect, name]),
            None => suspend::answer(&name, option, &expect),
        },
        Cmd::Kill => kill(),
        Cmd::Edit => edit(),
        Cmd::Doctor => doctor(),
        Cmd::AgentInstall => agent::install(),
        Cmd::AgentUninstall => agent::uninstall(),
        Cmd::AutostartInstall => autostart::install(),
        Cmd::AutostartUninstall => autostart::uninstall(),
        Cmd::View { window } => view(&window),
        Cmd::Keepalive { dir, name, model, chrome, no_chrome } => {
            let chrome = if chrome { Some(true) } else if no_chrome { Some(false) } else { None };
            keepalive::run(&dir, &name, model.as_deref(), chrome)
        }
        Cmd::Rcwatch { dry_run: true } => {
            rcwatch::dry_run(&tmux_session());
            Ok(())
        }
        Cmd::Rcwatch { dry_run: false } => {
            rcwatch::run(&tmux_session());
            Ok(())
        }
    }
}

/// Command tmux will run in the window: this very binary, quoted.
fn self_command(args: &[&str]) -> String {
    let exe = paths::self_exe();
    let mut parts = vec![shell_quote(&exe.to_string_lossy())];
    parts.extend(args.iter().map(|a| shell_quote(a)));
    parts.join(" ")
}

/// What a session's window runs: the restart loop, with its model.
fn keepalive_command(s: &Session) -> String {
    let dir = s.dir.to_string_lossy();
    let mut kargs: Vec<&str> = vec!["keepalive", &dir, &s.name];
    if let Some(m) = &s.model {
        kargs.push("--model");
        kargs.push(m);
    }
    match s.chrome {
        Some(true) => kargs.push("--chrome"),
        Some(false) => kargs.push("--no-chrome"),
        None => {}
    }
    self_command(&kargs)
}

pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

// ===================================================================
// up
// ===================================================================
fn up(file: Option<&std::path::Path>, all: bool, tabs: bool) -> Result<()> {
    if !tmux::available() {
        bail!("tmux is not installed");
    }
    let cfg = Config::load(file)?;
    let sessions: Vec<Session> = cfg.resolve();
    // A host of the farm with no session of its own still gets its tmux
    // and watchers, ready for sessions to move in.
    let empty_note = if sessions.is_empty() {
        let me = farm::this_machine();
        let me = farm::local_host(&cfg.hosts, &me).map(|h| h.name.clone());
        Some(farm::nothing_here(&cfg.hosts, me.as_deref(), &cfg.resolve_all())?)
    } else {
        None
    };
    let session = cfg.tmux_session.clone();

    // Lock: two simultaneous starts must not create the windows at once.
    std::fs::create_dir_all(paths::state_dir())?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(paths::state_dir().join("farm.lock"))?;
    if lock.try_lock_exclusive().is_err() {
        bail!("another ccfarm instance is starting up; try again in a moment");
    }

    let ag = agent::resolve();
    agent::report(&ag);

    let mut existing = tmux::windows(&session);
    let mut fresh = !tmux::has_session(&session);

    for s in &sessions {
        if existing.contains(&s.window) {
            continue; // already running: left alone
        }
        // Suspended when last seen (before a reboot, say): it stays so.
        let command = if !all && suspend::was_suspended(&s.window) {
            self_command(&["parked", &s.name])
        } else {
            suspend::mark(&s.window, false);
            keepalive_command(s)
        };
        if fresh {
            tmux::new_session_detached(&session, &s.window, &s.dir, &command)?;
            fresh = false;
        } else {
            tmux::new_window(&session, &s.window, &s.dir, &command)?;
        }
        existing.push(s.window.clone());
    }

    if cfg.remote_control_watch && !existing.iter().any(|w| w == "rc-watch") {
        let command = self_command(&["rcwatch"]);
        let dir = paths::home();
        if fresh {
            tmux::new_session_detached(&session, "rc-watch", &dir, &command)?;
            fresh = false;
        } else {
            tmux::new_window(&session, "rc-watch", &dir, &command)?;
        }
    }

    if cfg.auto_suspend.enabled && !existing.iter().any(|w| w == "mem-watch") {
        let command = self_command(&["memwatch"]);
        if fresh {
            tmux::new_session_detached(&session, "mem-watch", &paths::home(), &command)?;
        } else {
            tmux::new_window(&session, "mem-watch", &paths::home(), &command)?;
        }
    }

    // Also applied to windows that were already running, so an upgrade
    // protects them without restarting anything.
    for w in sessions.iter().map(|s| s.window.as_str()).chain(["rc-watch", "mem-watch"]) {
        tmux::respawn_on_kill(&session, w);
    }

    if let Some(a) = &ag {
        let l = a.link.to_string_lossy().to_string();
        tmux::setenv(Some(&session), "SSH_AUTH_SOCK", &l);
        tmux::setenv(None, "SSH_AUTH_SOCK", &l);
    }
    drop(lock);

    // Suspended sessions get their tab back when they wake up; --all
    // wakes them now (restore opens their tabs).
    if let Some(note) = empty_note {
        println!("{}", note);
        println!("tmux '{}' is running with its watchers, ready for sessions to move in.", session);
        return Ok(());
    }
    if all && !suspend::suspended_windows().is_empty() {
        suspend::restore(&[], true, tabs)?;
    }
    if !tabs {
        println!("Sessions running in tmux '{}'. Tabs: ccfarm up; terminal: ccfarm attach", session);
        return Ok(());
    }
    let suspended = suspend::suspended_windows();
    let tabs: Vec<ui::Tab> = sessions
        .iter()
        .filter(|s| !suspended.contains(&s.window))
        .map(|s| ui::Tab { title: s.name.clone(), window: s.window.clone() })
        .collect();
    if ui::mode() == ui::Mode::Gui {
        match ui::detect_terminal() {
            Some(term) => {
                ui::open_tabs(&term, &tabs);
                println!("Sessions running in tmux '{}'. From elsewhere: ccfarm attach", session);
                return Ok(());
            }
            None => eprintln!("No known terminal emulator; opening tmux here."),
        }
    }
    tmux::attach_exec(&session, true);
}

// ===================================================================
// remaining subcommands
// ===================================================================
/// Where `ccfarm attach <name>` shows the session.
#[derive(Debug, PartialEq)]
enum Opening {
    /// It lives on the host at this address: that host opens it on its
    /// own desktop.
    Forward(String),
    /// A terminal window on this host's desktop.
    Window,
    /// Attached in the terminal ccfarm runs in.
    Here,
    /// A window was asked for and there is no desktop or terminal for it.
    NoDesktop,
}

/// `remote`: the host the session lives on, if not this one; `desktop`:
/// --desktop, a window here even when asked over ssh; `can_open`: this
/// host has a desktop and a terminal to open a window with.
fn how_to_attach(remote: Option<String>, desktop: bool, mode: ui::Mode, can_open: bool) -> Opening {
    match remote {
        Some(address) => Opening::Forward(address),
        None if desktop && can_open => Opening::Window,
        None if desktop => Opening::NoDesktop,
        None if mode == ui::Mode::Gui && can_open => Opening::Window,
        None => Opening::Here,
    }
}

fn attach(name: Option<&str>, desktop: bool) -> Result<()> {
    let session = tmux_session();
    if let Some(n) = name {
        let term = ui::detect_terminal().filter(|_| ui::desktop());
        match how_to_attach(remote_host(n), desktop, ui::mode(), term.is_some()) {
            Opening::Forward(address) => {
                return farm::forward(&address, &["attach".into(), "--desktop".into(), n.to_string()]);
            }
            Opening::NoDesktop => bail!("there is no desktop here to open '{}' on", n),
            Opening::Window => {
                if !tmux::has_session(&session) {
                    bail!("there is no '{}' session running", session);
                }
                let tab = ui::Tab { title: n.to_string(), window: config::sanitize_window(n) };
                ui::open_tabs(&term.unwrap_or_default(), &[tab]);
                return Ok(());
            }
            Opening::Here => {}
        }
    }
    if !tmux::has_session(&session) {
        bail!("there is no '{}' session running", session);
    }
    if let Some(n) = name {
        tmux::select_window(&session, &config::sanitize_window(n));
    }
    // -d evicts the previous client: it takes over the session
    tmux::attach_exec(&session, true);
}

fn view(window: &str) -> Result<()> {
    let session = tmux_session();
    if !tmux::has_session(&session) {
        eprintln!("Session {} does not exist", session);
        std::thread::sleep(std::time::Duration::from_secs(5));
        std::process::exit(1);
    }
    let alias = format!("view-{}", window);
    let mut waiting = false;
    loop {
        // Never fall back to whatever window the group happens to show:
        // with this one gone, wait for it to come back.
        let Some(id) = tmux::window_id(&session, window) else {
            if !waiting {
                println!("Window {} does not exist; waiting for it (ccfarm up recreates it)...", window);
                waiting = true;
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
            continue;
        };
        waiting = false;
        if !tmux::has_session(&alias) {
            tmux::new_grouped_session(&session, &alias)?;
        }
        tmux::select_window(&alias, window);
        tmux::pin_view(&alias, &id);

        // exec is not used: on exit the view session must be cleaned up.
        let _ = Command::new("tmux")
            .args(["attach", "-t", &format!("={}", alias)])
            .status();
        // Detached by hand, or the session killed (`ccfarm stop`): done.
        if !tmux::view_lost(&alias) {
            tmux::kill_session(&alias);
            return Ok(());
        }
        print!("\x1b[2J\x1b[H");
    }
}

fn stop(name: &str) -> Result<()> {
    let session = tmux_session();
    let w = config::sanitize_window(name);
    if tmux::window_id(&session, &w).is_some() {
        // Its tab first: with the window gone first, the tab would wait
        // for it to come back.
        ui::close_view(name, &w);
        tmux::kill_window(&session, &w);
        println!("Closed '{}'.", w);
        Ok(())
    } else {
        bail!("window '{}' does not exist", w)
    }
}

fn kill() -> Result<()> {
    let session = tmux_session();
    for s in tmux::list_sessions() {
        if s.starts_with("view-") {
            tmux::kill_session(&s);
        }
    }
    if tmux::kill_session(&session) {
        println!("Everything closed.");
    } else {
        println!("There was nothing open.");
    }
    Ok(())
}

fn edit() -> Result<()> {
    let f = paths::config_file();
    if !f.exists() {
        if let Some(p) = f.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::write(&f, config::TEMPLATE)?;
    }
    let editor = std::env::var("EDITOR").unwrap_or_else(|_| "nano".into());
    Command::new(editor).arg(&f).status()?;
    Ok(())
}

fn doctor() -> Result<()> {
    let ok = "  [ok]";
    let ko = "  [!!]";

    println!("== Tools");
    match tmux::version() {
        Some(v) => println!("{} {}", ok, v),
        None => println!("{} tmux is missing", ko),
    }
    match Command::new("claude").arg("--version").output() {
        Ok(o) if o.status.success() => println!(
            "{} claude {}",
            ok,
            String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("")
        ),
        _ => println!("{} claude is missing (or does not answer)", ko),
    }

    println!("== ssh-agent");
    println!(
        "  SSH_AUTH_SOCK={}",
        std::env::var("SSH_AUTH_SOCK").unwrap_or_else(|_| "<empty>".into())
    );
    match agent::best_persistent() {
        Some(f) => println!("{} persistent agent at {}", ok, f.display()),
        None => println!("{} no persistent agent — run 'ccfarm agent-install'", ko),
    }
    match agent::resolve() {
        Some(r) => {
            if agent::has_keys(&r.link) {
                println!("{} keys loaded: {}", ok, agent::key_count(&r.link));
            } else {
                println!("{} no keys loaded (ssh-add ~/.ssh/id_ed25519)", ko);
            }
            if !r.persistent {
                println!("{} using an ephemeral agent: {}", ko, r.target.display());
            }
        }
        None => println!("{} no agent is reachable", ko),
    }
    if std::env::var("SSH_CONNECTION").is_ok() {
        println!("  (this shell is an SSH connection)");
    }

    println!("== Remote Control");
    let settings = paths::home().join(".claude/settings.json");
    let txt = std::fs::read_to_string(&settings).unwrap_or_default();
    if txt.replace(' ', "").contains("\"remoteControlAtStartup\":true") {
        println!("{} remoteControlAtStartup is on", ok);
    } else {
        println!("{} set \"remoteControlAtStartup\": true in {}", ko, settings.display());
    }
    for v in [
        "DISABLE_TELEMETRY",
        "DO_NOT_TRACK",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
        "DISABLE_GROWTHBOOK",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_API_KEY",
    ] {
        if std::env::var(v).is_ok() {
            println!("{} {} is set: it prevents Remote Control", ko, v);
        }
    }

    println!("== Sessions");
    println!("  file: {}", paths::config_file().display());
    match Config::load(None) {
        Ok(c) => {
            println!("  tmux: {}", c.tmux_session);
            println!(
                "  model: {}",
                c.model.as_deref().unwrap_or("<Claude Code's default>")
            );
            for s in c.resolve() {
                let model = match &s.model {
                    Some(m) => format!("  [{}]", m),
                    None => String::new(),
                };
                println!("  - {:<24} {}{}", s.name, s.dir.display(), model);
            }
        }
        Err(e) => println!("{} {}", ko, e),
    }
    println!("== Running");
    suspend::list(false, None)?;
    Ok(())
}

/// The text of `ccfarm send`: the argument, or standard input when it is
/// "-" or missing (for messages too long for a command line).
fn message_text(text: Option<String>, mut stdin: impl std::io::Read) -> Result<String> {
    let text = match text {
        Some(t) if t != "-" => t,
        _ => {
            let mut s = String::new();
            stdin.read_to_string(&mut s)?;
            s.trim_end_matches(['\n', '\r']).to_string()
        }
    };
    if text.trim().is_empty() {
        anyhow::bail!("the message is empty");
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_session_on_another_host_is_opened_by_that_host_on_its_desktop() {
        assert_eq!(how_to_attach(Some("10.0.0.2".into()), false, ui::Mode::Tmux, true), Opening::Forward("10.0.0.2".into()));
        assert_eq!(how_to_attach(Some("10.0.0.2".into()), true, ui::Mode::Gui, true), Opening::Forward("10.0.0.2".into()));
    }

    #[test]
    fn a_local_session_opens_in_a_window_on_the_desktop_or_attaches_here() {
        assert_eq!(how_to_attach(None, false, ui::Mode::Gui, true), Opening::Window);
        assert_eq!(how_to_attach(None, false, ui::Mode::Tmux, true), Opening::Here);
        assert_eq!(how_to_attach(None, false, ui::Mode::Gui, false), Opening::Here);
    }

    #[test]
    fn asked_for_the_desktop_it_opens_a_window_even_over_ssh_or_says_why_not() {
        assert_eq!(how_to_attach(None, true, ui::Mode::Tmux, true), Opening::Window);
        assert_eq!(how_to_attach(None, true, ui::Mode::Tmux, false), Opening::NoDesktop);
    }

    use super::*;

    #[test]
    fn the_message_comes_from_stdin_when_it_is_dash_or_missing() {
        assert_eq!(message_text(Some("hola".into()), &b"ignored"[..]).unwrap(), "hola");
        let long = "x".repeat(300_000);
        assert_eq!(message_text(Some("-".into()), long.as_bytes()).unwrap(), long);
        assert_eq!(message_text(None, &b"desde stdin\n"[..]).unwrap(), "desde stdin");
        assert!(message_text(None, &b"  \n"[..]).is_err());
    }

    fn session(chrome: Option<bool>) -> Session {
        Session {
            dir: "/p".into(),
            name: "a".into(),
            window: "a".into(),
            model: Some("opus".into()),
            chrome,
            auto_suspend: true,
            host: None,
            local: true,
            prefer: None,
        }
    }

    #[test]
    fn the_window_runs_keepalive_with_the_sessions_chrome_choice() {
        assert!(keepalive_command(&session(Some(true))).ends_with("'--model' 'opus' '--chrome'"));
        assert!(keepalive_command(&session(Some(false))).ends_with("'--model' 'opus' '--no-chrome'"));
        assert!(keepalive_command(&session(None)).ends_with("'--model' 'opus'"));
    }
}
