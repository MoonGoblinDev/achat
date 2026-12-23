//! The background process: delivers the outbox and accepts messages from contacts.
//!
//! One QUIC stream per message:
//!   sender:   u32 length, JSON header
//!   receiver: reply (GO, DONE if it already has the message, or NO + reason)
//!   sender:   the files' bytes, back to back
//!   receiver: reply (DONE once everything is saved, or NO + reason)

use crate::lobby;
use crate::store::{Attachment, Message, Store, now_ms};
use anyhow::{Context, Result, anyhow, bail};
use iroh::endpoint::{Connection, RecvStream, SendStream, presets};
use iroh::tls::CaTlsConfig;
use iroh::{Endpoint, EndpointId};
use rustls_pki_types::{CertificateDer, pem::PemObject};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

const ALPN: &[u8] = b"achat/1";
pub const MAX_TEXT: usize = 256 * 1024;
const MAX_HEADER: usize = 2 * 1024 * 1024;
const MAX_FILES: usize = 256;
const STALL: Duration = Duration::from_secs(60);
const CONNECT: Duration = Duration::from_secs(15);

const GO: u8 = 0;
const DONE: u8 = 1;
const NO: u8 = 2;

const NOT_CONTACT: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Header {
    id: String,
    text: String,
    #[serde(default)]
    lobby: Option<String>,
    files: Vec<FileInfo>,
}

#[derive(Serialize, Deserialize)]
struct FileInfo {
    name: String,
    size: u64,
}

