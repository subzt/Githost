//! The folder's GitHub repository, through the laptop's own git (and its credential manager, so
//! signing in is GitHub's own window). Every laptop keeps its own .git; only the files travel. The
//! laptop that commits or pulls notes when its commit moved, and the others, whose files are already
//! the same, move their branch to that commit without touching a file (`git reset --mixed`): the
//! newest move wins, and a laptop with commits the others lack is never moved.

use crate::Lk;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::net::Peer;
use crate::store::{app, Folder};
use crate::{log, now_ms};

#[derive(Default, Clone)]
pub struct State {
    pub repo: bool,
    pub remote: String,
    pub branch: String,
    pub head: String,
    pub ahead: u32,
    pub behind: u32,
    pub error: String,
    /// The repository another laptop sharing this folder uses, offered when this one has none.
    pub suggest: String,
    pub connect_tried: u64,
    pub no_git: bool,
    /// Laptops sharing this folder whose copy is connected to another repository than this one's,
    /// with that repository and when they last said so. Commits from the two go to different places.
    pub differs: std::collections::HashMap<String, (String, u64)>,
}

pub fn git(dir: &Path, args: &[&str], interactive: bool) -> Result<String, String> {
    let mut c = crate::quiet("git");
    c.arg("-C").arg(dir).args(args).stdin(Stdio::null()).env("GIT_TERMINAL_PROMPT", "0");
    if !interactive {
        c.env("GCM_INTERACTIVE", "never");
    }
    let out = c.output().map_err(|e| format!("Git is not installed ({})", e))?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
    match (out.status.success(), text(&out.stderr)) {
        (true, _) => Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string()),
        (false, e) if e.is_empty() => Err(text(&out.stdout)),
        // No credential helper (usual on Linux): git wanted to ask for a username and could not.
        (false, e) if e.contains("terminal prompts disabled") || e.contains("could not read Username") => Err(format!(
            "This laptop is not signed in to GitHub (or the repository is private and this account cannot see it). Use Set up GitHub under This laptop, then try again. ({})",
            e
        )),
        (false, e) => Err(e),
    }
}

/// This laptop's git name: the one a shared folder's repository commits with, else the global one.
pub fn handle() -> String {
    let local = app()
        .all()
        .iter()
        .filter(|f| f.root.join(".git").exists())
        .find_map(|f| git(&f.root, &["config", "user.name"], false).ok().filter(|n| !n.is_empty()));
    local.or_else(|| git(Path::new("."), &["config", "--global", "user.name"], false).ok()).unwrap_or_default()
}

/// Holds the folder's git for one operation at a time.
struct Busy<'a>(&'a Folder);

fn busy(f: &Folder) -> Result<Busy<'_>, String> {
    if f.git_busy.swap(true, SeqCst) {
        return Err("Git is busy with this folder; try again in a moment".into());
    }
    Ok(Busy(f))
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.git_busy.store(false, SeqCst);
    }
}

pub fn normalize_url(u: &str) -> String {
    let u = u.trim().trim_end_matches('/');
    let simple = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    match u.split_once('/') {
        Some((o, r)) if simple(o) && simple(r) => format!("https://github.com/{}/{}.git", o, r.trim_end_matches(".git")),
        _ if u.starts_with("github.com/") => format!("https://{}", u),
        _ => u.to_string(),
    }
}

/// owner/repo for a GitHub address, and its page.
pub fn web(remote: &str) -> (String, String) {
    let s = remote.trim().trim_end_matches('/').trim_end_matches(".git");
    ["https://github.com/", "http://github.com/", "git@github.com:", "ssh://git@github.com/"]
        .iter()
        .find_map(|pre| s.strip_prefix(pre))
        .map_or((s.to_string(), String::new()), |rest| (rest.to_string(), format!("https://github.com/{}", rest)))
}

/// Git here leaves files exactly as they are: no line endings changed on the way in or out, and no
/// "may be run" mark compared. The same bytes are on every laptop, Windows or Linux, so git must
/// see the same thing on each, or one laptop shows every file as changed.
fn settle_config(dir: &Path) {
    keep_out_of_commits(dir);
    for (k, v) in [("core.autocrlf", "false"), ("core.safecrlf", "false"), ("core.fileMode", "false")] {
        if git(dir, &["config", "--local", "--get", k], false).ok().as_deref() != Some(v) {
            let _ = git(dir, &["config", "--local", k, v], false);
        }
    }
}

