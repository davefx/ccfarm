# ccfarm

Orchestrator for Claude Code sessions on top of tmux. It replaces the
`cc-farm.sh`, `cc-keepalive.sh`, `cc-view.sh` and `cc-rc-watch.sh` scripts
and the agent installer: everything in a single binary.

## Installation

```bash
cargo build --release
install -Dm755 target/release/ccfarm ~/.local/bin/ccfarm
```

The bundled `Cargo.lock` pins a set of dependencies that compiles even with
old toolchains (tested with cargo 1.75). Delete it if you would rather let
cargo resolve freely.

## Usage

| Command | What it does |
| --- | --- |
| `ccfarm` | Starts or resumes every session in the file |
| `ccfarm up -f other.toml` | Same, with a different file |
| `ccfarm up --no-tabs` | Only starts what is missing: opens no tabs and does not attach |
| `ccfarm attach [name]` | Attaches to tmux, **evicting** the previous client. With a name, on a desktop it opens that session in a window instead; a session living on another host is opened by that host, on its own desktop. `--desktop` asks for the window even over ssh |
| `ccfarm list` | State of the sessions |
| `ccfarm stop <name>` | Closes a session and its restart loop |
| `ccfarm suspend` / `restore` / `send` | Frees a session's memory and brings it back (see below) |
| `ccfarm kill` | Closes everything |
| `ccfarm edit` | Opens the file in `$EDITOR` |
| `ccfarm doctor` | Full diagnostics |
| `ccfarm agent-install` | Adopts a persistent ssh-agent, installing one only if needed |
| `ccfarm agent-uninstall` | Undoes `agent-install` |
| `ccfarm autostart-install` | Starts the farm (`ccfarm up`) on every login to the desktop, so it comes back after a reboot |
| `ccfarm autostart-uninstall` | Undoes `autostart-install` |

Only `up` accepts `-f`; every other command uses the default file.

## Sessions file

`~/.config/ccfarm/sessions.toml` (created on its own the first time):

```toml
tmux_session = "cc"
remote_control_watch = true
model = "claude-opus-4-8"   # default model, optional
chrome = true                # Claude in Chrome on in every session (false: off), optional

[[session]]
path = "~/projects/api"
name = "refactor-auth"

[[session]]
path = "~/projects/api"
name = "bug-webhooks"
model = "sonnet"        # overrides the default above

[[session]]
path = "~/web"          # no "name": the folder name is used
```

Several sessions per folder, each with its own name. The name is the
identifier the conversation is resumed with, so it must be unique.

The name is free text: spaces and international characters are fine
(`"Cuéntamo"`, `"Cool Candle & Co"`), and that is what the terminal tab
shows. Internally each session also gets a sanitized ASCII **window name** —
the identifier tmux and the `view` subcommand use — where anything outside
`[A-Za-z0-9_-]` becomes `_` and the result is capped at 40 characters. So two
names that differ only in punctuation can collide on the same window; ccfarm
warns and skips the repeat when they do. `ccfarm list` and `ccfarm attach
<name>` take the real name.

### Models

`model` is passed straight to `claude --model`, which takes an alias for the
latest of a family (`opus`, `sonnet`, `fable`), a full id (`claude-opus-4-8`,
`claude-sonnet-5`), or a full id with a **`[1m]` suffix** for the 1M-token
context window (`claude-opus-4-8[1m]`, `claude-sonnet-5[1m]`). ccfarm does not
check the value: which names are valid is Claude Code's business, and
hardcoding a list here would only go stale.

The square brackets are safe. Every argument ccfarm hands to tmux is
single-quoted, so `[1m]` reaches `claude` as written instead of being eaten by
shell globbing.

Three levels, most specific first:

| Where | Scope |
| --- | --- |
| `model` inside a `[[session]]` | that session |
| `CCFARM_MODEL` | the file default, for this run |
| `model` at the top of the file | every session without its own |

A session that ends up with no model at any level is started without the
flag, so Claude Code picks its own default. `CCFARM_MODEL` replaces the file
default rather than forcing every window: a session that names its own model
keeps it, because pinning one is a deliberate act.

The model applies to `claude -n` and `claude --resume` alike, so changing it
in the file and restarting the window moves an existing conversation onto
another model.

