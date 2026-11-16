//! Keeping a folder the same everywhere. Every second the folder is walked: a file whose size or time
//! differs from the index is hashed, and a new hash is a new version; a file gone is marked deleted.
//! Folders (empty ones too) and symbolic links are entries as well, with "dir" or "link:<target>" for
//! a hash. Then every laptop sharing the folder is asked what changed since last time. A version that
//! came after this laptop's is taken; one changed apart from this one is a conflict, settled the same
//! way on every laptop (a file beats a deletion, then the later edit wins), and the losing side keeps
//! its copy beside the winner. The .gitignore and .syncignore files, at the top and in any folder
//! below it, say what stays on each laptop, as they do for git.

use crate::Lk;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use crate::net::{self, Peer, Req};
use crate::store::{app, order, safe_path, Entry, Folder, Order};
use crate::{folder_path, hash_copy, hash_file, hex, hmac, log, mtime, now_ms, random, url_encode};

pub const SCRATCH: &str = ".githost-tmp";
const ALWAYS: &[&str] =
    &[".git", SCRATCH, ".foldersync-tmp", ".DS_Store", "Thumbs.db", "desktop.ini", "~$*", ".~lock.*#", ".*.swp", ".*.swo", ".#*"];

/// The file a program's lock file stands for, among the names in the same folder: Word and Excel
/// keep "~$name" (the first two letters cut from a long name), LibreOffice ".~lock.name#", Vim
/// ".name.swp" and Emacs ".#name" for as long as they have the file open.
fn locked<'a>(lock: &str, names: &'a [String]) -> Option<&'a String> {
    let exact = |n: &str| names.iter().find(|x| x.as_str() == n);
    if let Some(n) = lock.strip_prefix(".~lock.").and_then(|r| r.strip_suffix('#')) {
        return exact(n);
    }
    if let Some(n) = lock.strip_prefix('.').and_then(|r| r.strip_suffix(".swp").or_else(|| r.strip_suffix(".swo"))) {
        return exact(n);
    }
    if let Some(n) = lock.strip_prefix(".#") {
        return exact(n);
    }
    let rest = lock.strip_prefix("~$")?;
    names
        .iter()
        .find(|x| !x.starts_with("~$") && (x.as_str() == rest || (x.ends_with(rest) && x.chars().count() == rest.chars().count() + 2)))
}

/// One .gitignore line, with the folder its file is in: it holds only below that folder.
#[derive(Clone, Debug)]
pub struct Rule {
    base: String,
    pat: String,
    anchored: bool,
    dir_only: bool,
    negate: bool,
}

/// Adds the rules of the .gitignore and .syncignore in `dir` ("" for the top). Rules found deeper
/// come later, and the last rule that matches decides, so a deeper file overrides a higher one.
pub fn add_rules(root: &Path, dir: &str, rules: &mut Vec<Rule>) {
    for name in [".gitignore", ".syncignore"] {
        let Ok(text) = fs::read_to_string(folder_path(root, dir).join(name)) else { continue };
        for l in text.lines().map(str::trim_end).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let (negate, l) = l.strip_prefix('!').map_or((false, l), |r| (true, r));
            let (dir_only, l) = (l.ends_with('/'), l.trim_end_matches('/'));
            let pat = l.trim_start_matches('/').to_string();
            if !pat.is_empty() {
                rules.push(Rule { base: dir.to_string(), pat, anchored: l.contains('/'), dir_only, negate });
            }
        }
    }
}

pub fn ignored(rules: &[Rule], rel: &str, is_dir: bool) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    if ALWAYS.iter().any(|p| glob(p.as_bytes(), base.as_bytes())) {
        return true;
    }
    let hit = |r: &&Rule| {
        let below = if r.base.is_empty() { Some(rel) } else { rel.strip_prefix(r.base.as_str()).and_then(|s| s.strip_prefix('/')) };
        (is_dir || !r.dir_only) && below.is_some_and(|below| glob(r.pat.as_bytes(), (if r.anchored { below } else { base }).as_bytes()))
    };
    rules.iter().rfind(hit).is_some_and(|r| !r.negate)
}

/// Whether a path, or any folder it is in, stays on each laptop.
pub fn ignored_path(rules: &[Rule], p: &str) -> bool {
    p.match_indices('/').any(|(i, _)| ignored(rules, &p[..i], true)) || ignored(rules, p, false)
}

/// A .gitignore pattern: * within a part, ** across parts, ?, and [classes].
pub fn glob(p: &[u8], s: &[u8]) -> bool {
    let eq = |a: u8, b: u8| a.eq_ignore_ascii_case(&b);
    match p {
        [] => s.is_empty(),
        [b'*', b'*', b'/', rest @ ..] => glob(rest, s) || (0..s.len()).any(|i| s[i] == b'/' && glob(rest, &s[i + 1..])),
        [b'*', b'*', rest @ ..] => (0..=s.len()).any(|i| glob(rest, &s[i..])),
        [b'*', rest @ ..] => (0..=s.len()).take_while(|&i| i == 0 || s[i - 1] != b'/').any(|i| glob(rest, &s[i..])),
        [b'?', rest @ ..] => !s.is_empty() && s[0] != b'/' && glob(rest, &s[1..]),
        [b'[', rest @ ..] if rest.iter().skip(1).any(|&c| c == b']') => {
            let end = rest.iter().skip(1).position(|&c| c == b']').unwrap() + 1;
            let (neg, class) = match rest[0] {
                b'!' | b'^' => (true, &rest[1..end]),
                _ => (false, &rest[..end]),
            };
            let Some(&c) = s.first() else { return false };
            let (cl, mut i, mut hit) = (c.to_ascii_lowercase(), 0, false);
            while i < class.len() {
                if i + 2 < class.len() && class[i + 1] == b'-' {
                    hit |= class[i].to_ascii_lowercase() <= cl && cl <= class[i + 2].to_ascii_lowercase();
                    i += 3;
                } else {
                    hit |= eq(class[i], c);
                    i += 1;
                }
            }
            hit != neg && c != b'/' && glob(&rest[end + 1..], &s[1..])
        }
        [b'\\', c, rest @ ..] | [c, rest @ ..] => !s.is_empty() && eq(s[0], *c) && glob(rest, &s[1..]),
    }
}