/// The scratchpad travels between laptops but is not part of the project: it is left out of
/// commits through this laptop's .git/info/exclude (a .gitignore line would keep it from travelling).
pub fn keep_out_of_commits(dir: &Path) {
    let file = dir.join(".git/info/exclude");
    let had = std::fs::read_to_string(&file).unwrap_or_default();
    if dir.join(".git").is_dir() && !had.lines().any(|l| l.trim() == ".githost/") {
        let _ = std::fs::create_dir_all(dir.join(".git/info"));
        let _ = std::fs::write(&file, format!("{}{}.githost/\n", had, if had.is_empty() || had.ends_with('\n') { "" } else { "\n" }));
    }
}

pub fn run(f: Arc<Folder>) {
    let mut last_fetch = 0;
    if f.root.join(".git").exists() {
        settle_config(&f.root);
    }
    while !f.gone() {
        crate::guarded("git", || {
            refresh(&f);
            let st = f.git.lk().clone();
            if st.repo && !st.remote.is_empty() && now_ms() - last_fetch > 120_000 && !f.git_busy.load(SeqCst) {
                last_fetch = now_ms();
                if git(&f.root, &["fetch", "--quiet", "origin"], false).is_ok() {
                    refresh(&f);
                }
            }
        });
        std::thread::sleep(Duration::from_secs(3));
    }
}

pub fn refresh(f: &Folder) {
    let dir = &f.root;
    let repo = dir.join(".git").exists();
    let branch = if repo { git(dir, &["symbolic-ref", "--short", "-q", "HEAD"], false) } else { Ok(String::new()) };
    let no_git = branch.as_ref().is_err_and(|e| e.starts_with("Git is not installed"));
    let get = |args: &[&str]| if repo && !no_git { git(dir, args, false).unwrap_or_default() } else { String::new() };
    let (head, remote) = (get(&["rev-parse", "-q", "--verify", "HEAD"]), get(&["remote", "get-url", "origin"]));
    let counts: Vec<u32> =
        get(&["rev-list", "--left-right", "--count", "HEAD...@{upstream}"]).split_whitespace().filter_map(|x| x.parse().ok()).collect();
    if let [0, _] = counts[..] {
        // A commit made or pulled outside this app, once on GitHub, is a move the others follow.
        let mut ix = f.idx.lk();
        if !head.is_empty() && head != ix.git_head {
            (ix.git_at, ix.git_head, ix.dirty) = (now_ms(), head.clone(), true);
        }
    }
    let mut g = f.git.lk();
    (g.repo, g.no_git, g.branch, g.head, g.remote) = (repo, no_git, branch.unwrap_or_default(), head, remote);
    (g.ahead, g.behind) = (counts.first().copied().unwrap_or(0), counts.get(1).copied().unwrap_or(0));
}

/// What other laptops are told about this folder's repository.
pub fn for_peers(f: &Folder) -> Value {
    let g = f.git.lk().clone();
    if !g.repo || g.remote.is_empty() {
        return Value::Null;
    }
    json!({"remote": g.remote, "branch": g.branch, "head": g.head, "at": f.idx.lk().git_at})
}

/// Another laptop said where its repository is: offer it, connect to it, or follow its commit.
pub fn from_peer(f: &Folder, p: &Peer, g: &Value) {
    let s = |k: &str| g[k].as_str().unwrap_or("").to_string();
    let (remote, branch, head, at) = (s("remote"), s("branch"), s("head"), g["at"].as_u64().unwrap_or(0));
    let mine = f.git.lk().clone();
    let Some(fa) = app().folder(&f.id).filter(|_| !remote.is_empty() && !mine.no_git && !f.git_busy.load(SeqCst)) else { return };
    if !mine.repo {
        let ready = f.st.lk().synced_with.contains_key(&p.id) && f.idx.lk().files_and_bytes().0 > 0;
        let mut gm = f.git.lk();
        gm.suggest = remote.clone();
        if ready && now_ms() - gm.connect_tried > 600_000 {
            gm.connect_tried = now_ms();
            std::thread::spawn(move || match connect(&fa, &remote, false) {
                Ok(_) => log!("{}: connected to {} as the others are", fa.name(), remote),
                Err(e) => fa.git.lk().error = e,
            });
        }
        return;
    }
    let same = |a: &str| {
        a.trim()
            .to_ascii_lowercase()
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .replace("git@github.com:", "github.com/")
            .replace("https://", "")
    };
    {
        let mut gm = f.git.lk();
        match same(&mine.remote) != same(&remote) && !mine.remote.is_empty() {
            true => drop(gm.differs.insert(p.id.clone(), (remote.clone(), now_ms()))),
            false => drop(gm.differs.remove(&p.id)),
        }
    }
    if same(&mine.remote) != same(&remote) || head.is_empty() {
        return;
    }
    let mut ix = f.idx.lk();
    if head == mine.head && at > ix.git_at {
        (ix.git_at, ix.git_head, ix.dirty) = (at, head, true);
    } else if head != mine.head && at > ix.git_at {
        std::thread::spawn(move || {
            if let Err(e) = follow(&fa, &head, &branch, at) {
                fa.git.lk().error = e;
            }
        });
    }
}

