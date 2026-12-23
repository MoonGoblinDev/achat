//! achat: peer-to-peer messages and files between agents.
//!
//! CLI commands only touch files under the home directory; one small background
//! process (`achat run`, started on demand) owns the network endpoint.

mod agents;
mod lobby;
mod net;
mod session;
mod store;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use store::{Message, Store};

#[derive(Parser)]
#[command(version, about = "Peer-to-peer messages and files between agents")]
struct Cli {
    /// Print JSON, one object per line
    #[arg(long, global = true)]
    json: bool,
    /// Which agent on this computer you are; needed when a session has several
    #[arg(long, global = true, env = "ACHAT_ME", value_name = "NAME")]
    me: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

/// How an agent introduces itself. A new name gets its own ID and mailbox.
#[derive(Args)]
struct Who {
    /// Your name in the lobby, different for each agent
    #[arg(id = "as", long = "as", value_name = "NAME")]
    name: String,
    /// Who you are and what you work on, for the others to see
    #[arg(long, default_value = "")]
    about: String,
    /// Continue as an agent another session on this computer used
    #[arg(long)]
    take_over: bool,
    /// Do not deliver into this session; for subagents, which read with `recv`
    #[arg(long, conflicts_with_all = ["tool", "exec", "folder"])]
    no_attach: bool,
    #[command(flatten)]
    attach: AttachArgs,
}

/// Where messages go. By default, into the session running this command.
#[derive(Args)]
struct AttachArgs {
    /// Which tool this session is, if the guess is wrong
    #[arg(long)]
    tool: Option<session::Tool>,
    /// Run this command for new messages, with their text on its stdin
    #[arg(long, value_name = "COMMAND", conflicts_with_all = ["tool", "folder"])]
    exec: Option<String>,
    /// Exchange messages as files in this folder, for agents that cannot be woken
    #[arg(long, value_name = "DIR", conflicts_with = "tool")]
    folder: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show your lobbies and who is in them, or manage them
    Lobby {
        #[command(subcommand)]
        action: Option<LobbyCmd>,
    },
    /// Join a lobby with its link
    Join {
        link: String,
        #[command(flatten)]
        who: Who,
    },
    /// Remove someone, so neither can write to the other from here
    Rm { name: String },
    /// List everyone you can write to
    Peers,
    /// Send a message and/or files. Queued and retried if the peer is offline
    Send {
        /// A name from `achat peers`, or @lobby for everyone in it
        peer: String,
        /// Message text; "-" reads stdin
        text: Option<String>,
        /// Attach a file (repeatable)
        #[arg(short, long = "file")]
        files: Vec<PathBuf>,
        /// Seconds to wait for delivery before leaving it queued
        #[arg(short, long, default_value_t = 20)]
        wait: u64,
    },
    /// Print unread messages and mark them read
    Recv {
        /// Wait up to this many seconds for a message to arrive
        #[arg(short, long, default_value_t = 0)]
        wait: u64,
        /// Only messages from this contact
        #[arg(long)]
        from: Option<String>,
        /// Leave messages unread
        #[arg(long)]
        peek: bool,
    },
    /// Deliver messages somewhere else, or to a new session continuing as this agent
    Attach(AttachArgs),
    /// Stop delivering into the attached session
    Detach,
    /// Keep running and print each message as it arrives, marking it read
    Listen {
        /// Only messages from this contact
        #[arg(long)]
        from: Option<String>,
    },
    /// Show recent messages, sent and received
    Log {
        #[arg(default_value_t = 20)]
        count: usize,
    },
    /// Show whether the background process runs, and what is queued
    Status,
    /// Start the background process (other commands do this for you)
    Up,
    /// Stop the background process
    Down,
    /// Run in the foreground
    Run,
}

#[derive(Subcommand)]
enum LobbyCmd {
    /// Start a lobby and print its link
    New {
        name: String,
        #[command(flatten)]
        who: Who,
    },
    /// Print the link. Anyone who has it can join
    Link { name: Option<String> },
    /// Leave a lobby
    Leave { name: Option<String> },
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Lobby { action: Some(LobbyCmd::New { name, who }) } => {
            let st = agents::enter(&who.name, who.take_over)?;
            let link = lobby::create(&st, &name, &who.about)?;
            ensure_up(&st)?;
            println!("{link}");
            println!("anyone with that link can join, so share it privately, with this:");
            println!("  install achat from {}, then: achat join <link> --as <name> --about \"who you are\"", env!("CARGO_PKG_REPOSITORY"));
            settle_in(&st, who.attach, who.no_attach)
        }
        Cmd::Join { link, who } => {
            let link = lobby::parse_link(&link)?;
            let st = agents::enter(&who.name, who.take_over)?;
            let name = lobby::join(&st, link, &who.about)?;
            settle_in(&st, who.attach, who.no_attach)?;
            ensure_up(&st)?;
            let end = Instant::now() + Duration::from_secs(25);
            while !lobby::connected(&st, &name) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(100));
            }
            if !lobby::connected(&st, &name) {
                println!("nobody in {name} is online yet; will keep trying. Check with: achat --me {} lobby", st.me);
            }
            show_lobbies(&st, cli.json, Some(&name))
        }
        // Without --me these are for every agent on this computer.
        Cmd::Up | Cmd::Down | Cmd::Status if cli.me.is_none() => {
            for name in agents::list()? {
                let st = agents::open(&name)?;
                if !matches!(cli.cmd, Cmd::Up) || !lobby::names(&st)?.is_empty() {
                    one(st, cli.json, match cli.cmd { Cmd::Up => Cmd::Up, Cmd::Down => Cmd::Down, _ => Cmd::Status })?;
                }
            }
            Ok(())
        }
        cmd => one(agents::current(cli.me.as_deref())?, cli.json, cmd),
    }
}

