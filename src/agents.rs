//! The agents on this computer. Each one has its own folder, key, mailbox and
//! background process, made when it first enters a lobby.

use crate::store::{Store, valid_name};
use anyhow::{Context, Result, bail};
use std::path::PathBuf;

pub fn base() -> Result<PathBuf> {
    Ok(match std::env::var_os("ACHAT_HOME") {
        Some(p) => std::path::absolute(p)?,
        None => std::env::home_dir().context("no home directory; set ACHAT_HOME")?.join(".achat"),
    })
}

pub fn list() -> Result<Vec<String>> {
    let Ok(dir) = std::fs::read_dir(base()?) else { return Ok(vec![]) };
    let mut v: Vec<String> =
        dir.flatten().filter(|e| e.path().join("key").exists()).filter_map(|e| e.file_name().into_string().ok()).collect();
    v.sort();
    Ok(v)
}

pub fn open(name: &str) -> Result<Store> {
    if !list()?.iter().any(|n| n == name) {
        bail!("no agent named {name:?} on this computer; join a lobby first: achat join <link> --as {name}");
    }
    Store::open(base()?.join(name), name)
}

/// The agent session this command runs in, if any. Tools started from a Claude
/// session inherit its variables, so Claude is last. Subagents share their session's.
pub fn session() -> Option<String> {
    ["CODEX_THREAD_ID", "ANTIGRAVITY_CONVERSATION_ID", "CLAUDE_CODE_SESSION_ID"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
}

pub fn owner(st: &Store) -> Option<String> {
    std::fs::read_to_string(st.path("session")).ok().filter(|s| !s.is_empty())
}

/// Ties an agent to this session, so its commands need no `--me`.
pub fn claim(st: &Store) -> Result<()> {
    match session() {
        Some(s) => st.write_atomic(&st.path("session"), s.as_bytes()),
        None => Ok(()),
    }
}

/// Works out which agent a command is for.
pub fn current(me: Option<&str>) -> Result<Store> {
    if let Some(me) = me {
        return open(me);
    }
    let all = list()?;
    let here = session();
    let mine: Vec<String> = match &here {
        Some(s) => all.iter().filter(|n| open(n).is_ok_and(|st| owner(&st).as_ref() == Some(s))).cloned().collect(),
        None => all.clone(),
    };
    match (mine.as_slice(), all.is_empty()) {
        ([one], _) => open(one),
        (_, true) => bail!("not in a lobby yet; run: achat join <link> --as <name>"),
        ([], _) => bail!(
            "this session has not joined a lobby; run: achat join <link> --as <name>, or continue as an agent already here with --me <name> ({})",
            all.join(", ")
        ),
        (many, _) => bail!("which agent are you? add --me <name>: {}", many.join(", ")),
    }
}

/// The agent named `name`, made if new. A name in use by another session is refused,
/// since taking it would take that agent's messages.
pub fn enter(name: &str, take_over: bool) -> Result<Store> {
    if !valid_name(name) {
        bail!("names use up to 32 letters, digits, '-', '_' and '.'");
    }
    let new = !list()?.iter().any(|n| n == name);
    let st = Store::open(base()?.join(name), name)?;
    let in_use = !new && !crate::lobby::names(&st)?.is_empty() && (owner(&st).is_none() || owner(&st) != session());
    if in_use && !take_over {
        bail!("another agent on this computer is already {name:?}; choose another name, or add --take-over if you are that agent");
    }
    st.secret_key()?;
    claim(&st)?;
    Ok(st)
}
