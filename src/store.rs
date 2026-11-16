//! What a laptop keeps: its settings, and per folder an index of every file it has had, with its
//! hash and a version vector (how many times each laptop changed it). Comparing two vectors tells
//! whether one version came after the other or the two were changed apart, which is a conflict.
//! Each entry also carries the local sequence number it changed at, so laptops ask only for what is new.

use crate::Lk;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::{hex, net::Peer, now_ms, random, sha};

pub fn read_json<T: DeserializeOwned + Default>(p: &Path) -> T {
    fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn write_json(p: &Path, v: &impl Serialize) -> bool {
    let tmp = p.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec(v).unwrap()).is_ok() && fs::rename(&tmp, p).is_ok()
}

/// A folder: a random id, the random key its requests are signed with, and where it is here.
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct FolderCfg {
    pub id: String,
    pub key: String,
    pub path: String,
    /// Folders shared before 0.3 had a 12-letter code that both came from; read once, then dropped.
    #[serde(skip_serializing)]
    pub code: String,
    /// The command this laptop runs as the folder's check (its tests, say); empty for none.
    pub check: String,
    /// Files and folders kept private here: changes to them stay on this laptop until shared.
    pub drafts: Vec<String>,
    /// Laptops removed from this folder: not asked, not answered.
    pub removed: Vec<String>,
    /// After a laptop was removed here: the folder's new key for each laptop that stays, each
    /// readable by that laptop only. They fetch theirs the next time they are turned away.
    pub rekeys: HashMap<String, String>,
}