**The model is fixed when the window is created.** `ccfarm up` bakes
`--model` into the command tmux runs, and the restart loop reuses it for the
life of the window. Editing the file does not reach a session that is already
running: close it (`ccfarm stop <name>`, or `ccfarm kill` for all) and bring
it back up.

### Several machines

A farm can span several machines that reach each other over ssh without a
password, with the same user and the same folder layout:

```toml
[[host]]
name = "desk"              # the hostname, case aside
address = "192.0.2.10"

[[host]]
name = "tower"
address = "192.0.2.11"

[[session]]
path = "~/projects/clipboard-tool"
name = "clipboard-tool"
pin = "desk"               # always lives on this host
```

- The first host coordinates. A session lives there until it is placed on
  another; where each one lives is kept in
  `~/.local/state/ccfarm/placement.toml`, not in the sessions file, since it
  changes on its own. `pin` overrides it.
- Each host runs its own tmux session with the windows of the sessions that
  live on it, and opens their tabs on its own desktop.
- `send`, `restore`, `suspend`, `restart` and `stop` work from any host on
  any session: for one that lives elsewhere, ccfarm runs the same command on
  that host over ssh. A message sent to another host still says which
  session sent it.
- `ccfarm list` shows every host, with a HOST column and each host's total.
  A host that cannot be reached is shown as such.
- `ccfarm sync` copies the sessions file and the placement to the other
  hosts. Edit the file on the first host and sync.
- When ssh has no agent in its environment, ccfarm hands it
  `~/.ssh/agent.sock`, the stable link to the user's agent.
- Folders of sessions that live elsewhere need not exist on this host.
- `ccfarm move <session>... <host>` moves sessions; sessions that share a
  folder must move together (`ccfarm move "a" "b" host`), or the folder
  would split in two. Each one: it is suspended (left
  alone if busy, unless `--force`), its docker containers are stopped, its
  folder and its conversation (`~/.claude/projects/<folder>`) are copied
  with rsync onto the same paths, the placement is updated on every host,
  and the session starts on the new host as it was, awake or suspended,
  with its tab on that host's desktop. Claude Code on the new host gets the
  project's settings and trusts the folder, so it does not stop on the
  trust question. The copy left behind keeps a `.ccfarm-moved` note and is
  not deleted, so moving back only copies what changed. Crontab lines,
  systemd user units and Claude scheduled tasks that name the folder stay
  on the old host; `move` lists them.
- A command started without the desktop's variables (over ssh, or from a
  tmux server started over ssh) takes them from `systemctl --user
  show-environment`, so tabs open on the right desktop.

## How it works

Claude processes **always** live inside tmux. The interface depends on where
`ccfarm` is run from:

- **SSH connection or no graphical environment** → it attaches to tmux in the
  current terminal, with `attach -d`, which evicts any previous client.
- **Local graphical session** → it opens one tab per session. Each tab is a
  *view* (a grouped tmux session) onto its window: closing it kills nothing,
  and the work stays reachable over SSH from somewhere else.

Forceable with `CCFARM_UI=tmux|gui`. Supported emulators, in order of
preference: kgx (GNOME Console), ptyxis, gnome-terminal, konsole, xfce4-terminal,
kitty (`CCFARM_TERM` to impose one).

Running it twice duplicates nothing: there is a file lock, only the missing
windows are created, and no tabs are opened onto sessions that already have
a client.

### Resuming sessions

The first start uses `claude -n <name>`. From then on ccfarm resumes by
**session id**, not by name: it reads the transcripts Claude Code keeps for
that folder (`~/.claude/projects/<folder>/*.jsonl`), takes the most recently
written one whose current title (the last `/rename`) is exactly the session
name, and runs `claude --resume <id>`. `claude --resume <name>` alone matches
loosely, so as soon as a folder holds several conversations with similar
titles ("Cuéntamo", "Cuéntamo + Habeas") it stops at the picker instead.

If no title matches exactly, one that differs only in case is accepted
(`laudanza` resumes a conversation renamed to `Laudanza`). Only when no
transcript matches at all does ccfarm fall back to `claude --resume <name>`,
and only if the session's "already exists" mark is there; otherwise it
creates the session with `-n`. That mark is written once the session has been
alive for ten seconds, not when it ends, so that an abrupt machine reboot does
not cause a new session.