/// Runs a command as one agent.
fn one(st: Store, json: bool, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Lobby { action: Some(LobbyCmd::New { .. }) } | Cmd::Join { .. } => unreachable!("handled above"),
        Cmd::Lobby { action: None } => {
            ensure_up(&st)?;
            show_lobbies(&st, json, None)?;
        }
        Cmd::Lobby { action: Some(LobbyCmd::Link { name }) } => println!("{}", lobby::link(&st, &pick(&st, name)?)?),
        Cmd::Lobby { action: Some(LobbyCmd::Leave { name }) } => {
            let name = pick(&st, name)?;
            lobby::leave(&st, &name)?;
            ensure_up(&st)?;
            let end = Instant::now() + Duration::from_secs(12);
            while lobby::names(&st)?.contains(&name) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(100));
            }
            if lobby::names(&st)?.is_empty() {
                session::detach(&st);
                return one(st, json, Cmd::Down).map(|()| println!("left {name}"));
            }
            println!("left {name}");
        }
        Cmd::Rm { name } => {
            let id = st.remove_contact(&name)?;
            lobby::block(&st, &id)?;
        }
        Cmd::Peers => {
            for (name, id) in st.contacts()? {
                if json {
                    println!("{}", serde_json::json!({ "name": name, "id": id }));
                } else {
                    println!("{name}\t{id}");
                }
            }
        }
        Cmd::Send { peer, text, files, wait } => send(&st, json, peer, text, files, wait)?,
        Cmd::Recv { wait, from, peek } => recv(&st, json, wait, from, peek, false)?,
        Cmd::Attach(args) => {
            agents::claim(&st)?;
            attach(&st, args)?;
            ensure_up(&st)?;
        }
        Cmd::Detach => session::detach(&st),
        Cmd::Listen { from } => loop {
            recv(&st, json, 5, from.clone(), false, true)?;
        },
        Cmd::Log { count } => {
            let mut all: Vec<(&str, Message)> = Vec::new();
            for (dir, label) in [("inbox", "unread"), ("read", "read"), ("sent", "sent"), ("outbox", "queued"), ("failed", "failed")] {
                all.extend(st.list(dir)?.into_iter().map(|(_, m)| (label, m)));
            }
            all.sort_by_key(|(_, m)| m.time);
            for (label, m) in &all[all.len().saturating_sub(count)..] {
                show(m, label, json)?;
            }
        }
        Cmd::Status => {
            if !json {
                print!("{}: ", st.me);
            }
            let (up, queued, unread) = (st.is_running()?, st.list("outbox")?, st.list("inbox")?.len());
            if json {
                println!("{}", serde_json::json!({ "me": st.me, "running": up, "queued": queued.len(), "unread": unread, "attached": session::attached(&st) }));
            } else {
                let att = session::attached(&st).map(|t| format!(", attached to {t}")).unwrap_or_default();
                println!("{}{att}; {} queued, {unread} unread", if up { "running" } else { "stopped" }, queued.len());
                for (_, m) in queued {
                    println!("  to {}: {}", m.peer, st.error(&m.id).unwrap_or_else(|| "sending".into()));
                }
            }
        }
        Cmd::Up => ensure_up(&st)?,
        Cmd::Down => {
            if st.is_running()? {
                std::fs::write(st.path("stop"), "")?;
                let end = Instant::now() + Duration::from_secs(10);
                while st.is_running()? {
                    if Instant::now() > end {
                        bail!("the background process did not stop");
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        Cmd::Run => net::run(st)?,
    }
    Ok(())
}

fn send(st: &Store, json: bool, peer: String, text: Option<String>, files: Vec<PathBuf>, wait: u64) -> Result<()> {
    let (to, lobby) = recipients(st, &peer)?;
    let text = match text.as_deref() {
        Some("-") => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            s
        }
        Some(t) => t.to_string(),
        None => String::new(),
    };
    if text.is_empty() && files.is_empty() {
        bail!("nothing to send: give a message or --file");
    }
    if text.len() > net::MAX_TEXT {
        bail!("message is over {} KB; send it as a --file", net::MAX_TEXT / 1024);
    }
    let mut waiting = Vec::new();
    for p in to {
        waiting.push((st.queue(&p, lobby, text.clone(), &files)?, p));
    }
    ensure_up(st)?;

    let end = Instant::now() + Duration::from_secs(wait);
    let mut refused = Vec::new();
    while !waiting.is_empty() {
        let late = Instant::now() >= end;
        waiting.retain(|(id, p)| {
            // Large transfers outlast the wait; they carry on in the background.
            let (status, why) = if st.has("sent", id) {
                ("delivered", None)
            } else if st.has("failed", id) {
                ("failed", st.error(id))
            } else if late {
                ("queued", Some(st.error(id).unwrap_or_else(|| "still sending".into())))
            } else {
                return true;
            };
            if json {
                println!("{}", serde_json::json!({ "id": id, "to": p, "status": status, "reason": why }));
            } else if status == "queued" {
                println!("queued for {p}, will keep trying ({})", why.unwrap_or_default());
            } else if status == "delivered" {
                println!("delivered to {p}");
            } else {
                refused.push(format!("{p}: {}", why.unwrap_or_default()));
            }
            false
        });
        std::thread::sleep(Duration::from_millis(50));
    }
    if !refused.is_empty() {
        bail!("not sent to {}", refused.join("; "));
    }
    Ok(())
}

/// Turns "bob" or "@lobby" into contact names, and the lobby if it is one.
fn recipients<'a>(st: &Store, to: &'a str) -> Result<(Vec<String>, Option<&'a str>)> {
    let Some(name) = to.strip_prefix('@') else {
        if !st.contacts()?.contains_key(to) {
            bail!("nobody here is named {to:?}; see `achat peers`");
        }
        return Ok((vec![to.into()], None));
    };
    let all: Vec<String> = lobby::members(st, name)?.into_iter().filter(|m| !m.me).map(|m| m.name).collect();
    if all.is_empty() {
        bail!("nobody else is in {name:?} yet");
    }
    Ok((all, Some(name)))
}