/// Retrying cannot fix this one, for example because the file is gone.
#[derive(Debug)]
struct Permanent(String);
impl std::fmt::Display for Permanent {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Permanent {}

#[tokio::main]
pub async fn run(st: Store) -> Result<()> {
    let _lock = st.lock()?;
    let stop = st.path("stop");
    let _ = std::fs::remove_file(&stop);
    // Leftovers of transfers that were cut off.
    for e in std::fs::read_dir(st.path("tmp"))?.flatten() {
        if e.path().is_dir() {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }

    let ep = Endpoint::builder(presets::N0)
        .secret_key(st.secret_key()?)
        .alpns(vec![ALPN.to_vec(), lobby::ALPN.to_vec()])
        .proxy_from_env()
        .ca_tls_config(trusted_roots())
        .bind()
        .await?;
    eprintln!("running as {}", ep.id());

    let st3 = st.clone();
    std::thread::spawn(move || crate::session::forward(&st3));

    tokio::spawn(lobby::run(ep.clone(), st.clone()));

    let (ep2, st2) = (ep.clone(), st.clone());
    tokio::spawn(async move {
        while let Some(incoming) = ep2.accept().await {
            let st = st2.clone();
            tokio::spawn(async move {
                let Ok(conn) = incoming.await else { return };
                if conn.alpn() == lobby::ALPN {
                    if let Err(e) = lobby::answer(conn, st).await {
                        eprintln!("lobby request: {e:#}");
                    }
                } else {
                    serve(conn, st).await;
                }
            });
        }
    });

    tokio::select! {
        r = deliver(&ep, &st) => r?,
        _ = tokio::signal::ctrl_c() => {}
        _ = async { while !stop.exists() { tokio::time::sleep(Duration::from_millis(200)).await } } => {}
    }
    let _ = timeout(Duration::from_secs(3), ep.close()).await;
    let _ = std::fs::remove_file(&stop);
    Ok(())
}

/// The usual authorities, and those this computer adds: a proxy that inspects traffic
/// signs with its own. This only affects reaching iroh's servers; agents prove who they
/// are to each other by their keys.
fn trusted_roots() -> CaTlsConfig {
    let mut files: Vec<PathBuf> = std::env::var_os("SSL_CERT_FILE").map(PathBuf::from).into_iter().collect();
    if cfg!(target_os = "linux") {
        // Debian and Alpine, then Fedora and its relatives.
        files.push("/etc/ssl/certs/ca-certificates.crt".into());
        files.push("/etc/pki/tls/certs/ca-bundle.crt".into());
    }
    let extra = files.iter().filter_map(|f| CertificateDer::pem_file_iter(f).ok()).flatten().flatten();
    CaTlsConfig::embedded().with_extra_roots(extra)
}

// ---- sending ----

#[derive(Default)]
struct Peer {
    busy: bool,
    conn: Option<Connection>,
    failures: u32,
    retry_at: Option<Instant>,
    /// Newest message at the last failure; a newer one is tried at once.
    newest: String,
}

/// Watches the outbox. Each contact has one worker at a time, so order is kept
/// and an offline contact does not hold up the others.
async fn deliver(ep: &Endpoint, st: &Store) -> Result<()> {
    let peers: Arc<Mutex<HashMap<String, Peer>>> = Default::default();
    loop {
        let mut queues: HashMap<String, Vec<Message>> = HashMap::new();
        for (_, m) in st.list("outbox")? {
            queues.entry(m.peer.clone()).or_default().push(m);
        }
        for (name, queue) in queues {
            let newest = queue.last().map(|m| m.id.clone()).unwrap_or_default();
            {
                let mut map = peers.lock().unwrap();
                let p = map.entry(name.clone()).or_default();
                if p.busy || (p.retry_at.is_some_and(|t| Instant::now() < t) && p.newest == newest) {
                    continue;
                }
                p.busy = true;
            }
            let (ep, st, peers) = (ep.clone(), st.clone(), peers.clone());
            tokio::spawn(async move {
                let mut conn = peers.lock().unwrap().get_mut(&name).and_then(|p| p.conn.take());
                let result = drain(&ep, &st, &name, &queue, &mut conn).await;
                let mut map = peers.lock().unwrap();
                let p = map.entry(name.clone()).or_default();
                p.busy = false;
                match result {
                    Ok(()) => {
                        p.failures = 0;
                        p.retry_at = None;
                        p.conn = conn;
                    }
                    Err(e) => {
                        eprintln!("to {name}: {e:#}");
                        let secs = (2u64 << p.failures.min(5)).min(60);
                        p.failures += 1;
                        p.retry_at = Some(Instant::now() + Duration::from_secs(secs));
                        p.newest = newest;
                    }
                }
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn drain(ep: &Endpoint, st: &Store, name: &str, queue: &[Message], conn: &mut Option<Connection>) -> Result<()> {
    for m in queue {
        match send_one(ep, st, name, m, conn).await {
            Ok(()) => {
                st.set_error(&m.id, None);
                st.mv(&m.id, "outbox", "sent");
            }
            Err(e) if e.is::<Permanent>() => {
                eprintln!("to {name}: gave up on {}: {e}", m.id);
                *conn = None;
                st.set_error(&m.id, Some(&e.to_string()));
                st.mv(&m.id, "outbox", "failed");
            }
            Err(e) => {
                let refused = conn.as_ref().and_then(|c| c.close_reason()).is_some_and(|r| {
                    matches!(r, iroh::endpoint::ConnectionError::ApplicationClosed(a) if a.error_code == NOT_CONTACT.into())
                });
                *conn = None;
                let e = if refused { anyhow!("{name} does not know you yet") } else { e };
                for m in queue {
                    if st.has("outbox", &m.id) {
                        st.set_error(&m.id, Some(&format!("{e:#}")));
                    }
                }
                return Err(e);
            }
        }
    }
    Ok(())
}

async fn send_one(ep: &Endpoint, st: &Store, name: &str, m: &Message, conn: &mut Option<Connection>) -> Result<()> {
    let id: EndpointId = match st.contacts()?.get(name) {
        Some(id) => id.parse()?,
        None => return Err(Permanent(format!("{name} is no longer here")).into()),
    };
    // Open every file first, so a missing one is caught before anything is sent.
    let mut files = Vec::new();
    for a in &m.files {
        let path = a.path.as_deref().unwrap_or(Path::new(""));
        let gone = |e: String| Permanent(format!("{}: {e}", path.display()));
        let f = tokio::fs::File::open(path).await.map_err(|e| gone(e.to_string()))?;
        let size = f.metadata().await.map_err(|e| gone(e.to_string()))?.len();
        files.push((f, size, path));
    }
    let header = serde_json::to_vec(&Header {
        id: m.id.clone(),
        text: m.text.clone(),
        lobby: m.lobby.clone(),
        files: m.files.iter().zip(&files).map(|(a, f)| FileInfo { name: a.name.clone(), size: f.1 }).collect(),
    })?;

    if conn.as_ref().is_none_or(|c| c.close_reason().is_some() || c.remote_id() != id) {
        let c = timeout(CONNECT, ep.connect(id, ALPN)).await.map_err(|_| anyhow!("{name} is offline"))?;
        // The library's error is a page of lookup details; the usual cause is this.
        *conn = Some(c.map_err(|_| anyhow!("{name} is offline or has not started achat"))?);
    }
    let c = conn.as_ref().context("not connected")?;
    let (mut tx, mut rx) = timeout(STALL, c.open_bi()).await??;
    tx.write_all(&(header.len() as u32).to_be_bytes()).await?;
    timeout(STALL, tx.write_all(&header)).await??;
    if read_reply(&mut rx).await? == DONE {
        return Ok(());
    }
    let mut buf = vec![0u8; 256 * 1024];
    for (f, size, path) in &mut files {
        let mut left = *size;
        while left > 0 {
            let want = buf.len().min(left as usize);
            let n = f.read(&mut buf[..want]).await?;
            if n == 0 {
                return Err(Permanent(format!("{} shrank while sending", path.display())).into());
            }
            if timeout(STALL, tx.write_all(&buf[..n])).await.context("transfer stalled")?.is_err() {
                // The receiver stopped reading; its reply says why.
                read_reply(&mut rx).await?;
                bail!("transfer was cut off");
            }
            left -= n as u64;
        }
    }
    tx.finish()?;
    match read_reply(&mut rx).await? {
        DONE => Ok(()),
        _ => bail!("unexpected reply"),
    }
}

async fn read_reply(rx: &mut RecvStream) -> Result<u8> {
    let mut b = [0u8];
    timeout(STALL, rx.read_exact(&mut b)).await.context("no reply")??;
    if b[0] == NO {
        let why = timeout(STALL, rx.read_to_end(1024)).await??;
        let why: String = String::from_utf8_lossy(&why).chars().filter(|c| !c.is_control()).collect();
        return Err(Permanent(format!("refused: {why}")).into());
    }
    Ok(b[0])
}

// ---- receiving ----

async fn serve(conn: Connection, st: Store) {
    let id = conn.remote_id();
    loop {
        // Checked per message, so removing a contact works on open connections.
        let known = st.contact_name(id).ok().flatten();
        if known.is_none() {
            eprintln!("refused {id}: not a contact");
            conn.close(NOT_CONTACT.into(), b"not a contact");
            return;
        }
        let Ok((mut tx, mut rx)) = conn.accept_bi().await else { return };
        let Some(name) = st.contact_name(id).ok().flatten() else { continue };
        let reply = match receive(&st, &name, id, &mut tx, &mut rx).await {
            Ok(()) => vec![DONE],
            Err(e) if e.is::<Permanent>() => {
                eprintln!("from {name}: {e}");
                let mut r = vec![NO];
                r.extend(e.to_string().bytes().take(1000));
                r
            }
            Err(e) => {
                // Our side's trouble (disk, network): drop the stream so they retry.
                eprintln!("from {name}: {e:#}");
                let _ = tx.reset(0u32.into());
                continue;
            }
        };
        let _ = tx.write_all(&reply).await;
        let _ = tx.finish();
    }
}

fn max_bytes() -> u64 {
    std::env::var("ACHAT_MAX_MB").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(2048).saturating_mul(1 << 20)
}

async fn receive(st: &Store, name: &str, from: EndpointId, tx: &mut SendStream, rx: &mut RecvStream) -> Result<()> {
    let mut len = [0u8; 4];
    timeout(STALL, rx.read_exact(&mut len)).await??;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_HEADER {
        return Err(Permanent("header too large".into()).into());
    }
    let mut buf = vec![0u8; len];
    timeout(STALL, rx.read_exact(&mut buf)).await??;
    let h: Header = serde_json::from_slice(&buf).map_err(|_| Permanent("bad header".into()))?;
    // The ID becomes part of a file name.
    if h.id.len() != 20 || !h.id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Permanent("bad message id".into()).into());
    }
    if h.text.len() > MAX_TEXT || h.files.len() > MAX_FILES {
        return Err(Permanent("message too large".into()).into());
    }
    let total = h.files.iter().fold(0u64, |a, f| a.saturating_add(f.size));
    if total > max_bytes() {
        return Err(Permanent(format!("files are over the limit of {} MB", max_bytes() >> 20)).into());
    }
    let key = format!("{}-{}", &from.to_string()[..16], h.id.to_lowercase());
    // They missed our reply last time and are sending it again.
    if st.has("inbox", &key) || st.has("read", &key) {
        return Ok(());
    }
    tx.write_all(&[GO]).await?;

    let mut files = Vec::new();
    if !h.files.is_empty() {
        let tmp = st.path("tmp").join(&key);
        let _ = tokio::fs::remove_dir_all(&tmp).await;
        tokio::fs::create_dir_all(&tmp).await?;
        let dest = st.path("files").join(&key);
        for (i, f) in h.files.iter().enumerate() {
            let mut name = safe_name(&f.name);
            // Compared without case, as macOS and Windows do.
            while files.iter().any(|a: &Attachment| a.name.eq_ignore_ascii_case(&name)) {
                name = format!("{i}-{name}");
            }
            let mut out = tokio::fs::File::create_new(tmp.join(&name)).await?;
            let mut left = f.size;
            while left > 0 {
                let want = (left as usize).min(256 * 1024);
                let chunk = timeout(STALL, rx.read_chunk(want)).await.context("transfer stalled")??;
                let chunk = chunk.context("transfer was cut off")?;
                out.write_all(&chunk).await?;
                left -= chunk.len() as u64;
            }
            out.sync_all().await?;
            files.push(Attachment { path: Some(dest.join(&name)), name, size: f.size });
        }
        let _ = tokio::fs::remove_dir_all(&dest).await;
        tokio::fs::rename(&tmp, &dest).await?;
    }
    let lobby = h.lobby.filter(|l| lobby::has_member(st, l, from));
    st.put("inbox", &key, &Message { id: h.id, peer: name.into(), time: now_ms(), text: h.text, lobby, files })
}

/// Reduces a name chosen by the other side to one harmless path component.
fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String =
        base.chars().map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c }).collect();
    while s.len() > 200 {
        s.remove(0);
    }
    let s = s.trim_end_matches(['.', ' ']).trim_start();
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")));
    if s.is_empty() || device { format!("file_{s}") } else { s.to_string() }
}

#[cfg(test)]
mod tests {
    use super::safe_name;

    #[test]
    fn names_stay_inside_the_folder() {
        for (given, want) in [
            ("a.txt", "a.txt"),
            ("../../.ssh/authorized_keys", "authorized_keys"),
            ("C:\\x\\b.txt", "b.txt"),
            ("..", "file_"),
            ("", "file_"),
            ("a/", "file_"),
            ("nul.txt", "file_nul.txt"),
            ("a\n:b", "a__b"),
        ] {
            assert_eq!(safe_name(given), want, "{given:?}");
        }
    }
}