If resuming fails outright, the next matching transcript is tried, then the
name, and finally a new session is created.

### Killed windows

Every window ccfarm manages has `remain-on-exit` on and a `pane-died` hook:
when its process is killed by a **signal** — typically `systemd-oomd`, which
under memory pressure kills the whole `tmux-spawn-*.scope` of a pane, restart
loop included — the window stays where it is and tmux starts its command
again. Without that the window vanishes, and every tab looking at it
silently slides onto another window of the group, so it shows the wrong
session. A clean exit (`q`, then `exit` in the shell) still closes the
window. `ccfarm up` applies this to windows that were already running too.

A tab never shows another window than its own: if its window closes
anyway, the tab says so and waits, and reattaches as soon as the window is
back (`ccfarm up`). `ccfarm stop` closes the window's tab along with it,
and detaching (`prefix d`) closes the tab as before.

### Suspending sessions

An idle Claude Code session holds a couple of hundred MB, and what it
launches (builds, dev servers, test runs) can hold far more. Suspending one
closes its `claude` and everything under it, leaving a waiting screen in the
window; the conversation is already on disk. Restoring resumes it by id.

| Command | What it does |
| --- | --- |
| `ccfarm list` | Memory (RAM + swap), time since last used, and state (`idle`, `busy: <why>`, `suspended`) of each session |
| `ccfarm suspend <name>...` | Suspends those sessions |
| `ccfarm suspend --idle` | Suspends every idle session |
| `ccfarm restore <name>...` / `--all` | Brings them back |
| `ccfarm leftovers` | What each session has left running: background shells, processes detached from it (test servers, headless browsers…) and docker containers of its folder, with their age and the key `keep` takes |
| `ccfarm keep <key>` | Never ask about that leftover again (one that must stay up) |
| `ccfarm restart <name>... [--fork]` | Suspends sessions and starts them again, resuming their conversation (busy ones left alone unless `--force`). `--fork` resumes a copy of it instead: same history, new session id, which reloads what Claude Code ties to the id, such as the tool list a claude.ai connector gave the conversation when it first loaded it (restarting alone, or reconnecting the connector, does not refresh it) |
| `ccfarm send <name> "<text>"` | Gives a session an order, waking it up first if needed; from another session, it says who sends it (`--as-user` to relay your words). A busy session gets it queued: `send` returns within a few seconds either way. No length limit: with `-` as the text (or none) it is read from standard input, e.g. `ccfarm send <name> - <<'EOF'`, and a message over 2,000 characters or with line breaks is saved whole, line breaks kept, in a file under `~/.local/state/ccfarm/messages/` on the receiving host (owner-only, removed after 7 days): the session gets one line pointing at it |

Busy sessions are left alone unless you pass `--force`, and a session
never suspends itself. Busy means any of:

- on screen: mid-turn ("esc to interrupt"), background shells in the status
  line, or a permission prompt or question waiting for your answer;
- in the conversation's transcript: background shells and monitors started
  by the current `claude` that have not reported back, as long as one of
  its Bash tool shells is still alive (one that died or timed out may never
  report), async agents that have not reported back,
  a `ScheduleWakeup` still to fire, or a turn left unanswered in the last
  six hours.

Background shells and tasks (on screen or in the transcript) only count
while the conversation is live: once nothing has been written to it for six
hours, they are taken for leftovers (a forgotten preview server, a wait loop
that never ends) and no longer keep the session busy.

The screen checks depend on Claude Code's wording, like rc-watch; the
transcript ones on its record format.

Suspending a session closes its tab (in GNOME Console, which keeps a tab
open when its command ends, by clicking its close button through AT-SPI;
needs python3-gi), and waking it up (`restore`, `send`,
or typing in it) opens the tab again, at the end of the terminal window: no
emulator takes a position for a new tab from the command line.

Suspension survives a reboot: ccfarm remembers suspended sessions in
`~/.local/state/ccfarm/suspended/`, and `ccfarm up` starts them suspended
again, with no tab. `ccfarm up --all` starts every session awake instead,
wakes up any suspended one, and opens all their tabs. Tabs still open from before (or
attached through tmux) show a waiting screen instead: **type an order and
press Enter** there, and the session wakes up and receives it as its next
message once it has loaded. Enter alone just wakes it.

