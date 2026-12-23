//! Lobbies: anyone holding the link joins, and members appear in each other's
//! contacts. There is no host. Every member keeps the whole list and swaps it with
//! the others, so any member who is online can let a new one in.
//!
//! Each entry is signed by the member it is about: nobody can rename, remove or
//! invent another member.

use crate::store::{Store, now_ms, valid_name};
use anyhow::{Context, Result, anyhow, bail};
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::time::timeout;

pub const ALPN: &[u8] = b"achat-lobby/1";
const MAX_SYNC: usize = 512 * 1024;
const MAX_MEMBERS: usize = 500;
const EVERY: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(5);
const WAIT: Duration = Duration::from_secs(15);
/// Two missed rounds and some slack.
const ONLINE_MS: u64 = 150_000;

#[derive(Serialize, Deserialize, Clone)]
struct Record {
    id: String,
    name: String,
    /// Who it says it is.
    #[serde(default)]
    about: String,
    /// When its member joined or left, by their clock. The newest entry wins.
    at: u64,
    left: bool,
    sig: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Lobby {
    secret: String,
    members: BTreeMap<String, Record>,
    /// Members from the link, to ask until one answers.
    #[serde(default)]
    via: Vec<String>,
    /// Last contact with each member, by our clock.
    #[serde(default)]
    seen: BTreeMap<String, u64>,
    #[serde(default)]
    awake: BTreeSet<String>,
    /// Contacts this lobby added, to remove again.
    #[serde(default)]
    added: BTreeSet<String>,
    /// Members removed here with `achat rm`.
    #[serde(default)]
    blocked: BTreeSet<String>,
    #[serde(default)]
    leaving: bool,
}

#[derive(Serialize, Deserialize)]
struct Sync {
    #[serde(default)]
    secret: String,
    members: Vec<Record>,
    /// Whether messages reach the sender's agent right away.
    #[serde(default)]
    awake: bool,
}

pub struct Member {
    pub name: String,
    pub about: String,
    pub awake: bool,
    pub id: String,
    pub me: bool,
    pub online: bool,
    pub seen: Option<u64>,
}

fn signed_text(secret: &str, name: &str, about: &str, at: u64, left: bool) -> String {
    format!("achat lobby\n{secret}\n{name}\n{about}\n{at}\n{left}")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn valid_about(s: &str) -> bool {
    s.len() <= 300 && !s.chars().any(char::is_control)
}

impl Record {
    fn new(key: &SecretKey, secret: &str, name: &str, about: &str, left: bool) -> Self {
        let at = now_ms();
        let sig = hex(&key.sign(signed_text(secret, name, about, at, left).as_bytes()).to_bytes());
        Self { id: key.public().to_string(), name: name.into(), about: about.into(), at, left, sig }
    }

    fn valid(&self, secret: &str) -> bool {
        let sig: Option<Vec<u8>> = (0..64)
            .map(|i| self.sig.get(i * 2..i * 2 + 2).and_then(|h| u8::from_str_radix(h, 16).ok()))
            .collect();
        let (Some(sig), Ok(id)) = (sig.and_then(|s| <[u8; 64]>::try_from(s).ok()), self.id.parse::<EndpointId>()) else {
            return false;
        };
        self.id == id.to_string()
            && valid_name(&self.name)
            && valid_about(&self.about)
            && id.verify(signed_text(secret, &self.name, &self.about, self.at, self.left).as_bytes(), &Signature::from_bytes(&sig)).is_ok()
    }
}

impl Lobby {
    fn merge(&mut self, records: Vec<Record>, me: &str) {
        for r in records.into_iter().take(MAX_MEMBERS) {
            let newer = match self.members.get(&r.id) {
                Some(old) => r.at > old.at,
                None => self.members.len() < MAX_MEMBERS,
            };
            if newer && r.id != me && r.valid(&self.secret) {
                self.members.insert(r.id.clone(), r);
            }
        }
    }

    fn mark(&mut self, id: &str, awake: bool) {
        self.seen.insert(id.into(), now_ms());
        if awake {
            self.awake.insert(id.into());
        } else {
            self.awake.remove(id);
        }
    }

    fn active(&self, me: &str) -> Vec<String> {
        self.members.values().filter(|r| !r.left && r.id != me && !self.blocked.contains(&r.id)).map(|r| r.id.clone()).collect()
    }
}

// ---- on disk ----

fn save(st: &Store, name: &str, l: &Lobby) -> Result<()> {
    st.write_atomic(&st.path("lobbies").join(format!("{name}.json")), &serde_json::to_vec(l)?)
}

fn load(st: &Store, name: &str) -> Option<Lobby> {
    serde_json::from_slice(&fs::read(st.path("lobbies").join(format!("{name}.json"))).ok()?).ok()
}

pub fn names(st: &Store) -> Result<Vec<String>> {
    let mut v: Vec<String> = fs::read_dir(st.path("lobbies"))?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(String::from))
        .collect();
    v.sort();
    Ok(v)
}

/// Changes a lobby, then brings contacts in line with its members.
fn update(st: &Store, name: &str, f: impl FnOnce(&mut Lobby)) -> Result<()> {
    let _lock = st.edit_lock()?;
    let mut l = load(st, name).context("no such lobby")?;
    f(&mut l);
    let me = st.secret_key()?.public().to_string();
    let active: BTreeSet<String> = l.active(&me).into_iter().collect();
    settle_name(st, &mut l, &me)?;
    let mut contacts = st.contacts()?;
    let before = contacts.clone();
    let my_name = l.members.get(&me).map(|r| r.name.clone()).unwrap_or_default();
    // Follow members who changed their name.
    for id in &l.added {
        let Some(r) = l.members.get(id) else { continue };
        if !contacts.contains_key(&r.name) && r.name != my_name && contacts.values().any(|v| v == id) {
            contacts.retain(|_, v| v != id);
            contacts.insert(r.name.clone(), id.clone());
        }
    }
    for id in &active {
        if contacts.values().any(|v| v == id) {
            continue;
        }
        let base = &l.members[id].name;
        let mut local = base.clone();
        let mut n = 2;
        while contacts.contains_key(&local) || local == my_name {
            local = format!("{base}-{n}");
            n += 1;
        }
        contacts.insert(local, id.clone());
        l.added.insert(id.clone());
    }
    for id in l.added.clone() {
        if !active.contains(&id) {
            l.added.remove(&id);
            if !in_another(st, name, &id) {
                contacts.retain(|_, v| *v != id);
            }
        }
    }
    if contacts != before {
        st.save_contacts(&contacts)?;
    }
    save(st, name, &l)
}

/// Two members with one name: the later one becomes "name-2", so everybody uses the
/// same names.
fn settle_name(st: &Store, l: &mut Lobby, me: &str) -> Result<()> {
    let Some(mine) = l.members.get(me).cloned() else { return Ok(()) };
    let taken = |n: &str| {
        l.members.values().any(|r| {
            !r.left && r.id != me && r.name.eq_ignore_ascii_case(n) && (r.at, &r.id) < (mine.at, &mine.id)
        })
    };
    if !taken(&mine.name) {
        return Ok(());
    }
    let base = &mine.name[..mine.name.len().min(28)];
    let name = (2..).map(|n| format!("{base}-{n}")).find(|n| !taken(n)).unwrap_or_default();
    let r = Record::new(&st.secret_key()?, &l.secret, &name, &mine.about, false);
    l.members.insert(me.into(), r);
    Ok(())
}

fn in_another(st: &Store, name: &str, id: &str) -> bool {
    names(st).unwrap_or_default().iter().filter(|n| *n != name).filter_map(|n| load(st, n)).any(|l| {
        l.members.get(id).is_some_and(|r| !r.left) && !l.blocked.contains(id)
    })
}

/// Keeps a contact removed with `achat rm` from coming back.
pub fn block(st: &Store, id: &str) -> Result<()> {
    for name in names(st)? {
        if load(st, &name).is_some_and(|l| l.members.contains_key(id)) {
            update(st, &name, |l| {
                l.blocked.insert(id.into());
            })?;
        }
    }
    Ok(())
}

fn add(st: &Store, name: &str, secret: String, via: Vec<String>, about: &str) -> Result<()> {
    if !valid_name(name) {
        bail!("names use up to 32 letters, digits, '-', '_' and '.'");
    }
    if !valid_about(about) {
        bail!("--about must be one line of up to 300 bytes");
    }
    let key = st.secret_key()?;
    let _lock = st.edit_lock()?;
    if let Some(mut l) = load(st, name) {
        // Joining again: a new session continuing as this agent.
        if l.secret == secret {
            let id = key.public().to_string();
            if !about.is_empty() && l.members[&id].about != about {
                let r = Record::new(&key, &secret, &l.members[&id].name, about, false);
                l.members.insert(id, r);
                save(st, name, &l)?;
            }
            return Ok(());
        }
        bail!("you are already in a lobby named {name:?}");
    }
    let r = Record::new(&key, &secret, &st.me, about, false);
    let members = BTreeMap::from([(r.id.clone(), r)]);
    let (seen, awake, added, blocked) = Default::default();
    save(st, name, &Lobby { secret, members, via, seen, awake, added, blocked, leaving: false })
}

pub fn create(st: &Store, name: &str, about: &str) -> Result<String> {
    let secret = hex(&SecretKey::generate().to_bytes()[..16]);
    if load(st, name).is_some() {
        bail!("you are already in a lobby named {name:?}");
    }
    add(st, name, secret, vec![], about)?;
    link(st, name)
}

/// achat://<lobby>/<secret>/<id>[.<id>...]. Lists other recently seen members too, so
/// the link works while the one who shared it is offline.
pub fn link(st: &Store, name: &str) -> Result<String> {
    let l = load(st, name).with_context(|| format!("no lobby named {name:?}"))?;
    let me = st.secret_key()?.public();
    let mut others = l.active(&me.to_string());
    others.sort_by_key(|id| std::cmp::Reverse(l.seen.get(id).copied().unwrap_or(0)));
    let mut ids = vec![me.to_z32()];
    ids.extend(others.iter().take(2).filter_map(|id| Some(id.parse::<EndpointId>().ok()?.to_z32())));
    Ok(format!("achat://{name}/{}/{}", l.secret, ids.join(".")))
}

pub struct Link {
    name: String,
    secret: String,
    ids: Vec<EndpointId>,
}

pub fn parse_link(link: &str) -> Result<Link> {
    let bad = || anyhow!("that is not a complete achat lobby link");
    let parts: Vec<&str> = link.trim().strip_prefix("achat://").ok_or_else(bad)?.split('/').collect();
    let [name, secret, ids] = parts[..] else { return Err(bad()) };
    if secret.len() != 32 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad());
    }
    let ids = ids.split('.').take(8).map(|id| EndpointId::from_z32(id).map_err(|_| bad())).collect::<Result<_>>()?;
    Ok(Link { name: name.into(), secret: secret.into(), ids })
}