/// Whether a path can exist on Windows: none of its reserved letters or names, and no part ending
/// in a dot or a space.
pub fn windows_ok(p: &str) -> bool {
    p.split('/').all(|part| {
        let stem = part.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.as_bytes()[3].is_ascii_digit());
        !reserved && !part.ends_with(['.', ' ']) && !part.chars().any(|c| c < ' ' || "<>:\"|?*".contains(c))
    })
}

pub fn run(f: Arc<Folder>) {
    let mut rounds = 0u64;
    stash_all(&f);
    while !f.gone() {
        let ok = crate::guarded(&f.name(), || {
            scan(&f);
            for p in net::for_folder(&f.id) {
                if let Err(e) = pull(&f, &p) {
                    log!("{}: from {}: {}", f.name(), p.name, e);
                }
            }
            // Every ten minutes or so: this laptop's own board messages older than 30 days go
            // (the others take the deletion, and keep them aside 30 days more).
            crate::team::keep_new_checkpoints(&f);
            if rounds % 600 == 5 {
                prune_board(&f);
                f.prune_kept();
                f.prune_base();
            }
        });
        rounds += 1;
        std::thread::sleep(Duration::from_millis(if ok { 1000 } else { 5000 }));
    }
}

/// A file's hash; a small one is read whole and its text kept for merging.
fn hash_stash(f: &Folder, full: &Path, size: u64) -> io::Result<String> {
    if size > crate::store::MERGE_MAX {
        return hash_file(full);
    }
    let bytes = fs::read(full)?;
    let h = hex(&<sha2::Sha256 as sha2::Digest>::digest(&bytes));
    f.stash(&h, &bytes);
    Ok(h)
}

/// Once at start: the text of every file as it is now, for folders shared before versions were
/// kept. A file changed since the index last saw it is left to the next look.
fn stash_all(f: &Folder) {
    let live: Vec<(String, Entry)> = f
        .idx
        .lk()
        .entries
        .iter()
        .filter(|(_, e)| !e.deleted && e.is_file() && e.size <= crate::store::MERGE_MAX)
        .map(|(p, e)| (p.clone(), e.clone()))
        .collect();
    for (p, e) in live {
        let full = folder_path(&f.root, &p);
        if f.base(&e.hash).is_none() && unchanged_here(&f.root, &full, Some(&e)) {
            if let Ok(bytes) = fs::read(&full) {
                if hex(&<sha2::Sha256 as sha2::Digest>::digest(&bytes)) == e.hash {
                    f.stash(&e.hash, &bytes);
                }
            }
        }
    }
}

/// Two versions of a text file changed apart, merged as git would: changes to different lines
/// are both kept. Ok(None) when the same lines were changed (or it cannot be told), which is a clash.
fn merged(f: &Folder, mine: &Path, l: &Entry, theirs: &Path, re: &Entry) -> Option<Vec<u8>> {
    if l.size > crate::store::MERGE_MAX || re.size > crate::store::MERGE_MAX {
        return None;
    }
    let base = f.base(&crate::store::ancestor(l, re)?)?;
    let out =
        crate::quiet("git").arg("merge-file").arg("-p").arg(mine).arg(base).arg(theirs).stdin(std::process::Stdio::null()).output().ok()?;
    (out.status.code() == Some(0)).then_some(out.stdout)
}