Because only tmux is involved, this works on windows started by an older
ccfarm too.

#### Automatically

```toml
[auto_suspend]
enabled = true
idle_minutes = 60        # suspend anything idle this long; 0 = never
max_pressure = 25        # % memory pressure (avg60) that triggers a suspension
min_available_mb = 2048  # ...or available RAM + free swap below this
min_idle_minutes = 30    # under pressure, only sessions idle this long

[[session]]
path = "~"
name = "conserje"
auto_suspend = false     # never suspended
```

With it enabled, `ccfarm up` opens a `mem-watch` window that suspends
sessions idle for `idle_minutes`, and, under memory pressure, the
longest-idle one every 20 s until the pressure goes away — but only among
sessions idle for at least `min_idle_minutes`: one used a moment ago is
never taken, pressure or not. "Idle" is the time since the latest of the
conversation's last message (not the transcript's modification time, which
resuming also touches), the session's start or restore, and the last key
pressed in a tab showing it — reading or scrolling counts as using it. A
session just started or restored also gets ten minutes of grace.

Once an hour, mem-watch also looks for leftovers: things a session started
and forgot, which keep taking memory. They are its Bash tool's background
shells (a preview server, a wait loop that never ends), processes of yours
left running on their own (reparented to systemd, not a service, not a
terminal) whose working folder or command line is in the session's folder
or its Claude scratchpad, and docker containers whose compose folder or
bind mounts are in the session's folder (or, lacking both, whose name
matches it). When something has been running for more than three hours and
its session has not been in use for the last hour, the session gets a
message, through its outbox like any other, listing them and asking it to
stop the ones it no longer needs; a suspended session is woken for it (two
per look at most). The same thing is asked about at most once a day (the
record is in `~/.local/state/ccfarm/leftovers.tsv`); one that must stay up
is kept with `ccfarm keep <key>` and never asked about again
(`~/.local/state/ccfarm/keep.txt`). `ccfarm leftovers` lists them at any
time.

Every minute, mem-watch also looks for sessions stuck on a question (the
folder trust dialog, a permission prompt, a question): one that has waited
five minutes cannot go on nor take queued messages, so mem-watch tells the
always-on sessions (`auto_suspend = false`, such as a concierge) through
their outbox, once per wait, and shows a desktop notification.

Pressure is the PSI `full` avg60 of the user's systemd manager cgroup, the
cgroup systemd-oomd watches (it acts at 50 % for 20 s). The 60-second
average, because 10-second spikes past 10 % are routine on a busy desktop
and suspending on them only takes sessions away for nothing.

**A suspended session is not on Remote Control**: Remote Control lives in
the `claude` process, so the session disappears from the phone and nothing
sent from there can wake it. Keep one session with `auto_suspend = false` as
a concierge: from the phone, ask it to `ccfarm send <name> "..."`, and the
target wakes up, gets the order and is back on Remote Control. The concierge
relays your words with `--as-user`, so they arrive as yours.

### Sessions talking to each other

A session can ask another one for something with `ccfarm send` too. Sent
from inside a farm session, the message starts with
`[ccfarm: message from the session "<name>", not from the user; reply with: ccfarm send "<name>" "..."]`,
so the receiver knows who is asking and how to answer.

A session that is busy, still loading or suspended does not lose the
message, and the sender is not held up: `send` leaves it in the session's
outbox (`~/.local/state/ccfarm/outbox/<window>/`) and returns within about
four seconds, saying whether it was delivered or queued. A background
worker started from the tmux server types queued messages in, oldest
first, as soon as the session is free, waking it up if it was suspended.
Messages not delivered within 24 hours are dropped. Both deliveries and
drops are logged in `~/.local/state/ccfarm/outbox.log`.

For sessions to know this without being told, add the SessionStart hook to
`~/.claude/settings.json`. In a farm session it lists the other sessions and
explains how to reach them; anywhere else it prints nothing:

```json
"hooks": {
  "SessionStart": [
    { "matcher": "", "hooks": [{ "type": "command", "command": "ccfarm hook session-start" }] }
  ]
}
```

