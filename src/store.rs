//! Everything on disk. Messages are one JSON file each, moved between folders:
//! outbox -> sent | failed, and inbox -> read. Received files live in files/<key>/.

use anyhow::{Context, Result, bail};
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Attachment {
    pub name: String,
    pub size: u64,
    /// Local path: the source when sending, the saved copy when received.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Message {
    pub id: String,
    /// Contact name on this side.
    pub peer: String,
    /// Milliseconds since 1970: when sent, or when received, by the local clock.
    pub time: u64,
    pub text: String,
    /// Set when it went to a whole lobby.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lobby: Option<String>,
    #[serde(default)]
    pub files: Vec<Attachment>,
}

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    /// This agent's name on this computer.
    pub me: String,
}

pub fn valid_name(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && !s.starts_with('.')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Store {
    pub fn open(root: PathBuf, me: &str) -> Result<Self> {
        for d in ["outbox", "sent", "failed", "inbox", "read", "files", "tmp", "lobbies"] {
            fs::create_dir_all(root.join(d))?;
        }
        #[cfg(unix)]
        fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        Ok(Self { root, me: me.into() })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self, p: &str) -> PathBuf {
        self.root.join(p)
    }

    /// Loads the identity, creating it on first use.
    pub fn secret_key(&self) -> Result<SecretKey> {
        let path = self.path("key");
        if !path.exists() {
            let hex: String = SecretKey::generate().to_bytes().iter().map(|b| format!("{b:02x}")).collect();
            let tmp = self.path(&format!("tmp/key-{}", std::process::id()));
            let mut opts = File::options();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            opts.open(&tmp)?.write_all(hex.as_bytes())?;
            // A hard link never replaces an existing key, if two commands race here.
            let linked = fs::hard_link(&tmp, &path);
            let _ = fs::remove_file(&tmp);
            if !path.exists() {
                linked.context("cannot save the key")?;
            }
        }
        fs::read_to_string(&path)?.trim().parse().context("the key file is damaged")
    }

    pub fn contacts(&self) -> Result<BTreeMap<String, String>> {
        match fs::read(self.path("contacts.json")) {
            Ok(b) => serde_json::from_slice(&b).context("contacts.json is damaged"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn contact_name(&self, id: EndpointId) -> Result<Option<String>> {
        let id = id.to_string();
        Ok(self.contacts()?.into_iter().find(|(_, v)| *v == id).map(|(k, _)| k))
    }

    /// Returns the ID it had.
    pub fn remove_contact(&self, name: &str) -> Result<String> {
        let _lock = self.edit_lock()?;
        let mut c = self.contacts()?;
        let id = c.remove(name).with_context(|| format!("nobody here is named {name:?}"))?;
        self.save_contacts(&c)?;
        Ok(id)
    }

    pub fn save_contacts(&self, c: &BTreeMap<String, String>) -> Result<()> {
        self.write_atomic(&self.path("contacts.json"), &serde_json::to_vec_pretty(c)?)
    }

    /// Held while changing contacts or lobbies, which commands and the background
    /// process both do.
    pub fn edit_lock(&self) -> Result<File> {
        let f = File::options().create(true).truncate(false).write(true).open(self.path("edit.lock"))?;
        f.lock()?;
        Ok(f)
    }

    pub fn write_atomic(&self, path: &Path, data: &[u8]) -> Result<()> {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let tmp = self.path(&format!("tmp/{name}-{}", std::process::id()));
        let mut opts = File::options();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    fn msg_path(&self, dir: &str, key: &str) -> PathBuf {
        self.root.join(dir).join(format!("{key}.json"))
    }

    pub fn put(&self, dir: &str, key: &str, m: &Message) -> Result<()> {
        self.write_atomic(&self.msg_path(dir, key), &serde_json::to_vec(m)?)
    }

    pub fn has(&self, dir: &str, key: &str) -> bool {
        self.msg_path(dir, key).exists()
    }

    pub fn mv(&self, key: &str, from: &str, to: &str) -> bool {
        fs::rename(self.msg_path(from, key), self.msg_path(to, key)).is_ok()
    }

    /// Puts a new message in the outbox and returns its ID.
    pub fn queue(&self, peer: &str, lobby: Option<&str>, text: String, files: &[PathBuf]) -> Result<String> {
        let mut atts = Vec::new();
        for f in files {
            let path = std::path::absolute(f)?;
            let meta = fs::metadata(&path).with_context(|| format!("cannot read {}", f.display()))?;
            if !meta.is_file() {
                bail!("{} is not a file; archive folders first", f.display());
            }
            let name = path.file_name().context("file has no name")?.to_string_lossy().into_owned();
            atts.push(Attachment { name, size: meta.len(), path: Some(path) });
        }
        let time = now_ms();
        let rand = SecretKey::generate().to_bytes();
        let id = format!("{time:012x}{:02x}{:02x}{:02x}{:02x}", rand[0], rand[1], rand[2], rand[3]);
        self.put("outbox", &id, &Message { id: id.clone(), peer: peer.into(), time, text, lobby: lobby.map(String::from), files: atts })?;
        Ok(id)
    }

    /// Messages in a folder with their keys, oldest first.
    pub fn list(&self, dir: &str) -> Result<Vec<(String, Message)>> {
        let mut out: Vec<(String, Message)> = Vec::new();
        for e in fs::read_dir(self.root.join(dir))? {
            let p = e?.path();
            if p.extension().is_none_or(|x| x != "json") {
                continue;
            }
            // A file can move away between listing and reading.
            let Ok(b) = fs::read(&p) else { continue };
            if let Ok(m) = serde_json::from_slice(&b) {
                out.push((p.file_stem().unwrap_or_default().to_string_lossy().into_owned(), m));
            }
        }
        out.sort_by(|a, b| (a.1.time, &a.0).cmp(&(b.1.time, &b.0)));
        Ok(out)
    }

    pub fn set_error(&self, id: &str, e: Option<&str>) {
        let p = self.root.join("outbox").join(format!("{id}.err"));
        let _ = match e {
            Some(e) => fs::write(p, e),
            None => fs::remove_file(p),
        };
    }

    pub fn error(&self, id: &str) -> Option<String> {
        fs::read_to_string(self.root.join("outbox").join(format!("{id}.err"))).ok().filter(|s| !s.is_empty())
    }

    fn lock_file(&self) -> Result<File> {
        Ok(File::options().create(true).truncate(false).write(true).open(self.path("lock"))?)
    }

    pub fn is_running(&self) -> Result<bool> {
        match self.lock_file()?.try_lock() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// Held for the life of the background process. Retries, because `is_running`
    /// takes the lock for an instant.
    pub fn lock(&self) -> Result<File> {
        let f = self.lock_file()?;
        for _ in 0..20 {
            match f.try_lock() {
                Ok(()) => return Ok(f),
                Err(TryLockError::WouldBlock) => std::thread::sleep(std::time::Duration::from_millis(25)),
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
        bail!("already running")
    }
}