/// The loser of a clash tries a merge first. True when the file now holds both sides' changes.
fn try_merge(f: &Folder, ix: &mut crate::store::Index, path: &str, full: &Path, l: &Entry, re: &Entry, theirs: &Path) -> bool {
    let Some(text) = merged(f, full, l, theirs, re) else { return false };
    let me = app().me();
    let hash = hex(&<sha2::Sha256 as sha2::Digest>::digest(&text));
    let tmp = f.root.join(SCRATCH).join(format!("{}.merge", hex(&random(8))));
    if fs::write(&tmp, &text).is_err() || !f.keep(full, &l.hash) {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if fs::rename(&tmp, full).is_err() {
        let _ = fs::rename(f.kept_dir.join(&l.hash), full);
        let _ = fs::remove_file(&tmp);
        return false;
    }
    f.stamp_kept(&l.hash);
    let mt = fs::metadata(full).map_or(0, |m| mtime(&m));
    ix.take_remote(path, re, mt);
    if hash != re.hash {
        ix.local_change(&me, path, text.len() as u64, mt, hash.clone(), false);
        if let Some(e) = ix.entries.get_mut(path) {
            // Both sides are where it came from.
            e.anc.insert(1.min(e.anc.len()), l.hash.clone());
            e.anc.truncate(12);
        }
        f.stash(&hash, &text);
    }
    f.note_full("merged", path, &re.by, &l.hash, &l.by, &re.agent);
    true
}

fn prune_board(f: &Folder) {
    let (me, now) = (app().me(), now_ms());
    let old: Vec<String> = f
        .idx
        .lk()
        .entries
        .range(".githost/board/".to_string()..)
        .take_while(|(p, _)| p.starts_with(".githost/board/"))
        .filter(|(_, e)| !e.deleted && e.by == me && e.at > 0 && now.saturating_sub(e.at) > 30 * 24 * 3600 * 1000)
        .map(|(p, _)| p.clone())
        .collect();
    for p in old {
        let _ = fs::remove_file(folder_path(&f.root, &p));
    }
}

/// Where a link points, written with / so laptops on other systems read it the same way. A link to
/// somewhere in the folder written as a full path (as Windows junctions are) is made relative, so it
/// points to the same place on every laptop.
fn link_target(root: &Path, full: &Path) -> Option<String> {
    let t = fs::read_link(full).ok()?;
    let t = PathBuf::from(t.to_string_lossy().trim_start_matches(r"\\?\").trim_start_matches(r"\??\"));
    let t = match (t.is_absolute(), t.strip_prefix(root), full.parent().and_then(|p| p.strip_prefix(root).ok())) {
        (true, Ok(inside), Some(from)) => PathBuf::from("../".repeat(from.components().count())).join(inside),
        _ => t,
    };
    Some(t.to_string_lossy().replace('\\', "/"))
}

/// What is at a path here, as the index writes it: (size, time, hash), the hash left out for a file.
struct Item {
    path: String,
    size: u64,
    mtime: i64,
    hash: Option<String>,
}

fn walk(root: &Path, rel: &str, rules: &mut Vec<Rule>, items: &mut Vec<Item>, unreadable: &mut Vec<String>, open: &mut Vec<String>) {
    add_rules(root, rel, rules);
    let Ok(rd) = fs::read_dir(folder_path(root, rel)) else { return unreadable.push(rel.to_string()) };
    let all: Vec<_> = rd.flatten().collect();
    let names: Vec<String> = all.iter().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let in_dir = |name: &str| if rel.is_empty() { name.to_string() } else { format!("{}/{}", rel, name) };
    open.extend(names.iter().filter_map(|n| locked(n, &names)).map(|n| in_dir(n)));
    for (e, name) in all.iter().zip(&names) {
        let Ok(md) = fs::symlink_metadata(e.path()) else { continue };
        let p = in_dir(name);
        let ft = md.file_type();
        if ignored(rules, &p, ft.is_dir()) {
            continue;
        }
        if ft.is_symlink() {
            // Not followed: the link itself travels.
            let Some(t) = link_target(root, &e.path()) else { continue };
            items.push(Item { path: p, size: 0, mtime: 0, hash: Some(format!("link:{}", t)) });
        } else if ft.is_dir() {
            items.push(Item { path: p.clone(), size: 0, mtime: 0, hash: Some("dir".into()) });
            walk(root, &p, rules, items, unreadable, open);
        } else if ft.is_file() {
            items.push(Item { path: p, size: md.len(), mtime: mtime(&md), hash: None });
        }
    }
}

/// Notices changes made on this laptop.
pub fn scan(f: &Folder) {
    if !f.root.is_dir() {
        f.st.lk().error = format!("{} is not there", f.root.display());
        return;
    }
    let (mut rules, mut items, mut unreadable, mut open) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    walk(&f.root, "", &mut rules, &mut items, &mut unreadable, &mut open);
    *f.rules.lk() = rules.clone();
    open.sort();
    open.dedup();
    {
        let mut st = f.st.lk();
        st.open = open;
        st.unportable = items.iter().filter(|i| !windows_ok(&i.path)).take(20).map(|i| i.path.clone()).collect();
    }
    let me = app().me();
    let claims = read_claims(f);
    f.st.lk().claims = claims.clone();
    // Whose a change to this path waits on: the laptop that has it claimed, or "" for this
    // laptop's own drafts. None when it is free to go out.
    let drafts = crate::store::Claim {
        files: app().cfg().folders.iter().find(|x| x.id == f.id).map(|x| x.drafts.clone()).unwrap_or_default(),
        ..Default::default()
    };
    let theirs = |path: &str| match path.starts_with(".githost/") {
        true => None,
        false if drafts.covers(path) => Some(String::new()),
        false => crate::store::owner(&claims, path).filter(|c| c.by != me).map(|c| c.by.clone()),
    };
    let mut held: std::collections::HashMap<String, String> = Default::default();
    // What looks changed, noted with the entry as it was; files are hashed outside the lock.
    let todo: Vec<_> = {
        let ix = f.idx.lk();
        let same = |i: &Item, e: &Entry| {
            !e.deleted && i.size == e.size && i.mtime == e.mtime && i.hash.as_ref().map_or(e.is_file(), |h| *h == e.hash)
        };
        items
            .iter()
            .filter(|i| !ix.entries.get(&i.path).is_some_and(|e| same(i, e)))
            .map(|i| (i, ix.entries.get(&i.path).map(|e| e.seq)))
            .collect()
    };
    let hashed: Vec<_> = todo
        .into_iter()
        .filter_map(|(i, seq)| Some((i.hash.clone().or_else(|| hash_stash(f, &folder_path(&f.root, &i.path), i.size).ok())?, i, seq)))
        .collect();
    let mut ix = f.idx.lk();
    for (h, i, seq) in hashed {
        let still =
            i.hash.is_some() || fs::metadata(folder_path(&f.root, &i.path)).is_ok_and(|md| md.len() == i.size && mtime(&md) == i.mtime);
        if ix.entries.get(&i.path).map(|e| e.seq) != seq || !still {
            continue; // taken from another laptop while being hashed, or still being written
        }
        match ix.entries.get_mut(&i.path) {
            Some(e) if !e.deleted && e.hash == h => e.mtime = i.mtime,
            // A file another laptop has claimed: the change is not entered, so it goes nowhere,
            // and is entered like any other once the claim is released.
            _ if i.hash.is_none() && theirs(&i.path).is_some() => {
                held.insert(i.path.clone(), theirs(&i.path).unwrap_or_default());
                continue;
            }
            _ => {
                let is_dir = h == "dir";
                ix.local_change(&me, &i.path, i.size, i.mtime, h, false);
                // When it was saved is the file's own time, so a folder shared for the first time
                // (or a file copied in) does not read as everything saved just now.
                let agent = if is_dir {
                    String::new()
                } else {
                    crate::store::owner(&claims, &i.path).filter(|c| c.by == me).map(|c| c.agent.clone()).unwrap_or_default()
                };
                if let Some(e) = ix.entries.get_mut(&i.path).filter(|_| !is_dir && i.mtime > 0) {
                    e.at = e.at.min(i.mtime as u64);
                    e.agent = agent;
                }
                // Windows has no such mark, so there it stays as the others last said.
                #[cfg(unix)]
                if let (Some(e), Ok(md)) = (ix.entries.get_mut(&i.path), fs::metadata(folder_path(&f.root, &i.path))) {
                    e.exec = !is_dir && std::os::unix::fs::PermissionsExt::mode(&md.permissions()) & 0o111 != 0;
                }
                if !is_dir {
                    f.note("changed", &i.path, &me);
                }
            }
        }
        ix.dirty = true;
    }
    // A folder that suddenly looks empty (a drive unplugged) is taken as emptied only when it stays so.
    let live = ix.entries.values().filter(|e| !e.deleted).count();
    {
        let mut st = f.st.lk();
        st.empty_scans = if items.is_empty() && live > 0 { st.empty_scans + 1 } else { 0 };
        if (1..4).contains(&st.empty_scans) {
            return;
        }
        if st.error.ends_with("is not there") {
            st.error.clear();
        }
    }
    let seen: HashSet<&str> = items.iter().map(|i| i.path.as_str()).collect();
    let missing: Vec<String> = ix
        .entries
        .iter()
        .filter(|(p, e)| {
            !e.deleted && !seen.contains(p.as_str()) && !unreadable.iter().any(|u| u.is_empty() || p.starts_with(&format!("{}/", u)))
        })
        .map(|(p, _)| p.clone())
        .collect();
    // Gone at two looks in a row: a program that saves by moving the old file away and the new one
    // in leaves a moment with no file, which is not a deletion to tell the others about.
    let before = std::mem::replace(&mut f.st.lk().missing, missing.iter().cloned().collect());
    // Deepest first, so a folder's contents are gone on the others before the folder is.
    for p in missing.iter().rev().filter(|p| before.contains(*p)) {
        // Deleting a file someone else has claimed is held back like any other change to it.
        if let Some(by) = theirs(p).filter(|_| ix.entries.get(p).is_some_and(|e| e.is_file())) {
            held.insert(p.clone(), by);
            continue;
        }
        if fs::symlink_metadata(folder_path(&f.root, p)).is_err() && !ignored_path(&rules, p) {
            let was_dir = ix.entries.get(p).is_some_and(|e| e.hash == "dir");
            ix.local_change(&me, p, 0, 0, String::new(), true);
            if !was_dir {
                f.note("deleted", p, &me);
            }
        }
    }
    f.save(&mut ix);
    drop(ix);
    // Said on the board once, so the laptop that has the file knows a change is waiting.
    let newly: Vec<(String, String)> = {
        let mut st = f.st.lk();
        let newly = held.iter().filter(|(p, _)| !st.held.contains_key(*p)).map(|(p, by)| (p.clone(), by.clone())).collect();
        st.held = held;
        newly
    };
    for (path, by) in newly.into_iter().filter(|(_, by)| !by.is_empty()) {
        let (a, name) = (app(), app().cfg().device_name.clone());
        let text = format!(
            "{} changed `{}`, which {} has claimed. The change is held on {}'s laptop and goes out when the claim is released.\n",
            name,
            path,
            a.name_of(&by),
            name
        );
        let dir = f.root.join(".githost/board");
        let _ = fs::create_dir_all(&dir);
        let _ = fs::write(dir.join(format!("{}-held-{}.md", now_ms(), hex(&random(3)))), text);
    }
}

/// What each laptop has claimed, from the files under .githost/now/ as the index has them. A
/// file is read again only when its content has changed.
fn read_claims(f: &Folder) -> Vec<crate::store::Claim> {
    let clock = f.st.lk().clock.clone();
    let now: Vec<(String, Entry)> = {
        let ix = f.idx.lk();
        ix.entries
            .range(".githost/now/".to_string()..)
            .take_while(|(p, _)| p.starts_with(".githost/now/"))
            .filter(|(_, e)| !e.deleted && e.is_file() && e.size < 64 * 1024)
            .map(|(p, e)| (p.clone(), e.clone()))
            .collect()
    };
    let mut cache = f.now_cache.lk();
    cache.retain(|p, _| now.iter().any(|(q, _)| q == p));
    now.iter()
        .map(|(p, e)| {
            if cache.get(p).is_none_or(|(h, _)| *h != e.hash) {
                let text = fs::read_to_string(folder_path(&f.root, p)).unwrap_or_default();
                // When it was claimed, by this laptop's clock, so the first to claim is the same everywhere.
                let at = (e.at as i64 - clock.get(&e.by).copied().unwrap_or(0)).max(0) as u64;
                cache.insert(p.clone(), (e.hash.clone(), crate::store::Claim::parse(&text, &e.by, at)));
            }
            cache[p].1.clone()
        })
        .filter(|c| !c.files.is_empty() || !c.doing.is_empty())
        .collect()
}

/// Another laptop's version arrives for a file changed here but held back (the other has it
/// claimed). The two are merged on disk when they touch different lines, still held; otherwise the
/// change here is put aside, where it can be brought back, and the other's version comes in.
/// True when it is all done; false when the other's version is still to be put in place.
fn settle_held(
    f: &Folder,
    ix: &mut crate::store::Index,
    path: &str,
    full: &Path,
    l: Option<&Entry>,
    re: &Entry,
    theirs: Option<&PathBuf>,
) -> bool {
    if !full.is_file() {
        return false;
    }
    if let (Some(_), Some(theirs), Some(base)) =
        (l.filter(|e| !e.deleted && e.is_file()), theirs.filter(|_| !re.deleted), l.and_then(|e| f.base(&e.hash)))
    {
        let out =
            crate::quiet("git").arg("merge-file").arg("-p").arg(full).arg(base).arg(theirs).stdin(std::process::Stdio::null()).output();
        if let Some(text) = out.ok().filter(|o| o.status.code() == Some(0)).map(|o| o.stdout) {
            let tmp = f.root.join(SCRATCH).join(format!("{}.held", hex(&random(8))));
            if fs::write(&tmp, &text).is_ok() && fs::rename(&tmp, full).is_ok() {
                // Entered with no time, so the file still reads as changed here (and held).
                ix.take_remote(path, re, 0);
                f.note_full("got", path, &re.by, "", "", &re.agent);
                return true;
            }
            let _ = fs::remove_file(&tmp);
        }
    }
    if let Ok(h) = hash_file(full) {
        if f.keep(full, &h) {
            f.stamp_kept(&h);
            f.note_full("held", path, &re.by, &h, &app().me(), &re.agent);
        }
    }
    false
}

pub fn sign(f: &Folder, target: &str) -> Vec<(&'static str, String)> {
    let (me, t) = (app().me(), (now_ms() / 1000).to_string());
    // Asking for an encrypted reply is signed too: with the X-FS-Enc header taken off on the way,
    // the signature no longer fits and the other laptop answers nothing at all.
    let mac = hmac(&f.key, &format!("fs1|{}|{}|{}|enc", me, t, target));
    vec![("X-FS-Device", me), ("X-FS-Time", t), ("X-FS-Auth", mac)]
}

/// Whether a request was signed by a laptop that has this folder's key.
pub fn verify(f: &Folder, req: &Req) -> bool {
    let (dev, t, mac) = (req.header("X-FS-Device"), req.header("X-FS-Time"), req.header("X-FS-Auth"));
    let fresh = t.parse::<u64>().is_ok_and(|ts| (now_ms() / 1000).abs_diff(ts) < 300);
    let plain = hmac(&f.key, &format!("fs1|{}|{}|{}", dev, t, req.target));
    let enc = hmac(&f.key, &format!("fs1|{}|{}|{}|enc", dev, t, req.target));
    // Without the header only the old signature will do (laptops before 0.8, which cannot
    // encrypt); with it, 0.8.0's unsuffixed one is still taken.
    fresh
        && match req.header("X-FS-Enc") {
            "1" => crate::same(mac, &enc) || crate::same(mac, &plain),
            _ => crate::same(mac, &plain),
        }
}

fn pull(f: &Folder, p: &Peer) -> Result<(), String> {
    let since = f.idx.lk().since.get(&p.id).copied().unwrap_or(0);
    let target = format!("/p/{}/changes?since={}", f.id, since);
    let asked = now_ms();
    let r =
        net::request_sealed("GET", p.addr, &target, &sign(f, &target), Duration::from_secs(30), &f.enc_key()).map_err(|e| e.to_string())?;
    if r.status == 403 {
        // Turned away: either a laptop was removed there and this one's new key is waiting, or
        // this is the one removed.
        if let Some(key) = new_key_from(f, p) {
            log!("{}: {} has a new key for this laptop; taking it", f.name(), p.name);
            app().rekey(&f.id, Some(key));
            return Err("the folder's key changed".into());
        }
        let mut st = f.st.lk();
        st.synced_with.remove(&p.id);
        st.error =
            format!("{} no longer lets this laptop in: the folder's access was reset there. Join again with a new code from it.", p.name);
        return Err("shut out".into());
    }
    // A laptop that has once answered encrypted is never again taken in the clear.
    if !r.sealed && r.status == 200 && f.idx.lk().sealed.contains(&p.id) {
        return Err("answered without encryption, which it has used before; not taken".into());
    }
    match r.sealed {
        true => {
            f.st.lk().plain.remove(&p.id);
            let mut ix = f.idx.lk();
            if ix.sealed.insert(p.id.clone()) {
                ix.dirty = true;
            }
        }
        false => drop(f.st.lk().plain.insert(p.id.clone())),
    };
    let v = r.json().map_err(|e| e.to_string())?;
    if let Some(point) = v["pub"].as_str().filter(|x| x.len() == 64) {
        let mut ix = f.idx.lk();
        if ix.members.get(&p.id).map(String::as_str) != Some(point) {
            ix.members.insert(p.id.clone(), point.to_string());
            ix.dirty = true;
        }
    }
    if let Some(theirs) = v["now"].as_u64() {
        f.st.lk().clock.insert(p.id.clone(), theirs as i64 - ((asked + now_ms()) / 2) as i64);
    }
    let seq = v["seq"].as_u64().ok_or("no changes in the answer")?;
    let mut upto = if seq < since { 0 } else { seq }; // below: its index started over, so take everything again
    crate::git::from_peer(f, p, &v["git"]);
    let open: Vec<String> = v["open"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str())
        .filter(|x| safe_path(x))
        .take(200)
        .map(String::from)
        .collect();
    f.st.lk().others_open.insert(p.id.clone(), (open, now_ms()));
    let entries: Vec<(String, Entry)> = serde_json::from_value(v["entries"].clone()).unwrap_or_default();
    let rules = f.rules.lk().clone();
    let (mut pending, mut last_err) = (0, String::new());
    // On Windows, a name it cannot have, or one that differs from a file here only in capitals, is
    // left with the others and said in the window, instead of stopping everything after it.
    let fits = |path: &str| {
        !cfg!(windows)
            || (windows_ok(path) && !f.idx.lk().entries.iter().any(|(q, e)| !e.deleted && q != path && q.eq_ignore_ascii_case(path)))
    };
    let (ok, skipped): (Vec<_>, Vec<_>) =
        entries.iter().filter(|(p, _)| seq >= since && safe_path(p) && !ignored_path(&rules, p)).partition(|(p, e)| e.deleted || fits(p));
    {
        let mut st = f.st.lk();
        st.skipped.retain(|s| !entries.iter().any(|(p, _)| p == s));
        st.skipped.extend(skipped.iter().map(|(p, _)| p.clone()));
        st.skipped.truncate(50);
    }
    for (path, re) in ok {
        if let Err(e) = step(f, p, path, re) {
            (pending, last_err, upto) = (pending + 1, format!("{}: {}", path, e), upto.min(re.seq.saturating_sub(1)));
        }
    }
    let mut ix = f.idx.lk();
    if ix.since.insert(p.id.clone(), upto) != Some(upto) {
        ix.dirty = true;
    }
    f.save(&mut ix);
    let mut st = f.st.lk();
    (st.pending, st.current) = (pending, String::new());
    if pending == 0 {
        st.synced_with.insert(p.id.clone(), now_ms());
        if !st.error.ends_with("is not there") {
            st.error.clear();
        }
    } else {
        st.synced_with.remove(&p.id);
        st.error = last_err;
    }
    Ok(())
}

/// The folder's new key, if the laptop that turned this one away left one for it. Only a laptop
/// whose point was known here before is believed, and only this laptop's secret opens it.
fn new_key_from(f: &Folder, p: &Peer) -> Option<String> {
    let their_point = f.idx.lk().members.get(&p.id).cloned()?;
    let target = format!("/p/{}/rekey?dev={}", f.id, app().me());
    let r = net::request("GET", p.addr, &target, &[], Duration::from_secs(10)).ok().filter(|r| r.status == 200)?;
    let v = r.json().ok()?;
    let key = crate::pair::unwrap_from(v["wrapped"].as_str()?, &their_point)?;
    if crate::unhex(&key).is_some_and(|k| k == f.key) {
        return None; // the key this laptop already has: it is turned away for another reason
    }
    let removed: Vec<String> =
        v["removed"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).filter(|x| *x != app().me()).collect();
    let mut c = app().cfg();
    if let Some(fc) = c.folders.iter_mut().find(|x| x.id == f.id) {
        fc.removed = removed;
        app().save(&c);
    }
    Some(key)
}

enum Act {
    Nothing,
    Record,
    Merge,
    Delete,
    Fetch(bool),
}

fn decide(l: Option<&Entry>, re: &Entry) -> Act {
    let Some(l) = l else { return if re.deleted { Act::Record } else { Act::Fetch(false) } };
    let same = (re.deleted && l.deleted) || (!re.deleted && !l.deleted && re.hash == l.hash);
    match order(&re.vv, &l.vv) {
        Order::Equal | Order::Before => Act::Nothing,
        Order::After | Order::Apart if same => Act::Merge,
        Order::After if re.deleted => Act::Delete,
        Order::After => Act::Fetch(false),
        // Changed apart: the other laptop keeps its own copy aside when this one wins.
        Order::Apart if re.deleted != l.deleted => {
            if re.deleted {
                Act::Nothing
            } else {
                Act::Fetch(false)
            }
        }
        Order::Apart => {
            if (re.mtime, &re.by) > (l.mtime, &l.by) {
                Act::Fetch(true)
            } else {
                Act::Nothing
            }
        }
    }
}

/// Whether what is on disk is still what the index says (no change here that is not yet noticed).
fn unchanged_here(root: &Path, full: &Path, l: Option<&Entry>) -> bool {
    let md = fs::symlink_metadata(full);
    match (md, l) {
        (Ok(md), Some(e)) if !e.deleted => match e.hash.strip_prefix("link:") {
            _ if e.hash == "dir" => md.is_dir(),
            Some(t) => md.file_type().is_symlink() && link_target(root, full).as_deref() == Some(t),
            None => md.is_file() && md.len() == e.size && mtime(&md) == e.mtime,
        },
        (md, l) => md.is_err() && l.is_none_or(|e| e.deleted),
    }
}

/// A path whose folder, or a folder above it, is a link here: writing there could land outside.
fn through_link(root: &Path, rel: &str) -> bool {
    rel.match_indices('/').any(|(i, _)| fs::symlink_metadata(folder_path(root, &rel[..i])).is_ok_and(|m| m.file_type().is_symlink()))
}

fn make_link(target: &str, at: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        // Windows has file links and folder links; a link to nothing yet is made a file link.
        let dest = at.parent().and_then(|d| d.join(target).canonicalize().ok()).filter(|t| t.is_dir());
        let target = target.replace('/', "\\");
        let r =
            if dest.is_some() { std::os::windows::fs::symlink_dir(&target, at) } else { std::os::windows::fs::symlink_file(&target, at) };
        match (r, dest) {
            // Without Developer Mode a folder link can still be a junction, which takes the full path.
            (Err(e), Some(dest)) if e.raw_os_error() == Some(1314) => {
                let dest = dest.to_string_lossy().trim_start_matches(r"\\?\").to_string();
                let made = crate::quiet("cmd").args(["/C", "mklink", "/J"]).arg(at).arg(dest).stdout(std::process::Stdio::null()).status();
                if made.is_ok_and(|s| s.success()) {
                    Ok(())
                } else {
                    Err(io::Error::other("cannot make the folder link here"))
                }
            }
            (Err(e), _) if e.raw_os_error() == Some(1314) => {
                Err(io::Error::other("Windows makes links to files only in Developer Mode (Settings, System, For developers)"))
            }
            (r, _) => r,
        }
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, at)
}

/// Removes a file, a link or an empty folder; a folder with something in it here stays.
fn remove(full: &Path, e: &Entry) -> io::Result<()> {
    let r = if e.hash == "dir" { fs::remove_dir(full) } else { fs::remove_file(full).or_else(|_| fs::remove_dir(full)) };
    r.or_else(|err| if err.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(err) })
}

fn step(f: &Folder, p: &Peer, path: &str, re: &Entry) -> Result<(), String> {
    let full = folder_path(&f.root, path);
    if through_link(&f.root, path) {
        log!("{}: {} is inside a link here; left alone", f.name(), path);
        return Ok(());
    }
    let l = f.idx.lk().entries.get(path).cloned();
    let act = decide(l.as_ref(), re);
    let tmp = match act {
        Act::Nothing => return Ok(()),
        Act::Fetch(_) if re.is_file() => Some(fetch(f, p, path, re)?),
        _ => None,
    };
    let mut ix = f.idx.lk();
    let busy = "changed here too; looking again";
    let changed_here = matches!(act, Act::Delete | Act::Fetch(_)) && !unchanged_here(&f.root, &full, l.as_ref());
    let held = changed_here && ix.entries.get(path).map(|e| e.seq) == l.as_ref().map(|e| e.seq) && f.st.lk().held.contains_key(path);
    if held && settle_held(f, &mut ix, path, &full, l.as_ref(), re, tmp.as_ref()) {
        let _ = tmp.map(fs::remove_file);
        return Ok(());
    }
    if ix.entries.get(path).map(|e| e.seq) != l.as_ref().map(|e| e.seq) || (changed_here && !held) {
        let _ = tmp.map(fs::remove_file);
        return Err(busy.into());
    }
    match act {
        Act::Record => ix.take_remote(path, re, 0),
        Act::Merge => ix.merge_vv(path, &re.vv),
        Act::Delete => match aside(f, &full, l.as_ref().unwrap()).and_then(|kept| remove(&full, l.as_ref().unwrap()).map(|_| kept)) {
            Ok(kept) => {
                ix.take_remote(path, re, 0);
                if let Some(l) = l.as_ref().filter(|e| e.hash != "dir") {
                    f.note_full("deleted", path, &re.by, if kept { &l.hash } else { "" }, &l.by, &re.agent);
                }
            }
            // A folder that still has things in it here: they are newer than the deletion, so it is
            // kept, and said again so the others keep (or bring back) it too.
            Err(_) if re.deleted && l.as_ref().is_some_and(|e| e.hash == "dir") && full.is_dir() => {
                let me = app().me();
                ix.merge_vv(path, &re.vv);
                ix.local_change(&me, path, 0, 0, "dir".into(), false);
            }
            Err(e) => return Err(format!("cannot delete: {}", e)),
        },
        Act::Fetch(mut conflict) => {
            // The version here that this one replaces is put aside, never lost: a save from a
            // program that still showed the old text replaces someone's work without any clash.
            let me = app().me();
            if held {
                conflict = false; // what was here is already put aside
            }
            if let (true, Some(l), Some(theirs)) = (conflict, l.as_ref().filter(|e| !e.deleted && e.is_file()), tmp.as_ref()) {
                // Changed apart: when the two touched different lines, both changes are kept in one file.
                if try_merge(f, &mut ix, path, &full, l, re, theirs) {
                    let _ = fs::remove_file(theirs);
                    return Ok(());
                }
                // A real clash. The copy beside the file is made by the laptop whose version it
                // is; any other laptop that still had that version just puts it aside.
                if l.by != me {
                    conflict = false;
                }
            }
            let old = l.as_ref().filter(|e| !conflict && tmp.is_some() && !e.deleted && e.is_file() && full.is_file());
            let mut kept = false;
            if let Some(old) = old {
                match aside(f, &full, old) {
                    Ok(k) => kept = k,
                    Err(e) => {
                        let _ = tmp.map(fs::remove_file);
                        return Err(format!("cannot write (open in another program?): {}", e));
                    }
                }
                // Saved here in the instant since it was checked: that save stays, beside the new one.
                let now_there = f.kept_dir.join(&old.hash);
                if kept && !fs::metadata(&now_there).is_ok_and(|m| m.len() == old.size && mtime(&m) == old.mtime) {
                    let copy = conflict_name(&full, &app().cfg().device_name);
                    if fs::rename(&now_there, &copy).is_err() {
                        let _ = fs::copy(&now_there, &copy);
                    }
                    (kept, conflict) = (false, true);
                } else if kept {
                    f.stamp_kept(&old.hash);
                }
            }
            let renamed_aside = conflict && old.is_none();
            let copy = conflict_name(&full, &app().cfg().device_name);
            let put = || -> io::Result<()> {
                fs::create_dir_all(full.parent().unwrap())?;
                if renamed_aside {
                    fs::rename(&full, &copy)?;
                }
                match (&tmp, re.hash.strip_prefix("link:")) {
                    (Some(tmp), _) => fs::rename(tmp, &full),
                    (None, Some(target)) => make_link(target, &full),
                    (None, None) => fs::create_dir_all(&full),
                }
            };
            if let Err(e) = put() {
                let _ = tmp.map(fs::remove_file);
                if let Some(old) = old.filter(|_| kept) {
                    let _ =
                        fs::rename(f.kept_dir.join(&old.hash), &full).or_else(|_| fs::copy(f.kept_dir.join(&old.hash), &full).map(|_| ()));
                }
                return Err(format!("cannot write (open in another program?): {}", e));
            }
            #[cfg(unix)]
            if re.is_file() && re.exec {
                let _ = fs::set_permissions(&full, std::os::unix::fs::PermissionsExt::from_mode(0o755));
            }
            let mt = if re.is_file() { fs::metadata(&full).map_or(re.mtime, |m| mtime(&m)) } else { 0 };
            ix.take_remote(path, re, mt);
            // The copy is entered at once with the line of versions it came from and the file it
            // belongs to, so any laptop can show the two side by side from what both started with.
            if let (true, Some(l)) = (renamed_aside, l.as_ref().filter(|e| !e.deleted && e.is_file())) {
                let rel =
                    format!("{}{}", path.rfind('/').map_or("", |i| &path[..=i]), copy.file_name().unwrap_or_default().to_string_lossy());
                let mt = fs::metadata(&copy).map_or(l.mtime, |m| mtime(&m));
                ix.local_change(&me, &rel, l.size, mt, l.hash.clone(), false);
                if let Some(e) = ix.entries.get_mut(&rel) {
                    (e.anc, e.of, e.exec) = (l.anc.clone(), path.to_string(), l.exec);
                }
            }
            if re.is_file() {
                let (hash, over) = old.filter(|_| kept).map_or(("", ""), |o| (o.hash.as_str(), o.by.as_str()));
                f.note_full(if conflict { "conflict" } else { "got" }, path, &re.by, hash, over, &re.agent);
            }
        }
        Act::Nothing => {}
    }
    Ok(())
}

/// Puts the file here aside before another laptop's version or deletion takes its place. Ok(false)
/// for what is not a file (nothing to keep) or when it could only be left where it is.
fn aside(f: &Folder, full: &Path, old: &Entry) -> io::Result<bool> {
    if old.deleted || !old.is_file() || !full.is_file() {
        return Ok(false);
    }
    match f.keep(full, &old.hash) {
        true => Ok(true),
        // Still there and not movable: open in a program (Windows), so it is tried again.
        false if full.exists() => Err(io::Error::other("the file is in use")),
        false => Ok(false),
    }
}

/// Gets the file into the folder's scratch space: from a file here with the same content when there
/// is one (a move or a copy), otherwise from the other laptop. Its hash is checked either way.
fn fetch(f: &Folder, p: &Peer, path: &str, re: &Entry) -> Result<PathBuf, String> {
    let scratch = f.root.join(SCRATCH);
    if !scratch.exists() {
        fs::create_dir_all(&scratch).map_err(|e| e.to_string())?;
        #[cfg(windows)]
        let _ = crate::quiet("attrib").arg("+h").arg(&scratch).status();
    }
    f.st.lk().current = path.to_string();
    let tmp = scratch.join(format!("{}.part", hex(&random(8))));
    let local = f
        .idx
        .lk()
        .entries
        .iter()
        .find(|(q, e)| !e.deleted && e.hash == re.hash && *q != path && unchanged_here(&f.root, &folder_path(&f.root, q), Some(e)))
        .map(|(q, _)| folder_path(&f.root, q));
    let got = File::create(&tmp).and_then(|mut out| match &local {
        Some(src) => hash_copy(&mut File::open(src)?, Some(&mut out), None),
        None => {
            let target = format!("/p/{}/file?path={}&hash={}", f.id, url_encode(path), re.hash);
            let r = net::request_sealed("GET", p.addr, &target, &sign(f, &target), Duration::from_secs(60), &f.enc_key())?;
            if r.status != 200 {
                return Err(io::Error::other(format!("{} does not have this version now", p.name)));
            }
            if !r.sealed && f.idx.lk().sealed.contains(&p.id) {
                return Err(io::Error::other("sent without encryption; not taken"));
            }
            hash_copy(&mut { r.body }, Some(&mut out), r.len)
        }
    });
    let res = match got {
        Ok(h) if h == re.hash => {
            if re.size <= crate::store::MERGE_MAX {
                if let Ok(bytes) = fs::read(&tmp) {
                    f.stash(&h, &bytes);
                }
            }
            File::options()
                .write(true)
                .open(&tmp)
                .and_then(|t| t.set_modified(UNIX_EPOCH + Duration::from_millis(re.mtime.max(0) as u64)))
                .map_err(|e| e.to_string())
        }
        Ok(_) => Err("changed while it was sent; again".into()),
        Err(e) => Err(e.to_string()),
    };
    res.map(|_| tmp.clone()).inspect_err(|_| drop(fs::remove_file(&tmp)))
}

fn conflict_name(full: &Path, me: &str) -> PathBuf {
    let stem = full.file_stem().unwrap_or_default().to_string_lossy();
    let ext = full.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let who: String = me.chars().filter(|c| !"\\/:*?\"<>|".contains(*c)).collect();
    (1..)
        .map(|n| full.with_file_name(format!("{} ({}'s copy{}){}", stem, who, if n == 1 { String::new() } else { format!(" {}", n) }, ext)))
        .find(|c| !c.exists())
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Vv;

    #[test]
    fn globs_and_rules() {
        for (p, s, want) in [
            ("*.log", "a.log", true),
            ("*.log", "a/b.log", false),
            ("**/x", "a/b/x", true),
            ("**/x", "x", true),
            ("a/**", "a/b/c", true),
            ("a/**/c", "a/c", true),
            ("a/**/c", "a/b/d/c", true),
            ("[ab].txt", "b.txt", true),
            ("[!ab].txt", "b.txt", false),
            ("[a-c]x", "Bx", true),
            ("file?.txt", "file1.txt", true),
            ("~$*", "~$Doc.docx", true),
        ] {
            assert_eq!(glob(p.as_bytes(), s.as_bytes()), want, "{} {}", p, s);
        }
        let dir = std::env::temp_dir().join(format!("fsync-ign-{}", std::process::id()));
        fs::create_dir_all(dir.join("web/x")).unwrap();
        fs::write(dir.join(".gitignore"), "node_modules/\n*.log\n!keep.log\n/build\ndocs/*.tmp\n").unwrap();
        fs::write(dir.join("web/.gitignore"), "*.tmp\n/local\n!important.log\n").unwrap();
        let (mut r, mut items, mut bad) = (Vec::new(), Vec::new(), Vec::new());
        walk(&dir, "", &mut r, &mut items, &mut bad, &mut Vec::new());
        assert!(ignored(&r, "node_modules", true) && !ignored(&r, "node_modules", false));
        assert!(ignored(&r, "x/y.log", false) && !ignored(&r, "keep.log", false));
        assert!(ignored(&r, "build", true) && !ignored(&r, "src/build", true));
        assert!(ignored(&r, "docs/a.tmp", false) && ignored(&r, ".git", true) && ignored(&r, "a/Thumbs.db", false));
        assert!(ignored_path(&r, "node_modules/x/a.js") && !ignored_path(&r, "src/main.rs"));
        // A .gitignore in a folder holds below it only, and over the ones above.
        assert!(ignored(&r, "web/a.tmp", false) && ignored(&r, "web/x/b.tmp", false) && !ignored(&r, "a.tmp", false));
        assert!(ignored(&r, "web/local", true) && !ignored(&r, "web/x/local", true) && !ignored(&r, "local", true));
        assert!(!ignored(&r, "web/important.log", false) && ignored(&r, "important.log", false));
        assert!(items.iter().any(|i| i.path == "web/x" && i.hash.as_deref() == Some("dir")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn orders_and_paths() {
        let vv = |p: &[(&str, u64)]| p.iter().map(|(k, v)| (k.to_string(), *v)).collect::<Vv>();
        assert_eq!(order(&vv(&[("a", 1)]), &vv(&[("a", 1)])), Order::Equal);
        assert_eq!(order(&vv(&[("a", 2)]), &vv(&[("a", 1)])), Order::After);
        assert_eq!(order(&vv(&[("a", 1)]), &vv(&[("a", 1), ("b", 1)])), Order::Before);
        assert_eq!(order(&vv(&[("a", 2)]), &vv(&[("a", 1), ("b", 1)])), Order::Apart);
        assert!(safe_path("a/b.txt"));
        for bad in ["../x", "a/../../x", "/etc/passwd", "C:/x", "a\\b", "a//b"] {
            assert!(!safe_path(bad), "{}", bad);
        }
    }
}