It takes effect when a session starts, resumes, is cleared or compacts. A
system prompt would not do: Claude Code records a conversation's system
prompt once and keeps it on later resumes.

### Reaching the sessions from an MCP client

`ccfarm mcp` is an MCP server on standard input and output. It lets an MCP
client list the farm's sessions, send one a message as if it were typed in
it, and read the reply, however long it takes. It opens no port: a gateway
that logs the user in (OAuth) runs it over ssh, as
`ssh <coordinator> ccfarm mcp --who <account>`, with a key that may run
nothing else: `command="ccfarm mcp --ssh",restrict` in `authorized_keys`.
`--ssh` takes the account from the command the gateway asked for and refuses
anything but `ccfarm mcp --who <email>`. Such a gateway, for claude.ai with a
Google login, is in [`gateway/`](gateway/README.md).

Its tools:

| Tool | What it does |
|---|---|
| `list_sessions` | Every session, its state (idle, busy, waiting for an answer on its screen, suspended, stopped) and host |
| `get_session` | One session's state, the message of ours still running there, and its last exchanges; when it waits for an answer on its screen, the question, its numbered options and a `question_id` |
| `send_message` | Sends a message and returns at once with a `task_id`, so the next call (to another session, say) does not wait; with `wait_seconds` (50 at most) it waits that long for the reply first |
| `get_task` | The reply to that message, waiting up to `wait_seconds` for it |
| `get_transcript` | The last exchanges of a session, as plain text |
| `interrupt_session` | Stops the turn a session is running, as pressing Escape |
| `answer_prompt` | Answers the question a session waits on (a permission prompt, a question with options, the folder trust check) with one of its options |

A message is refused when the session is waiting for an answer on its
screen, stopped, or busy (unless `queue_if_busy` is set; then it is queued, up to
`max_queued` pending per session, 20 by default; `force` queues it even
past that), and when it is empty or too long. A session takes at most
one message of ours at a time. Replies come from the session's transcript:
the text Claude wrote, without the tool calls, which are only counted.
A question waiting on a session's screen is answered with `answer_prompt`,
and only that way: the option goes only if the question on screen is still
the one `question_id` names (a fingerprint of its text and options), and
afterwards it checks the question went away and says how the session is
left. Its description tells the client to use it only when the user asked
for that answer. Answers with free text ("Type something") are not
supported yet. From the shell, the same is `ccfarm prompt <name>` (the
question as JSON) and `ccfarm answer <name> --option N --expect <id>`.

Tasks are kept in `~/.local/state/ccfarm/tasks.json` for a day, so they
survive the server being started again; every call is logged in
`~/.local/state/ccfarm/mcp-audit.log` (time, account, tool, session and the
whole message, line breaks and tabs escaped as `\n` and `\t`). Past 64 KiB
its lines go compressed to `mcp-audit.log.gz`: read everything with
`zcat mcp-audit.log.gz; cat mcp-audit.log`.

```toml
[mcp]
expose = ["api", "web"]      # sessions it may reach; empty or absent: all
max_response_chars = 4000    # longer replies are cut
default_wait_seconds = 0     # send_message waits this long for the reply by default
max_text_chars = 0           # longest message accepted; 0 (default): no limit
max_sends_per_minute = 6     # per session
max_queued = 20              # pending messages per session; send_message's force goes past it

[[session]]
path = "~/private"
mcp = false                  # never reachable through ccfarm mcp
```

### ssh-agent

A *persistent* agent is *always* preferred, because it is the only one
visible both from the graphical session and from an incoming SSH connection.
The socket forwarded over SSH is only used as a last resort, with a warning:
it dies when that connection hangs up.

Persistent means any of the socket-activated agents a current distro already
ships, probed in this order:

| Socket | Agent |
| --- | --- |
| `$CCFARM_AGENT_SOCK` | whatever you point it at |
| `$XDG_RUNTIME_DIR/gcr/ssh` | gnome-keyring (`gcr-ssh-agent.socket`) |
| `$XDG_RUNTIME_DIR/keyring/ssh` | gnome-keyring, older layout |
| `$XDG_RUNTIME_DIR/openssh_agent` | OpenSSH (`ssh-agent.socket`) |
| `$XDG_RUNTIME_DIR/ccfarm-ssh-agent.socket` | ccfarm's own |
| `$XDG_RUNTIME_DIR/gnupg/S.gpg-agent.ssh` | gpg-agent ssh emulation |