impl FolderCfg {
    pub fn new(path: &str) -> FolderCfg {
        FolderCfg { id: hex(&random(12)), key: hex(&random(32)), path: path.to_string(), ..Default::default() }
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub device_id: String,
    pub device_name: String,
    pub folders: Vec<FolderCfg>,
    pub manual_peers: Vec<String>,
    /// Names of laptops seen before, for showing who changed what.
    pub names: HashMap<String, String>,
    /// Their git names (handles), so a laptop called PC1145 always shows whose it is.
    pub handles: HashMap<String, String>,
    /// This laptop's own secret (see pair::device_pub), never sent anywhere.
    pub secret: String,
}

pub type Vv = BTreeMap<String, u64>;

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Entry {
    pub size: u64,
    pub mtime: i64,
    pub hash: String,
    pub deleted: bool,
    pub vv: Vv,
    pub seq: u64,
    pub by: String,
    /// When `by` made this version (their clock), for showing who is working on what. 0 from laptops
    /// on a version before 0.8.
    #[serde(default)]
    pub at: u64,
    /// The file may be run (a script), where the system has such a mark.
    #[serde(default)]
    pub exec: bool,
    /// The versions this one came from, newest first (their hashes, a dozen at most). Two versions
    /// changed apart are merged from the newest one both have in their line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anc: Vec<String>,
    /// The coding agent that had claimed the file when this version was saved, if one had.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent: String,
    /// For a copy kept beside a file after a clash: the file it is the other version of.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub of: String,
}

/// The newest version that both of these came from, if their lines still show one.
pub fn ancestor(a: &Entry, b: &Entry) -> Option<String> {
    let theirs: Vec<&String> = std::iter::once(&b.hash).chain(&b.anc).collect();
    std::iter::once(&a.hash).chain(&a.anc).find(|h| theirs.contains(h)).cloned()
}

/// Text files up to this size have each version kept for merging.
pub const MERGE_MAX: u64 = 1 << 20;

impl Entry {
    /// A folder is kept as an entry whose hash is "dir", a symbolic link as "link:" and where it points.
    pub fn is_file(&self) -> bool {
        self.hash != "dir" && !self.hash.starts_with("link:")
    }
}

#[derive(PartialEq, Debug)]
pub enum Order {
    Equal,
    After,
    Before,
    Apart,
}

/// How `a` stands to `b`.
pub fn order(a: &Vv, b: &Vv) -> Order {
    let more = a.iter().any(|(k, &x)| x > b.get(k).copied().unwrap_or(0));
    let less = b.iter().any(|(k, &y)| y > a.get(k).copied().unwrap_or(0));
    match (more, less) {
        (false, false) => Order::Equal,
        (true, false) => Order::After,
        (false, true) => Order::Before,
        (true, true) => Order::Apart,
    }
}

pub fn merge(a: &Vv, b: &Vv) -> Vv {
    let mut m = a.clone();
    for (k, &v) in b {
        let e = m.entry(k.clone()).or_insert(0);
        *e = (*e).max(v);
    }
    m
}

/// A path another laptop sends is used only when it stays inside the folder.
pub fn safe_path(p: &str) -> bool {
    !p.is_empty() && !p.starts_with('/') && !p.contains(['\\', ':', '\0']) && p.split('/').all(|s| !s.is_empty() && s != "." && s != "..")
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Index {
    pub entries: BTreeMap<String, Entry>,
    pub seq: u64,
    /// The last sequence number taken from each other laptop.
    pub since: HashMap<String, u64>,
    /// When this folder's commit last moved here, and to which: the newest move wins.
    pub git_at: u64,
    pub git_head: String,
    /// Every laptop this one has exchanged this folder with, and the point of its secret.
    pub members: HashMap<String, String>,
    /// Laptops that have answered encrypted: an answer in the clear from one of them is refused.
    pub sealed: std::collections::HashSet<String>,
    #[serde(skip)]
    pub dirty: bool,
}

impl Index {
    /// Records a change made on this laptop.
    pub fn local_change(&mut self, me: &str, path: &str, size: u64, mtime: i64, hash: String, deleted: bool) {
        self.seq += 1;
        let e = self.entries.entry(path.to_string()).or_default();
        if !e.deleted && !e.hash.is_empty() && e.is_file() && e.hash != hash {
            e.anc.insert(0, e.hash.clone());
            e.anc.truncate(12);
        }
        if deleted {
            e.of.clear();
        }
        *e.vv.entry(me.to_string()).or_insert(0) += 1;
        (e.size, e.mtime, e.hash, e.deleted, e.seq, e.by, e.at) = (size, mtime, hash, deleted, self.seq, me.to_string(), now_ms());
        self.dirty = true;
    }

    /// Takes another laptop's version, keeping what this laptop knew in the vector; `mtime` is the file's time here.
    pub fn take_remote(&mut self, path: &str, r: &Entry, mtime: i64) {
        self.seq += 1;
        let vv = self.entries.get(path).map_or(r.vv.clone(), |l| merge(&l.vv, &r.vv));
        self.entries.insert(path.to_string(), Entry { mtime, vv, seq: self.seq, ..r.clone() });
        self.dirty = true;
    }

    /// Notes that this laptop already has another's version (the same content) without touching the file.
    pub fn merge_vv(&mut self, path: &str, r: &Vv) {
        if let Some(l) = self.entries.get_mut(path) {
            let m = merge(&l.vv, r);
            if m != l.vv {
                self.seq += 1;
                (l.vv, l.seq, self.dirty) = (m, self.seq, true);
            }
        }
    }

    pub fn changes_since(&self, since: u64) -> Vec<(&String, &Entry)> {
        let mut v: Vec<_> = self.entries.iter().filter(|(_, e)| e.seq > since).collect();
        v.sort_by_key(|(_, e)| e.seq);
        v
    }

    pub fn files_and_bytes(&self) -> (u64, u64) {
        self.entries.values().filter(|e| !e.deleted && e.is_file()).fold((0, 0), |(n, b), e| (n + 1, b + e.size))
    }
}

/// One line of a folder's history: who did what to which file and when. Kept on disk, one JSON
/// object per line, so it is still there after a restart.
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct Activity {
    pub at: u64,
    pub kind: String,
    pub path: String,
    pub who: String,
    /// The version this one replaced or deleted, when it was put aside here: it can be brought back.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub kept: String,
    /// Whose version that was.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub over: String,
    /// The coding agent that made the change, when it was made under an agent's claim.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub agent: String,
}

/// What a laptop says it is working on (its file under .githost/now/): the files it has claimed,
/// what it is doing, and which coding agent is doing it, if one is.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Claim {
    pub by: String,
    pub agent: String,
    pub doing: String,
    pub files: Vec<String>,
    pub at: u64,
}

impl Claim {
    /// From the file's text: lines starting Doing:, Files: (comma or space separated) and Agent:.
    pub fn parse(text: &str, by: &str, at: u64) -> Claim {
        let line = |key: &str| {
            text.lines().find_map(|l| {
                let l = l.trim();
                (l.len() > key.len() && l[..key.len()].eq_ignore_ascii_case(key)).then(|| l[key.len()..].trim().to_string())
            })
        };
        let files = line("files:").or_else(|| line("file:")).unwrap_or_default();
        let files = files
            .split([',', ' ', '\t'])
            .map(|x| x.trim().trim_matches('`').trim_start_matches("./").to_string())
            .filter(|x| x.len() > 1)
            .collect();
        Claim { by: by.into(), agent: line("agent:").unwrap_or_default(), doing: line("doing:").unwrap_or_default(), files, at }
    }