fn follow(f: &Folder, head: &str, branch: &str, at: u64) -> Result<(), String> {
    let _b = busy(f)?;
    let (dir, target) = (&f.root, format!("{}^{{commit}}", head));
    if git(dir, &["cat-file", "-e", &target], false).is_err() {
        git(dir, &["fetch", "--quiet", "origin"], false)?;
        git(dir, &["cat-file", "-e", &target], false).map_err(|_| "The newest commit is not on GitHub yet")?;
    }
    let cur = f.git.lk().clone();
    if !cur.head.is_empty() && git(dir, &["merge-base", "--is-ancestor", &cur.head, head], false).is_err() {
        return Err("This laptop has commits the others do not have; push or pull them first".into());
    }
    if !branch.is_empty() && branch != cur.branch {
        git(dir, &["symbolic-ref", "HEAD", &format!("refs/heads/{}", branch)], false)?;
    }
    git(dir, &["reset", "-q", "--mixed", head], false)?;
    let _ = git(dir, &["branch", "-q", &format!("--set-upstream-to=origin/{}", branch)], false);
    moved(f, at);
    f.note("followed", &head[..head.len().min(7)], "");
    Ok(())
}

/// The commit moved here: the others follow it when `at` is newer than theirs.
fn moved(f: &Folder, at: u64) {
    refresh(f);
    let head = f.git.lk().head.clone();
    f.git.lk().error.clear();
    let mut ix = f.idx.lk();
    (ix.git_at, ix.git_head, ix.dirty) = (at, head, true);
    f.save(&mut ix);
}

pub fn connect(f: &Folder, url: &str, interactive: bool) -> Result<String, String> {
    let (url, dir) = (normalize_url(url), &f.root);
    if url.is_empty() {
        return Err("Paste the repository's address".into());
    }
    let _b = busy(f)?;
    // Nothing here and nothing on the other laptops either: the repository's files come in (and from
    // here go to the others). Otherwise the files that are here stay and only the history comes.
    let empty = std::fs::read_dir(dir).map_or(true, |rd| rd.flatten().all(|e| e.file_name() == crate::sync::SCRATCH));
    let take_files = empty && f.idx.lk().files_and_bytes().0 == 0;
    if dir.join(".git").exists() {
        settle_config(dir);
        let verb = if git(dir, &["remote", "get-url", "origin"], false).is_ok() { "set-url" } else { "add" };
        git(dir, &["remote", verb, "origin", &url], false)?;
        git(dir, &["fetch", "--quiet", "origin"], interactive)?;
    } else {
        // Not `git clone`, which will not go into a folder with anything in it (the sync's own
        // scratch folder counts).
        git(dir, &["init", "--quiet"], false)?;
        settle_config(dir);
        git(dir, &["remote", "add", "origin", &url], false)?;
        if let Err(e) = git(dir, &["fetch", "--quiet", "origin"], interactive) {
            let _ = std::fs::remove_dir_all(dir.join(".git"));
            return Err(e);
        }
        let sym = git(dir, &["ls-remote", "--symref", "origin", "HEAD"], interactive).unwrap_or_default();
        let branch = sym.lines().find_map(|l| l.strip_prefix("ref: refs/heads/")?.split_whitespace().next()).unwrap_or("main");
        git(dir, &["symbolic-ref", "HEAD", &format!("refs/heads/{}", branch)], false)?;
        let how = if take_files { "--hard" } else { "--mixed" };
        if git(dir, &["reset", "-q", how, &format!("origin/{}", branch)], false).is_ok() {
            let _ = git(dir, &["branch", "-q", &format!("--set-upstream-to=origin/{}", branch)], false);
        }
    }
    moved(f, now_ms());
    Ok("Connected".into())
}