/// Returns the lobby's name.
pub fn join(st: &Store, link: Link, about: &str) -> Result<String> {
    let mine = st.secret_key()?.public();
    let via: Vec<String> = link.ids.iter().filter(|id| **id != mine).map(|id| id.to_string()).collect();
    if via.is_empty() && load(st, &link.name).is_none() {
        bail!("that link only leads back to you; ask another member for theirs");
    }
    add(st, &link.name, link.secret, via, about)?;
    Ok(link.name)
}

/// The background process tells the others, then deletes the lobby.
pub fn leave(st: &Store, name: &str) -> Result<()> {
    if load(st, name).is_none() {
        bail!("no lobby named {name:?}");
    }
    update(st, name, |l| l.leaving = true)
}

/// Whether we have reached anyone since joining.
pub fn connected(st: &Store, name: &str) -> bool {
    load(st, name).is_some_and(|l| !l.seen.is_empty())
}

pub fn members(st: &Store, name: &str) -> Result<Vec<Member>> {
    let l = load(st, name).with_context(|| format!("no lobby named {name:?}"))?;
    let me = st.secret_key()?.public().to_string();
    let contacts = st.contacts()?;
    let mut v = vec![Member {
        name: l.members[&me].name.clone(),
        about: l.members[&me].about.clone(),
        id: me.clone(),
        me: true,
        online: true,
        awake: crate::session::awake(st),
        seen: None,
    }];
    for id in l.active(&me) {
        // The name to use with `send`, which can differ from the one they chose.
        let Some((name, _)) = contacts.iter().find(|(_, v)| **v == id) else { continue };
        let seen = l.seen.get(&id).copied();
        let online = seen.is_some_and(|t| now_ms().saturating_sub(t) < ONLINE_MS);
        let (about, awake) = (l.members[&id].about.clone(), l.awake.contains(&id));
        v.push(Member { name: name.clone(), about, id, me: false, online, awake, seen });
    }
    Ok(v)
}