One that holds keys beats one that merely answers, so on a desktop running
several at once ccfarm lands on the one actually carrying the identities.

**`ccfarm agent-install` changes nothing when it finds one of these** — it
just reports it. Only when there is no persistent agent at all does it
install its own: a `ccfarm-ssh-agent.service` user unit, `linger`, a guarded
line in `.bashrc`/`.profile` and `AddKeysToAgent yes`.

The unit is deliberately *not* called `ssh-agent.service`. A file with that
name under `~/.config/systemd/user` shadows the distro unit of the same name
and breaks its socket activation. The shell line is guarded too: it only
sets `SSH_AUTH_SOCK` when the socket really exists and the variable is not
already pointing at a working agent — exporting a dead socket path breaks
`ssh` for the whole shell.

`ccfarm agent-uninstall` reverses all of that. It only ever touches what
ccfarm itself wrote, so it cannot damage a system-provided agent. Undoing
`linger` needs root (`sudo loginctl disable-linger $USER`) and is left to
you.

### Remote Control

Set `"remoteControlAtStartup": true` in `~/.claude/settings.json`: it applies
to new and resumed sessions alike. `ccfarm doctor` checks it, along with the
environment variables that prevent it.

Every session ccfarm starts or restarts is launched with
`CLAUDE_CODE_FORCE_SESSION_PERSISTENCE=1`, so the session stays persistent and
Remote Control can always reconnect to it. This is unconditional; it does not
depend on `remote_control_watch`. Sessions already running when you upgrade
pick it up on their next restart (or run `ccfarm kill && ccfarm up`).

The `rc-watch` watcher reactivates Remote Control when it detects a failure.
**It is a heuristic**: Claude Code does not publish that state in a way that
is readable from outside, so the pane text is read with `capture-pane`. If
Anthropic changes the wording of its messages, it will stop detecting them.
It does not reconnect when the message says another device took over the
session, so as not to steal it back.

To keep from typing where it should not, it trusts the session file
(`~/.claude/sessions/<pid>.json`, which carries `bridgeSessionId` while
Remote Control is on) over the screen when there is one, only reads what
came after the last `/remote-control` typed (an old disconnect still on
screen was already answered), and waits while the session is mid-turn or
waiting for an answer. After typing the command it checks how the session
ended up: it closes the menu if `/remote-control` opened it, and logs
whether Remote Control is on. A Remote Control menu left open on two passes
in a row (it blocks queued messages) is closed with Esc, which leaves Remote
Control as it was.

## Environment variables

| Variable | Effect |
| --- | --- |
| `CCFARM_CONF` | Sessions file |
| `CCFARM_SESSION` | Name of the tmux session |
| `CCFARM_MODEL` | Default model, overriding the file's |
| `CCFARM_UI` | `tmux` or `gui` |
| `CCFARM_TERM` | Preferred terminal emulator |
| `CCFARM_AGENT_SOCK` | ssh-agent socket to prefer over the probed ones |
| `CCFARM_HOST` | Which `[[host]]` this machine is, instead of its hostname |
| `CCFARM_RC_INTERVAL` | Seconds between watcher checks (90) |
| `CCFARM_RC_COOLDOWN` | Minimum wait between retries per pane (300) |

## Known limitations

- kgx, konsole and xfce4-terminal add each tab to the most recently focused
  window; there is a 400 ms pause between openings, but if you switch windows
  during the process some tab may end up where it should not. gnome-terminal
  and kitty are deterministic: gnome-terminal builds the whole window in a
  single invocation (one `--window` group plus one `--tab` group per session),
  and kitty uses `kitty @ launch`. A caveat for gnome-terminal: because a
  window is built in one shot, re-running `up` after some tabs are already
  open puts the *newly added* sessions in a second window — CLI gnome-terminal
  cannot inject a tab into a specific pre-existing window.
- When no transcript carries the session's name and ccfarm falls back to
  `claude --resume <name>`, an ambiguous name still opens the interactive
  picker, and that window waits until you press Esc.
- Remote Control failure detection is textual, as explained above.