    pub fn text(&self) -> String {
        let mut t = String::new();
        if !self.doing.is_empty() {
            t += &format!("Doing: {}\n", self.doing);
        }
        if !self.files.is_empty() {
            t += &format!("Files: {}\n", self.files.join(", "));
        }
        if !self.agent.is_empty() && !t.is_empty() {
            t += &format!("Agent: {}\n", self.agent);
        }
        t
    }

    /// A claim on a file, or on a folder (written with or without / at its end) and all in it.
    pub fn covers(&self, path: &str) -> bool {
        self.files.iter().any(|c| {
            let c = c.trim_end_matches('/');
            path == c || path.strip_prefix(c).is_some_and(|rest| rest.starts_with('/'))
        })
    }
}

/// Who has a path: of the laptops claiming it, the one that claimed first.
pub fn owner<'a>(claims: &'a [Claim], path: &str) -> Option<&'a Claim> {
    claims.iter().filter(|c| c.covers(path)).min_by(|a, b| (a.at, &a.by).cmp(&(b.at, &b.by)))
}

/// How much history is held in memory and read back at start.
const HISTORY: usize = 5000;
/// Versions put aside are kept this long, and up to this much.
const KEEP_MS: u64 = 30 * 24 * 3600 * 1000;
const KEEP_BYTES: u64 = 1 << 30;

#[derive(Default)]
pub struct Status {
    /// Files another laptop has that this one is still to take.
    pub pending: u64,
    pub current: String,
    pub error: String,
    /// When each laptop was last caught up with.
    pub synced_with: HashMap<String, u64>,
    pub empty_scans: u32,
    /// Files open in a program here right now (found by the lock file the program keeps beside it).
    pub open: Vec<String>,
    /// Files not found at the last look: a deletion counts once it is still so at the next one, as
    /// many programs save by moving the old file away and the new one in.
    pub missing: std::collections::HashSet<String>,
    /// The files each other laptop has open, and when it said so.
    pub others_open: HashMap<String, (Vec<String>, u64)>,
    /// This laptop's check is running now; and whether it has run since the app started.
    pub check_running: bool,
    pub check_ran: bool,
    /// What every laptop has claimed, as of the last look.
    pub claims: Vec<Claim>,
    /// Files changed here that another laptop has claimed, with whose they are: the change stays
    /// on this laptop until the claim is released.
    pub held: HashMap<String, String>,
    /// How far ahead of this laptop's clock each other laptop's is, in ms.
    pub clock: HashMap<String, i64>,
    /// Files the others have that cannot exist under their name on this system.
    pub skipped: Vec<String>,
    /// Laptops that answered without encryption (a version before 0.8).
    pub plain: std::collections::HashSet<String>,
    /// Files here whose names a Windows laptop cannot take.
    pub unportable: Vec<String>,
}