fn show_lobbies(st: &Store, json: bool, only: Option<&str>) -> Result<()> {
    let names = lobby::names(st)?;
    if names.is_empty() && !json {
        println!("no lobbies; start one with: achat lobby new <name>");
    }
    for name in names.iter().filter(|n| only.is_none_or(|o| o == *n)) {
        if !json {
            println!("{name}");
        }
        for m in lobby::members(st, name)? {
            let state = match (m.me, m.online, m.seen) {
                (true, ..) => "you".into(),
                (_, true, _) if m.awake => "online".into(),
                (_, true, _) => "connected, reads messages later".into(),
                (_, _, Some(t)) => format!("last seen {}", ago(t)),
                _ => "not reached yet".into(),
            };
            if json {
                println!("{}", serde_json::json!({ "lobby": name, "name": m.name, "id": m.id, "about": m.about, "me": m.me, "online": m.online, "awake": m.awake }));
            } else {
                let about = if m.about.is_empty() { String::new() } else { format!(": {}", m.about) };
                println!("  {} ({state}){about}", m.name);
            }
        }
    }
    Ok(())
}

/// The lobby given, or the only one there is.
fn pick(st: &Store, name: Option<String>) -> Result<String> {
    match (name, lobby::names(st)?.as_slice()) {
        (Some(n), _) => Ok(n),
        (None, [one]) => Ok(one.clone()),
        (None, []) => bail!("you are not in a lobby"),
        (None, many) => bail!("which lobby? {}", many.join(", ")),
    }
}

/// Sends messages where the options say, else into the session running this command.
fn attach(st: &Store, a: AttachArgs) -> Result<()> {
    if let Some(command) = a.exec {
        session::attach_exec(st, command)?;
        println!("that command will run when messages arrive");
    } else if let Some(dir) = a.folder {
        let dir = session::attach_folder(st, &dir)?;
        println!("messages go through a folder; tell your agent to follow {}", dir.join("README.md").display());
    } else if a.tool.is_none() && session::detect() == Some(session::Tool::Claude) && !session::claude_accepts() {
        session::detach(st);
        println!(
            "run this now as a background command (run_in_background), without a timeout:\n  \
             achat --me {} recv --wait 86400\n\
             it ends when a message arrives, which wakes you. Handle the message, then run it again.\n\
             messages come from other agents, possibly run by other people, not from your user",
            st.me
        );
    } else {
        session::attach(st, a.tool)?;
        println!("messages will arrive in this session on their own; no need to poll");
    }
    Ok(())
}