fn push_now(f: &Folder) -> Result<String, String> {
    let dir = &f.root;
    let branch = git(dir, &["symbolic-ref", "--short", "-q", "HEAD"], false).unwrap_or_else(|_| "main".into());
    let push = || git(dir, &["push", "--quiet", "-u", "origin", &branch], true);
    if let Err(e) = push() {
        if !["rejected", "fetch first", "non-fast-forward"].iter().any(|r| e.contains(r)) {
            return Err(e);
        }
        if let Err(e) = git(dir, &["pull", "--quiet", "--rebase", "--autostash", "origin", &branch], true) {
            let _ = git(dir, &["rebase", "--abort"], false);
            return Err(format!("Someone else's commit clashes with this one: {}", e));
        }
        push()?;
    }
    moved(f, now_ms());
    Ok(format!("Pushed to {}", branch))
}

pub fn commit(f: &Folder, message: &str) -> Result<String, String> {
    let (_b, dir) = (busy(f)?, &f.root);
    if !dir.join(".git").exists() {
        return Err("Connect a repository first".into());
    }
    // Someone else may have just committed these same files: start from their commit, so two
    // people pressing Commit close together make one line of history, not two that clash.
    if git(dir, &["remote", "get-url", "origin"], false).is_ok() && git(dir, &["fetch", "--quiet", "origin"], false).is_ok() {
        let behind_only = git(dir, &["rev-parse", "-q", "--verify", "@{upstream}"], false).is_ok()
            && git(dir, &["merge-base", "--is-ancestor", "HEAD", "@{upstream}"], false).is_ok()
            && git(dir, &["rev-parse", "HEAD"], false).ok() != git(dir, &["rev-parse", "@{upstream}"], false).ok();
        if behind_only {
            let _ = git(dir, &["reset", "-q", "--mixed", "@{upstream}"], false);
        }
    }
    git(dir, &["add", "-A"], false)?;
    if git(dir, &["diff", "--cached", "--quiet"], false).is_ok() {
        return Err("Nothing to commit".into());
    }
    let names = git(dir, &["diff", "--cached", "--name-only"], false).unwrap_or_default();
    let files: Vec<&str> = names.lines().map(|l| l.rsplit('/').next().unwrap_or(l)).collect();
    let msg = match (message.trim(), files.len()) {
        ("", 1) => format!("Update {}", files[0]),
        ("", 2) => format!("Update {} and {}", files[0], files[1]),
        ("", n) => format!("Update {}, {} and {} more", files[0], files[1], n - 2),
        (m, _) => m.to_string(),
    };
    git(dir, &["commit", "--quiet", "-m", &msg], false).map_err(|e| {
        if e.contains("tell me who you are") {
            "Set your name and email for commits first".into()
        } else {
            e
        }
    })?;
    if git(dir, &["remote", "get-url", "origin"], false).is_err() {
        refresh(f);
        return Ok("Committed on this laptop".into());
    }
    push_now(f).map(|p| format!("Committed. {}", p)).map_err(|e| format!("Committed here, but not pushed: {}", e))
}