pub struct Folder {
    pub id: String,
    pub key: Vec<u8>,
    pub root: PathBuf,
    pub idx: Mutex<Index>,
    pub act: Mutex<VecDeque<Activity>>,
    pub st: Mutex<Status>,
    /// The .gitignore and .syncignore rules found in the folder at the last look.
    pub rules: Mutex<Vec<crate::sync::Rule>>,
    pub git: Mutex<crate::git::State>,
    pub git_busy: AtomicBool,
    pub gone: AtomicBool,
    /// Checkpoints whose contents were already kept here, by the hash of their file.
    pub points_seen: Mutex<std::collections::HashSet<String>>,
    /// Claims already read from .githost/now/, by path, with the hash they were read at.
    pub now_cache: Mutex<HashMap<String, (String, Claim)>>,
    /// Board messages already read, by path, with the hash they were read at.
    pub board_cache: Mutex<HashMap<String, (String, String)>>,
    ix_file: PathBuf,
    hist_file: PathBuf,
    /// Where versions replaced or deleted by another laptop are put aside, named by their hash.
    pub kept_dir: PathBuf,
    /// Where each version of a text file this laptop has had is kept, named by its hash, so that
    /// two people's edits can be merged from the version both started with.
    pub base_dir: PathBuf,
}

impl Folder {
    pub fn note(&self, kind: &str, path: &str, who: &str) {
        self.note_kept(kind, path, who, "", "");
    }

    /// As note, for a change that replaced a version put aside under `kept` (made by `over`).
    pub fn note_kept(&self, kind: &str, path: &str, who: &str, kept: &str, over: &str) {
        // A change made here under an agent's claim carries the agent's name.
        let agent = if who == app().me() { self.my_agent(path) } else { String::new() };
        self.note_full(kind, path, who, kept, over, &agent);
    }

    /// The agent this laptop has the path claimed for, if it has.
    pub fn my_agent(&self, path: &str) -> String {
        let me = app().me();
        owner(&self.st.lk().claims, path).filter(|c| c.by == me).map(|c| c.agent.clone()).unwrap_or_default()
    }

    pub fn note_full(&self, kind: &str, path: &str, who: &str, kept: &str, over: &str, agent: &str) {
        let agent = agent.to_string();
        let ev =
            Activity { at: now_ms(), kind: kind.into(), path: path.into(), who: who.into(), kept: kept.into(), over: over.into(), agent };
        let mut a = self.act.lk();
        if let Ok(mut out) = fs::OpenOptions::new().create(true).append(true).open(&self.hist_file) {
            use std::io::Write;
            let _ = writeln!(out, "{}", serde_json::to_string(&ev).unwrap());
        }
        a.push_front(ev);
        a.truncate(HISTORY);
    }

    /// Puts a file aside (out of the folder) under its hash instead of losing it. True when it is there.
    pub fn keep(&self, full: &Path, hash: &str) -> bool {
        if hash.is_empty() || fs::create_dir_all(&self.kept_dir).is_err() {
            return false;
        }
        let to = self.kept_dir.join(hash);
        // Another disk than the folder's: copy, then remove.
        fs::rename(full, &to).is_ok() || (fs::copy(full, &to).is_ok() && fs::remove_file(full).is_ok())
    }

    /// Marks a version put aside as put aside now: how long it is kept counts from here.
    pub fn stamp_kept(&self, hash: &str) {
        if let Ok(f) = fs::File::options().write(true).open(self.kept_dir.join(hash)) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    }

    /// Keeps a version's text for merging later (once; binary files and large ones are left out).
    pub fn stash(&self, hash: &str, bytes: &[u8]) {
        let to = self.base_dir.join(hash);
        if bytes.len() as u64 <= MERGE_MAX
            && !bytes[..bytes.len().min(8000)].contains(&0)
            && !to.exists()
            && fs::create_dir_all(&self.base_dir).is_ok()
        {
            let _ = fs::write(to, bytes);
        }
    }