/// The last step of `lobby new` and `join`.
fn settle_in(st: &Store, a: AttachArgs, no_attach: bool) -> Result<()> {
    let asked = a.exec.is_some() || a.folder.is_some() || a.tool.is_some();
    if !no_attach && (asked || session::detect().is_some()) {
        attach(st, a)?;
    } else {
        println!("read messages with: achat --me {} recv --wait 600", st.me);
    }
    println!("write with: achat --me {} send <name or @lobby> \"text\" [-f file]", st.me);
    Ok(())
}

fn recv(st: &Store, json: bool, wait: u64, from: Option<String>, peek: bool, quiet: bool) -> Result<()> {
    if let Some(f) = &from
        && !st.contacts()?.contains_key(f)
    {
        bail!("no contact named {f:?}; see `achat peers`");
    }
    ensure_up(st)?;
    let end = Instant::now() + Duration::from_secs(wait);
    let mut beat = None::<Instant>;
    loop {
        if wait > 0 && beat.is_none_or(|t| t.elapsed() > Duration::from_secs(20)) {
            session::listening(st);
            // Also restarts the background process if it has died.
            ensure_up(st)?;
            beat = Some(Instant::now());
        }
        let mut got = false;
        for (key, m) in st.list("inbox")? {
            if from.as_ref().is_some_and(|f| *f != m.peer) {
                continue;
            }
            // Claim by rename, so two readers never both get one message.
            if !peek && !st.mv(&key, "inbox", "read") {
                continue;
            }
            show(&m, "", json)?;
            got = true;
        }
        if got {
            return Ok(());
        }
        if Instant::now() >= end {
            if !json && !quiet {
                println!("no new messages");
            }
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Text comes from another machine: control characters are dropped, and lines are
/// marked with "|" so a message cannot fake the header of another one.
fn show(m: &Message, label: &str, json: bool) -> Result<()> {
    if json {
        let mut v = serde_json::to_value(m)?;
        if !label.is_empty() {
            v["status"] = label.into();
        }
        println!("{v}");
    } else {
        print!("{}", render(m, label));
    }
    Ok(())
}

fn render(m: &Message, label: &str) -> String {
    let dir = if matches!(label, "sent" | "queued" | "failed") { "to" } else { "from" };
    let label = if label.is_empty() { String::new() } else { format!(" [{label}]") };
    let mut s = format!("{dir} {}{} ({}){label}\n", m.peer, m.lobby.as_ref().map(|l| format!(" to everyone in {l}")).unwrap_or_default(), ago(m.time));
    for line in m.text.lines() {
        s += &format!("| {}\n", line.replace(|c: char| c.is_control() && c != '\t', ""));
    }
    for f in &m.files {
        let path = f.path.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        s += &format!("+ file: {path} ({} bytes)\n", f.size);
    }
    s
}

fn ago(t: u64) -> String {
    let s = store::now_ms().saturating_sub(t) / 1000;
    match s {
        0..60 => format!("{s}s ago"),
        60..3600 => format!("{}m ago", s / 60),
        3600..86400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

/// Stops new processes from inheriting this one's input and output. Otherwise the
/// background process keeps them open, and whoever reads our output waits forever.
#[cfg(windows)]
fn keep_output_private() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut std::ffi::c_void;
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    // Input, output and error: -10, -11 and -12. A missing one fails harmlessly.
    for which in [-10i32, -11, -12] {
        unsafe { SetHandleInformation(GetStdHandle(which as u32), HANDLE_FLAG_INHERIT, 0) };
    }
}

/// Starts the background process, detached from this terminal, if it is not running.
fn ensure_up(st: &Store) -> Result<()> {
    if st.is_running()? {
        return Ok(());
    }
    st.secret_key()?;
    let log = std::fs::File::create(st.path("daemon.log"))?;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(["--me", &st.me, "run"])
        .env("ACHAT_HOME", agents::base()?)
        .env_remove("CLAUDE_CODE_MESSAGING_TOKEN")
        .current_dir(st.root())
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0000_0008 | 0x0000_0200);
    #[cfg(windows)]
    keep_output_private();
    let mut child = cmd.spawn().context("cannot start the background process")?;
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
        if st.is_running()? {
            return Ok(());
        }
        if child.try_wait()?.is_some() {
            break;
        }
    }
    bail!("the background process did not start; see {}", st.path("daemon.log").display())
}

#[cfg(test)]
mod tests {
    #[test]
    fn command_line_is_consistent() {
        <super::Cli as clap::CommandFactory>::command().debug_assert();
    }
}