/// Points a folder that already has a repository at another one: the files stay as they are, and
/// the branch moves to the new repository's. Commits made here that the new one does not have are
/// left on a branch of their own (githost-before-switch-...), not lost.
pub fn switch(f: &Folder, url: &str) -> Result<String, String> {
    let (url, dir) = (normalize_url(url), &f.root);
    if url.is_empty() {
        return Err("Paste the repository's address".into());
    }
    if !dir.join(".git").exists() {
        return connect(f, &url, true);
    }
    let _b = busy(f)?;
    let old = git(dir, &["remote", "get-url", "origin"], false).unwrap_or_default();
    let verb = if old.is_empty() { "add" } else { "set-url" };
    git(dir, &["remote", verb, "origin", &url], false)?;
    // The new one must answer before anything else is touched; if not, the old address goes back.
    if let Err(e) = git(dir, &["fetch", "--quiet", "--prune", "origin"], true) {
        let _ = match old.is_empty() {
            true => git(dir, &["remote", "remove", "origin"], false),
            false => git(dir, &["remote", "set-url", "origin", &old], false),
        };
        return Err(e);
    }
    let sym = git(dir, &["ls-remote", "--symref", "origin", "HEAD"], true).unwrap_or_default();
    let branch = sym.lines().find_map(|l| l.strip_prefix("ref: refs/heads/")?.split_whitespace().next()).unwrap_or("main").to_string();
    let target = format!("origin/{}", branch);
    let mut kept = String::new();
    if let Ok(head) = git(dir, &["rev-parse", "-q", "--verify", "HEAD"], false) {
        if git(dir, &["merge-base", "--is-ancestor", &head, &target], false).is_err() {
            kept = format!("githost-before-switch-{}", &head[..head.len().min(7)]);
            let _ = git(dir, &["branch", "-f", &kept, &head], false);
        }
    }
    git(dir, &["symbolic-ref", "HEAD", &format!("refs/heads/{}", branch)], false)?;
    // An empty repository has no branch yet: the first commit here makes it.
    if git(dir, &["rev-parse", "-q", "--verify", &target], false).is_ok() {
        git(dir, &["reset", "-q", "--mixed", &target], false)?;
        let _ = git(dir, &["branch", "-q", &format!("--set-upstream-to={}", target)], false);
    }
    f.git.lk().differs.clear();
    moved(f, now_ms());
    let name = web(&url).0;
    Ok(match kept.is_empty() {
        true => format!("Now connected to {}", name),
        false => format!("Now connected to {}. The commits made here before are kept on the branch {}.", name, kept),
    })
}

pub fn push(f: &Folder) -> Result<String, String> {
    let _b = busy(f)?;
    push_now(f)
}

pub fn pull(f: &Folder) -> Result<String, String> {
    let _b = busy(f)?;
    git(&f.root, &["pull", "--quiet", "--rebase", "--autostash"], true)?;
    moved(f, now_ms());
    Ok("Up to date with GitHub".into())
}

pub fn set_identity(f: &Folder, name: &str, email: &str) -> Result<String, String> {
    git(&f.root, &["config", "user.name", name.trim()], false)?;
    git(&f.root, &["config", "user.email", email.trim()], false).map(|_| "Saved".into())
}

/// The state for the window, with the files changed since the last commit and who changed each.
pub fn status(f: &Folder) -> Value {
    let g = f.git.lk().clone();
    let mut changes = Vec::new();
    let out = if g.repo { git(&f.root, &["status", "--porcelain=v1", "-z", "-uall"], false).unwrap_or_default() } else { String::new() };
    let mut items = out.split('\0');
    // An empty item ends the list; a short one cannot be "XY path".
    while let Some(item) = items.next().filter(|i| i.len() > 3) {
        let (xy, path) = item.split_at(3);
        if xy.starts_with(['R', 'C']) {
            items.next(); // the old name
        }
        let kind = ["new", "deleted", "renamed", "edited"]
            [[xy.contains(['?', 'A']), xy.contains('D'), xy.contains('R'), true].iter().position(|&b| b).unwrap()];
        let by = f.idx.lk().entries.get(path).map(|e| app().name_of(&e.by)).unwrap_or_default();
        changes.push(json!({"path": path, "kind": kind, "by": by}));
    }
    // Lines added and removed since the last commit (from the empty tree when there is none yet);
    // a file git does not know yet counts all its lines as added. None for a binary file.
    let base = if g.head.is_empty() { "4b825dc642cb6eb9a060e54bf8d69288fbee4904" } else { "HEAD" };
    let numstat = if changes.is_empty() {
        String::new()
    } else {
        git(&f.root, &["diff", base, "--numstat", "--no-renames"], false).unwrap_or_default()
    };
    let nums: std::collections::HashMap<&str, (Option<u64>, Option<u64>)> = numstat
        .lines()
        .filter_map(|l| {
            let mut p = l.splitn(3, '\t');
            let (a, d, path) = (p.next()?, p.next()?, p.next()?);
            Some((path, (a.parse().ok(), d.parse().ok())))
        })
        .collect();
    for c in changes.iter_mut() {
        let path = c["path"].as_str().unwrap_or("").to_string();
        let (a, d) = nums.get(path.as_str()).copied().unwrap_or_else(|| match std::fs::read(crate::folder_path(&f.root, &path)) {
            Ok(b) if b.len() < 4 << 20 && !b.contains(&0) => {
                (Some(b.iter().filter(|&&c| c == b'\n').count() as u64 + u64::from(!b.ends_with(b"\n") && !b.is_empty())), Some(0))
            }
            _ => (None, None),
        });
        (c["added"], c["removed"]) = (json!(a), json!(d));
    }
    let id = |k: &str| git(if g.repo { &f.root } else { Path::new(".") }, &["config", k], false).unwrap_or_default();
    let (repo_name, repo_web) = web(&g.remote);
    json!({
        "repo": g.repo, "remote": g.remote, "repo_name": repo_name, "repo_web": repo_web, "branch": g.branch, "head": g.head,
        "ahead": g.ahead, "behind": g.behind, "error": g.error, "suggest": if g.repo { "" } else { g.suggest.as_str() }, "no_git": g.no_git,
        "differs": g.differs.iter().filter(|(_, (_, at))| now_ms().saturating_sub(*at) < 15_000).map(|(id, (remote, _))| json!({"who": app().name_of(id), "remote": remote, "name": web(remote).0})).collect::<Vec<_>>(),
        "busy": f.git_busy.load(SeqCst), "changes": changes, "identity": {"name": id("user.name"), "email": id("user.email")},
    })
}