    pub fn base(&self, hash: &str) -> Option<PathBuf> {
        let ok = !hash.is_empty() && hash.bytes().all(|c| c.is_ascii_hexdigit());
        Some(self.base_dir.join(hash)).filter(|p| ok && p.is_file())
    }

    /// Drops kept texts that no file is at any more and that are older than two weeks.
    pub fn prune_base(&self) {
        let Ok(rd) = fs::read_dir(&self.base_dir) else { return };
        let current: std::collections::HashSet<String> =
            self.idx.lk().entries.values().filter(|e| !e.deleted).map(|e| e.hash.clone()).collect();
        let now = now_ms();
        let pinned = crate::team::pinned(self);
        for e in rd.flatten() {
            let old = e.metadata().is_ok_and(|m| now.saturating_sub(crate::mtime(&m).max(0) as u64) > 14 * 24 * 3600 * 1000);
            if old
                && !pinned.contains(&e.file_name().to_string_lossy().into_owned())
                && !current.contains(&e.file_name().to_string_lossy().into_owned())
            {
                let _ = fs::remove_file(e.path());
            }
        }
    }

    /// The key replies about this folder are encrypted with, made from the folder's key.
    pub fn enc_key(&self) -> [u8; 32] {
        crate::unhex(&crate::hmac(&self.key, "githost enc v1")).and_then(|k| k.try_into().ok()).unwrap_or([0; 32])
    }

    pub fn kept(&self, hash: &str) -> Option<PathBuf> {
        let ok = !hash.is_empty() && hash.bytes().all(|c| c.is_ascii_hexdigit());
        Some(self.kept_dir.join(hash)).filter(|p| ok && p.is_file())
    }

    /// Drops versions put aside long ago, and the oldest ones past the space they may take.
    pub fn prune_kept(&self) {
        let Ok(rd) = fs::read_dir(&self.kept_dir) else { return };
        let mut all: Vec<(u64, u64, PathBuf)> =
            rd.flatten().filter_map(|e| e.metadata().ok().map(|m| (crate::mtime(&m).max(0) as u64, m.len(), e.path()))).collect();
        all.sort_by_key(|a| std::cmp::Reverse(a.0));
        let (now, mut total) = (now_ms(), 0);
        for (at, len, p) in all {
            total += len;
            if now.saturating_sub(at) > KEEP_MS || total > KEEP_BYTES {
                let _ = fs::remove_file(p);
            }
        }
    }

    pub fn name(&self) -> String {
        self.root.file_name().map_or_else(|| self.root.display().to_string(), |n| n.to_string_lossy().into_owned())
    }

    pub fn gone(&self) -> bool {
        self.gone.load(Relaxed)
    }

    pub fn save(&self, ix: &mut Index) {
        if ix.dirty && write_json(&self.ix_file, ix) {
            ix.dirty = false;
        }
    }
}

pub struct App {
    pub data: PathBuf,
    pub port: u16,
    pub disc_port: u16,
    pub disc_send: Vec<u16>,
    cfg: Mutex<Config>,
    folders: RwLock<Vec<Arc<Folder>>>,
    pub peers: Mutex<HashMap<String, Peer>>,
    pub pairing: Mutex<crate::pair::Pairing>,
    /// This laptop's git name, looked up every few seconds.
    pub handle: Mutex<String>,
}

static APP: OnceLock<App> = OnceLock::new();

pub fn app() -> &'static App {
    APP.get().expect("app not started")
}