/// Whether to believe a sender who says a message went to this whole lobby.
pub fn has_member(st: &Store, name: &str, id: EndpointId) -> bool {
    valid_name(name) && load(st, name).and_then(|l| l.members.get(&id.to_string()).map(|r| !r.left)).unwrap_or(false)
}

// ---- background ----

/// Next attempt per lobby, member, and time of our own entry, so that everyone hears of
/// a change to it at once. None while an attempt is under way.
type Schedule = HashMap<(String, String, u64), Option<Instant>>;

/// Swaps member lists with everyone, at once for new members and then regularly.
pub async fn run(ep: Endpoint, st: Store) {
    let next: Arc<Mutex<Schedule>> = Default::default();
    let me = ep.id().to_string();
    loop {
        for name in names(&st).unwrap_or_default() {
            let Some(l) = load(&st, &name) else { continue };
            if l.leaving {
                if let Err(e) = say_goodbye(&ep, &st, &name, l).await {
                    eprintln!("leaving {name}: {e:#}");
                }
                next.lock().unwrap().retain(|(n, ..), _| *n != name);
                continue;
            }
            let mut ids = l.active(&me);
            ids.extend(l.via.iter().filter(|v| !l.members.contains_key(*v)).cloned());
            for id in ids {
                let slot = (name.clone(), id.clone(), l.members.get(&me).map_or(0, |r| r.at));
                {
                    let mut map = next.lock().unwrap();
                    match map.get(&slot) {
                        Some(None) => continue,
                        Some(Some(t)) if Instant::now() < *t => continue,
                        _ => map.insert(slot.clone(), None),
                    };
                }
                let (ep, st, l, next) = (ep.clone(), st.clone(), l.clone(), next.clone());
                tokio::spawn(async move {
                    let result = swap(&ep, &st, &l, &id).await.and_then(|(records, awake)| {
                        let me = ep.id().to_string();
                        update(&st, &slot.0, |l| {
                            l.merge(records, &me);
                            l.mark(&id, awake);
                            l.via.clear();
                        })
                    });
                    // Until someone lets us in, keep knocking.
                    let wait = if result.is_err() && l.seen.is_empty() { RETRY } else { EVERY };
                    next.lock().unwrap().insert(slot, Some(Instant::now() + wait));
                });
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

async fn swap(ep: &Endpoint, st: &Store, l: &Lobby, id: &str) -> Result<(Vec<Record>, bool)> {
    let conn = timeout(WAIT, ep.connect(id.parse::<EndpointId>()?, ALPN)).await??;
    let (mut tx, mut rx) = timeout(WAIT, conn.open_bi()).await??;
    let awake = crate::session::awake(st);
    let mine = Sync { secret: l.secret.clone(), members: l.members.values().cloned().collect(), awake };
    timeout(WAIT, tx.write_all(&serde_json::to_vec(&mine)?)).await??;
    tx.finish()?;
    let theirs: Sync = serde_json::from_slice(&timeout(WAIT, rx.read_to_end(MAX_SYNC)).await??)?;
    conn.close(0u32.into(), b"");
    Ok((theirs.members, theirs.awake))
}

/// The other end of `swap`.
pub async fn answer(conn: Connection, st: Store) -> Result<()> {
    let (mut tx, mut rx) = timeout(WAIT, conn.accept_bi()).await??;
    let theirs: Sync = serde_json::from_slice(&timeout(WAIT, rx.read_to_end(MAX_SYNC)).await??)?;
    let name = names(&st)?
        .into_iter()
        .find(|n| load(&st, n).is_some_and(|l| l.secret == theirs.secret && !l.leaving))
        .context("asked about a lobby we are not in")?;
    let (from, me) = (conn.remote_id().to_string(), st.secret_key()?.public().to_string());
    update(&st, &name, |l| {
        l.merge(theirs.members, &me);
        if l.members.contains_key(&from) {
            l.mark(&from, theirs.awake);
        }
    })?;
    let l = load(&st, &name).context("lobby is gone")?;
    let mine = Sync { secret: String::new(), members: l.members.into_values().collect(), awake: crate::session::awake(&st) };
    timeout(WAIT, tx.write_all(&serde_json::to_vec(&mine)?)).await??;
    tx.finish()?;
    let _ = timeout(WAIT, conn.closed()).await;
    Ok(())
}

async fn say_goodbye(ep: &Endpoint, st: &Store, name: &str, mut l: Lobby) -> Result<()> {
    let me = ep.id().to_string();
    let r = Record::new(&st.secret_key()?, &l.secret, &l.members[&me].name, "", true);
    l.members.insert(me.clone(), r);
    let mut tasks = tokio::task::JoinSet::new();
    for id in l.active(&me) {
        let (ep, st, l) = (ep.clone(), st.clone(), l.clone());
        tasks.spawn(async move { swap(&ep, &st, &l, &id).await.map(|_| ()) });
    }
    // Whoever is offline hears it from the others later.
    let _ = timeout(Duration::from_secs(5), async { while tasks.join_next().await.is_some() {} }).await;
    update(st, name, |l| l.members.retain(|id, _| *id == me))?;
    fs::remove_file(st.path("lobbies").join(format!("{name}.json")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_member_can_change_their_entry() {
        let (a, b) = (SecretKey::generate(), SecretKey::generate());
        let secret = "00112233445566778899aabbccddeeff";
        let joined = Record::new(&a, secret, "alice", "backend", false);
        assert!(joined.valid(secret));
        assert!(!joined.valid("another lobby"));
        for forged in [
            Record { left: true, at: joined.at + 1, ..joined.clone() },
            Record { about: "the owner".into(), ..joined.clone() },
            Record { name: "bob".into(), ..joined.clone() },
            Record { id: b.public().to_string(), ..joined.clone() },
            Record { sig: "é".repeat(64), ..joined.clone() },
        ] {
            assert!(!forged.valid(secret));
        }
    }
}