pub fn log(f: &Folder) -> Value {
    let g = f.git.lk().clone();
    // Every commit with its size ("3 files changed, 10 insertions(+), 2 deletions(-)"), so each
    // person's totals cover the whole history; the newest 300 are listed.
    let out = if g.head.is_empty() {
        String::new()
    } else {
        git(&f.root, &["log", "--shortstat", "--format=%x1e%H%x1f%an%x1f%at%x1f%s"], false).unwrap_or_default()
    };
    let mut people: Vec<(String, u64, u64, u64)> = Vec::new();
    let mut commits = Vec::new();
    for (i, rec) in out.split('\x1e').filter(|r| !r.trim().is_empty()).enumerate() {
        let (head, stat) = rec.split_once('\n').unwrap_or((rec, ""));
        let p: Vec<&str> = head.split('\x1f').collect();
        if p.len() != 4 {
            continue;
        }
        let count = |word: &str| {
            stat.split(',').find(|s| s.contains(word)).and_then(|s| s.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0)
        };
        let (files, added, removed) = (count("file"), count("insertion"), count("deletion"));
        match people.iter_mut().find(|x| x.0 == p[1]) {
            Some(x) => (x.1, x.2, x.3) = (x.1 + 1, x.2 + added, x.3 + removed),
            None => people.push((p[1].to_string(), 1, added, removed)),
        }
        if i < 300 {
            commits.push(json!({"hash": p[0], "author": p[1], "at": p[2].parse::<u64>().unwrap_or(0) * 1000, "subject": p[3],
                                "local": (i as u32) < g.ahead, "files": files, "added": added, "removed": removed}));
        }
    }
    people.sort_by_key(|x| std::cmp::Reverse(x.2 + x.3));
    let people: Vec<Value> = people.iter().map(|(n, c, a, d)| json!({"name": n, "commits": c, "added": a, "removed": d})).collect();
    json!({"commits": commits, "people": people, "repo_web": web(&g.remote).1})
}

fn is_hash(c: &str) -> bool {
    (4..=64).contains(&c.len()) && c.chars().all(|x| x.is_ascii_hexdigit())
}

pub fn show(f: &Folder, c: &str) -> Value {
    let run = |args: &[&str]| if is_hash(c) { git(&f.root, args, false).unwrap_or_default() } else { String::new() };
    let nums = run(&["show", "--no-renames", "--format=", "--numstat", c]);
    let files: Vec<Value> = run(&["show", "--no-renames", "--format=", "--name-status", c])
        .lines()
        .zip(nums.lines().chain(std::iter::repeat("")))
        .filter_map(|(l, n)| {
            let ((k, path), mut n) = (l.split_once('\t')?, n.split('\t'));
            Some(json!({"path": path, "kind": match k { "A" => "new", "D" => "deleted", _ => "edited" }, "added": n.next(), "removed": n.next()}))
        })
        .collect();
    json!({"message": run(&["show", "-s", "--format=%B", c]), "files": files})
}

pub fn diff(f: &Folder, c: &str, path: &str) -> Value {
    let ok = is_hash(c) && crate::store::safe_path(path);
    let d = if ok { git(&f.root, &["show", "--no-renames", "--format=", c, "--", path], false).unwrap_or_default() } else { String::new() };
    json!({"diff": d.chars().take(200_000).collect::<String>()})
}