pub fn init(data: PathBuf, port: u16, disc_port: u16, disc_send: Vec<u16>) {
    let mut cfg: Config = read_json(&data.join("config.json"));
    if cfg.device_id.is_empty() {
        cfg.device_id = hex(&random(8));
    }
    if cfg.secret.is_empty() {
        cfg.secret = hex(&random(32));
    }
    for f in cfg.folders.iter_mut().filter(|f| f.id.is_empty()) {
        f.id = hex(&sha(&format!("foldersync id {}", f.code)))[..24].to_string();
        f.key = hex(&sha(&format!("foldersync key {}", f.code)));
    }
    if cfg.device_name.is_empty() {
        cfg.device_name = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .ok()
            .or_else(|| fs::read_to_string("/etc/hostname").ok().map(|h| h.trim().to_string()))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Laptop".into());
    }
    write_json(&data.join("config.json"), &cfg);
    let _ = APP.set(App {
        data,
        port,
        disc_port,
        disc_send,
        cfg: Mutex::new(cfg),
        folders: Default::default(),
        peers: Default::default(),
        pairing: Default::default(),
        handle: Default::default(),
    });
}

impl App {
    pub fn cfg(&self) -> MutexGuard<'_, Config> {
        self.cfg.lk()
    }

    pub fn save(&self, c: &Config) {
        write_json(&self.data.join("config.json"), c);
    }

    pub fn me(&self) -> String {
        self.cfg().device_id.clone()
    }

    pub fn folder(&self, id: &str) -> Option<Arc<Folder>> {
        self.folders.read().unwrap_or_else(|e| e.into_inner()).iter().find(|f| f.id == id).cloned()
    }

    pub fn all(&self) -> Vec<Arc<Folder>> {
        self.folders.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Starts keeping a folder: its index, the thread that syncs it and the one that follows its repository.
    pub fn open_folder(&self, fc: &FolderCfg) {
        let dir = self.data.join("folders");
        let _ = fs::create_dir_all(&dir);
        let ix_file = dir.join(format!("{}.json", fc.id));
        let f = Arc::new(Folder {
            id: fc.id.clone(),
            key: crate::unhex(&fc.key).unwrap_or_default(),
            root: PathBuf::from(&fc.path),
            idx: Mutex::new(read_json(&ix_file)),
            act: Default::default(),
            st: Default::default(),
            rules: Default::default(),
            git: Default::default(),
            git_busy: Default::default(),
            gone: Default::default(),
            board_cache: Default::default(),
            now_cache: Default::default(),
            points_seen: Default::default(),
            hist_file: dir.join(format!("{}.history.jsonl", fc.id)),
            kept_dir: dir.join(format!("{}.kept", fc.id)),
            base_dir: dir.join(format!("{}.base", fc.id)),
            ix_file,
        });
        // The newest lines of the history, newest first; a history grown long is cut back to them.
        if let Ok(text) = fs::read_to_string(&f.hist_file) {
            let lines: Vec<&str> = text.lines().collect();
            let from = lines.len().saturating_sub(HISTORY);
            *f.act.lk() = lines[from..].iter().rev().filter_map(|l| serde_json::from_str(l).ok()).collect();
            if from > HISTORY {
                let _ = fs::write(&f.hist_file, lines[from..].join("\n") + "\n");
            }
        }
        f.prune_kept();
        let _ = fs::remove_dir_all(f.root.join(crate::sync::SCRATCH));
        self.folders.write().unwrap_or_else(|e| e.into_inner()).push(f.clone());
        let g = f.clone();
        std::thread::spawn(move || crate::sync::run(f));
        let t = g.clone();
        std::thread::spawn(move || crate::git::run(g));
        std::thread::spawn(move || crate::team::run(t));
    }

    /// Gives a folder a new key (a fresh one, or the one just joined with) and starts it again with
    /// its index and history as they are. Laptops still on the old key are shut out.
    pub fn rekey(&self, id: &str, key: Option<String>) -> bool {
        let mut c = self.cfg();
        let Some(fc) = c.folders.iter_mut().find(|f| f.id == id) else { return false };
        // A fresh key for everyone to join with again: keys left for single laptops are void.
        if key.is_none() {
            fc.rekeys.clear();
        }
        fc.key = key.unwrap_or_else(|| hex(&random(32)));
        let fc = fc.clone();
        self.save(&c);
        drop(c);
        {
            let mut v = self.folders.write().unwrap_or_else(|e| e.into_inner());
            v.iter().filter(|f| f.id == id).for_each(|f| {
                f.gone.store(true, Relaxed);
                f.save(&mut f.idx.lk());
            });
            v.retain(|f| f.id != id);
        }
        std::thread::sleep(std::time::Duration::from_millis(1200)); // the old threads finish their look
        self.open_folder(&fc);
        true
    }

    /// Removes one laptop from a folder: the folder gets a new key, left here for each laptop that
    /// stays (readable by it alone), and the removed one is turned away from now on.
    pub fn remove_laptop(&self, id: &str, dev: &str) -> Result<String, String> {
        let f = self.folder(id).ok_or("No such folder")?;
        let members = f.idx.lk().members.clone();
        if !members.contains_key(dev) {
            return Err("That laptop is not in this folder".into());
        }
        let mut removed = self.cfg().folders.iter().find(|x| x.id == id).map(|x| x.removed.clone()).unwrap_or_default();
        if !removed.iter().any(|r| r == dev) {
            removed.push(dev.to_string());
        }
        let key = hex(&random(32));
        let rekeys: HashMap<String, String> = members
            .iter()
            .filter(|(m, _)| !removed.contains(m))
            .filter_map(|(m, p)| Some((m.clone(), crate::pair::wrap_for(&key, p)?)))
            .collect();
        let staying = rekeys.len();
        {
            let mut c = self.cfg();
            let fc = c.folders.iter_mut().find(|x| x.id == id).ok_or("No such folder")?;
            (fc.removed, fc.rekeys) = (removed, rekeys);
            self.save(&c);
        }
        self.rekey(id, Some(key));
        Ok(format!("Removed. {} other laptop{} get the new key by themselves.", staying, if staying == 1 { "" } else { "s" }))
    }

    pub fn close_folder(&self, id: &str) {
        let mut v = self.folders.write().unwrap_or_else(|e| e.into_inner());
        v.iter().filter(|f| f.id == id).for_each(|f| f.gone.store(true, Relaxed));
        v.retain(|f| f.id != id);
        let dir = self.data.join("folders");
        let _ = fs::remove_file(dir.join(format!("{}.json", id)));
        let _ = fs::remove_file(dir.join(format!("{}.history.jsonl", id)));
        let _ = fs::remove_dir_all(dir.join(format!("{}.kept", id)));
        let _ = fs::remove_dir_all(dir.join(format!("{}.base", id)));
    }

    /// A laptop's name by its id: this one's, or one seen before.
    pub fn name_of(&self, id: &str) -> String {
        let c = self.cfg();
        if id == c.device_id {
            return c.device_name.clone();
        }
        c.names.get(id).cloned().unwrap_or_else(|| format!("Laptop {}", &id[..id.len().min(4)]))
    }

    pub fn learn_name(&self, id: &str, name: &str, handle: &str) {
        let mut c = self.cfg();
        let new_name = !name.is_empty() && c.names.get(id).map(String::as_str) != Some(name);
        let new_handle = !handle.is_empty() && c.handles.get(id).map(String::as_str) != Some(handle);
        if new_name {
            c.names.insert(id.to_string(), name.to_string());
        }
        if new_handle {
            c.handles.insert(id.to_string(), handle.to_string());
        }
        if new_name || new_handle {
            self.save(&c);
        }
    }

    /// Every laptop name known here, with its git name.
    pub fn handles(&self) -> HashMap<String, String> {
        let c = self.cfg();
        let mut m: HashMap<String, String> = c.handles.iter().filter_map(|(id, h)| Some((c.names.get(id)?.clone(), h.clone()))).collect();
        let mine = self.handle.lk().clone();
        if !mine.is_empty() {
            m.insert(c.device_name.clone(), mine);
        }
        m
    }
}
