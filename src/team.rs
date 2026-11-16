//! Not breaking each other's work: a check (the project's tests, say) that one laptop runs after
//! changes settle and everyone sees the result of, and checkpoints ("everything works now") that
//! the whole folder can be taken back to. Both are kept as files under .githost/, so they travel
//! like everything else.

use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::store::{app, safe_path, Entry, Folder};
use crate::sync::SCRATCH;
use crate::Lk;
use crate::{folder_path, hex, log, now_ms, random};

pub const CHECKS: &str = ".githost/check/";
pub const POINTS: &str = ".githost/checkpoints/";

fn laptop_file() -> String {
    let name = app().cfg().device_name.clone();
    let s: String = name.chars().map(|c| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '-' }).collect();
    if s.trim_matches(['.', '-']).is_empty() {
        "laptop".into()
    } else {
        s
    }
}

/// A small file under .githost/ read through the folder's cache: from disk once, and again only
/// when its content has changed. `make` turns its bytes into what is kept.
pub fn cached(f: &Folder, path: &str, hash: &str, make: impl FnOnce(&[u8]) -> String) -> String {
    let mut cache = f.board_cache.lk();
    match cache.get(path) {
        Some((h, text)) if h == hash => text.clone(),
        _ => {
            let text = std::fs::read(folder_path(&f.root, path)).map(|b| make(&b)).unwrap_or_default();
            cache.insert(path.to_string(), (hash.to_string(), text.clone()));
            text
        }
    }
}

fn under(f: &Folder, prefix: &str) -> Vec<(String, Entry)> {
    let ix = f.idx.lk();
    ix.entries
        .range(prefix.to_string()..)
        .take_while(|(p, _)| p.starts_with(prefix))
        .filter(|(_, e)| !e.deleted && e.is_file())
        .map(|(p, e)| (p.clone(), e.clone()))
        .collect()
}

/// The number the project's own files were last changed at (the scratchpad does not count, or
/// writing a result would call for another run).
fn content_seq(f: &Folder) -> u64 {
    f.idx.lk().entries.iter().filter(|(p, _)| !p.starts_with(".githost/")).map(|(_, e)| e.seq).max().unwrap_or(0)
}

/// Runs this laptop's check for a folder whenever its files have changed and then been still for
/// a few seconds, and writes the result where every laptop sees it.
pub fn run(f: Arc<Folder>) {
    let (mut ran_at, mut seen, mut still_since, mut passed_at) = (content_seq(&f), 0, now_ms(), None::<u64>);
    while !f.gone() {
        std::thread::sleep(Duration::from_secs(2));
        let cmd = app().cfg().folders.iter().find(|x| x.id == f.id).map(|x| x.check.clone()).unwrap_or_default();
        if cmd.trim().is_empty() {
            (ran_at, passed_at) = (content_seq(&f), None);
            continue;
        }
        let seq = content_seq(&f);
        if seq != seen {
            (seen, still_since) = (seq, now_ms());
        }
        // The first run is at once (so the light is not blank); later ones when something changed.
        let first = passed_at.is_none() && !f.st.lk().check_ran;
        if !(first || (seq != ran_at && now_ms() - still_since >= 4000)) {
            continue;
        }
        ran_at = seq;
        let since = passed_at.unwrap_or(seq);
        crate::guarded("check", || {
            f.st.lk().check_running = true;
            let r = run_once(&f, &cmd);
            let mut st = f.st.lk();
            (st.check_running, st.check_ran) = (false, true);
            drop(st);
            let Some((ok, code, secs, output)) = r else { return };
            if ok {
                passed_at = Some(seq);
            } else if passed_at.is_none() {
                passed_at = Some(since);
            }
            // What changed since it last passed, and who changed it: where to look.
            let a = app();
            let changed: Vec<Value> = match ok {
                true => vec![],
                false => {
                    let ix = f.idx.lk();
                    let mut v: Vec<(&String, &Entry)> =
                        ix.entries.iter().filter(|(p, e)| e.seq > since && !p.starts_with(".githost/") && e.hash != "dir").collect();
                    v.sort_by_key(|(_, e)| std::cmp::Reverse(e.seq));
                    v.iter()
                        .take(30)
                        .map(|(p, e)| json!({"path": p, "who": a.name_of(&e.by), "agent": e.agent, "deleted": e.deleted}))
                        .collect()
                }
            };
            let result = json!({"ok": ok, "code": code, "at": now_ms(), "secs": secs, "cmd": cmd, "output": output, "changed": changed});
            let full = folder_path(&f.root, &format!("{}{}.json", CHECKS, laptop_file()));
            full.parent().map(std::fs::create_dir_all);
            let _ = std::fs::write(full, serde_json::to_vec(&result).unwrap());
            log!("{}: check {} in {} s", f.name(), if ok { "passed" } else { "failed" }, secs);
        });
    }
}

/// The command, through the system's shell, in the folder, with up to 15 minutes to finish.
/// Returns whether it passed, its exit code, how long it took and the end of what it printed.
fn run_once(f: &Folder, cmd: &str) -> Option<(bool, i32, u64, String)> {
    let scratch = f.root.join(SCRATCH);
    std::fs::create_dir_all(&scratch).ok()?;
    let out_path = scratch.join(format!("check-{}.out", hex(&random(4))));
    let out = std::fs::File::create(&out_path).ok()?;
    // Windows' shell takes the command as typed only when handed to it whole, between one pair of
    // quotes that /S tells it to take off.
    #[cfg(windows)]
    let mut c = {
        let mut c = crate::quiet("cmd");
        std::os::windows::process::CommandExt::raw_arg(c.arg("/S").arg("/C"), format!("\"{}\"", cmd));
        c
    };
    #[cfg(not(windows))]
    let mut c = {
        let mut c = crate::quiet("sh");
        c.arg("-c").arg(cmd);
        c
    };
    c.current_dir(&f.root).stdin(Stdio::null()).stdout(out.try_clone().ok()?).stderr(out);
    let started = now_ms();
    let mut child = c.spawn().ok()?;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if f.gone() || now_ms() - started > 15 * 60 * 1000 => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(_) => break None,
        }
    };
    let bytes = std::fs::read(&out_path).unwrap_or_default();
    let _ = std::fs::remove_file(&out_path);
    let tail = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(6000)..]).into_owned();
    let secs = (now_ms() - started) / 1000;
    Some(match status {
        Some(s) => (s.success(), s.code().unwrap_or(-1), secs, tail),
        None => (false, -1, secs, format!("{}\n(stopped: it ran longer than 15 minutes)", tail)),
    })
}

/// Every laptop's latest check result, for the window and the command.
pub fn checks(f: &Folder) -> Vec<Value> {
    let (a, me) = (app(), app().me());
    under(f, CHECKS)
        .iter()
        .filter(|(p, e)| p.ends_with(".json") && e.size < 64 * 1024)
        .filter_map(|(p, e)| {
            let mut v: Value = serde_json::from_str(&cached(f, p, &e.hash, |b| String::from_utf8_lossy(b).into_owned())).ok()?;
            (v["who"], v["mine"]) = (json!(a.name_of(&e.by)), json!(e.by == me));
            Some(v)
        })
        .collect()
}

/// Marks the folder as it is now: every file's name and content hash, kept as one small file that
/// travels to every laptop. Each laptop that has those contents keeps them for as long as the
/// checkpoint exists.
pub fn checkpoint(f: &Folder, name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Give it a name, like \"login works\"".into());
    }
    let files: Vec<Value> = f
        .idx
        .lk()
        .entries
        .iter()
        .filter(|(p, e)| !e.deleted && e.is_file() && !p.starts_with(".githost/"))
        .map(|(p, e)| json!({"p": p, "h": e.hash, "x": e.exec}))
        .collect();
    if files.is_empty() {
        return Err("There are no files to mark yet".into());
    }
    let n = files.len();
    let rel = format!("{}{}-{}.json", POINTS, now_ms(), laptop_file());
    let full = folder_path(&f.root, &rel);
    full.parent().map(std::fs::create_dir_all);
    let manifest = json!({"name": name, "at": now_ms(), "files": files});
    keep_contents(f, &manifest);
    std::fs::write(full, serde_json::to_vec(&manifest).unwrap()).map_err(|e| e.to_string())?;
    // This laptop's own older ones go once there are more than twenty of them.
    let me = app().me();
    let mine: Vec<String> = under(f, POINTS).into_iter().filter(|(_, e)| e.by == me).map(|(p, _)| p).collect();
    for p in mine.iter().rev().skip(19) {
        let _ = std::fs::remove_file(folder_path(&f.root, p));
    }
    Ok(format!("Marked \"{}\": {} file{}", name, n, if n == 1 { "" } else { "s" }))
}

/// Keeps the content of every file a checkpoint names that is here, unchanged, right now.
fn keep_contents(f: &Folder, manifest: &Value) {
    let now: std::collections::HashMap<String, Entry> =
        f.idx.lk().entries.iter().filter(|(_, e)| !e.deleted && e.is_file()).map(|(p, e)| (p.clone(), e.clone())).collect();
    for x in manifest["files"].as_array().into_iter().flatten() {
        let (Some(p), Some(h)) = (x["p"].as_str(), x["h"].as_str()) else { continue };
        let full = folder_path(&f.root, p);
        let here = now
            .get(p)
            .is_some_and(|e| e.hash == h && std::fs::metadata(&full).is_ok_and(|m| m.len() == e.size && crate::mtime(&m) == e.mtime));
        if here && f.base(h).is_none() && std::fs::create_dir_all(&f.base_dir).is_ok() {
            let _ = std::fs::copy(&full, f.base_dir.join(h));
        }
    }
}

/// Once per checkpoint that arrives from another laptop: its contents kept here too.
pub fn keep_new_checkpoints(f: &Folder) {
    for (p, e) in under(f, POINTS) {
        if f.points_seen.lk().insert(e.hash.clone()) {
            if let Ok(m) =
                std::fs::read(folder_path(&f.root, &p)).map_err(|_| ()).and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|_| ()))
            {
                keep_contents(f, &m);
            }
        }
    }
}

/// The content hashes checkpoints hold on to (never dropped from the kept texts).
pub fn pinned(f: &Folder) -> HashSet<String> {
    let mut all = HashSet::new();
    for (p, _) in under(f, POINTS) {
        if let Ok(m) =
            std::fs::read(folder_path(&f.root, &p)).map_err(|_| ()).and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|_| ()))
        {
            all.extend(m["files"].as_array().into_iter().flatten().filter_map(|x| x["h"].as_str().map(String::from)));
        }
    }
    all
}

pub fn checkpoints(f: &Folder) -> Vec<Value> {
    let (a, me) = (app(), app().me());
    let mut v: Vec<Value> = under(f, POINTS)
        .iter()
        .filter(|(p, _)| p.ends_with(".json"))
        .filter_map(|(p, e)| {
            // Only the name, the time and how many files are kept in the cache, not the whole list.
            let short = cached(f, p, &e.hash, |b| {
                serde_json::from_slice::<Value>(b)
                    .map(|m| json!({"name": m["name"], "at": m["at"], "n": m["files"].as_array().map_or(0, Vec::len)}).to_string())
                    .unwrap_or_default()
            });
            let mut s: Value = serde_json::from_str(&short).ok()?;
            (s["id"], s["who"], s["mine"]) = (json!(p), json!(a.name_of(&e.by)), json!(e.by == me));
            Some(s)
        })
        .collect();
    v.sort_by_key(|x| std::cmp::Reverse(x["at"].as_u64().unwrap_or(0)));
    v
}

/// Takes the folder back to a checkpoint: every file that differs gets the content it had then,
/// and files made since are put aside. What is replaced or removed is kept (it can be brought
/// back from History), and the others take it all as changes made here. Files someone else has
/// claimed are left alone.
pub fn rollback(f: &Folder, id: &str) -> Result<String, String> {
    if !id.starts_with(POINTS) || !safe_path(id) {
        return Err("No such checkpoint".into());
    }
    let m: Value = std::fs::read(folder_path(&f.root, id))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("That checkpoint is not here any more")?;
    let me = app().me();
    let claims = f.st.lk().claims.clone();
    let claimed = |p: &str| crate::store::owner(&claims, p).is_some_and(|c| c.by != me);
    let now: std::collections::HashMap<String, Entry> = f
        .idx
        .lk()
        .entries
        .iter()
        .filter(|(p, e)| !e.deleted && e.is_file() && !p.starts_with(".githost/"))
        .map(|(p, e)| (p.clone(), e.clone()))
        .collect();
    let then: std::collections::HashMap<&str, (&str, bool)> =
        m["files"].as_array().into_iter().flatten().filter_map(|x| Some((x["p"].as_str()?, (x["h"].as_str()?, x["x"] == true)))).collect();
    let scratch = f.root.join(SCRATCH);
    std::fs::create_dir_all(&scratch).map_err(|e| e.to_string())?;
    let (mut back, mut gone, mut left, mut missing) = (0, 0, Vec::new(), Vec::new());
    let aside = |full: &Path, e: &Entry| {
        if f.keep(full, &e.hash) {
            f.stamp_kept(&e.hash);
        }
    };
    for (p, (h, exec)) in &then {
        if !safe_path(p) || now.get(*p).is_some_and(|e| e.hash == *h) {
            continue;
        }
        if claimed(p) {
            left.push(p.to_string());
            continue;
        }
        let Some(blob) = f.base(h) else {
            missing.push(p.to_string());
            continue;
        };
        let (full, tmp) = (folder_path(&f.root, p), scratch.join(format!("{}.back", hex(&random(8)))));
        if std::fs::copy(&blob, &tmp).is_err() {
            missing.push(p.to_string());
            continue;
        }
        if let Some(e) = now.get(*p).filter(|_| full.is_file()) {
            aside(&full, e);
        }
        full.parent().map(std::fs::create_dir_all);
        if std::fs::rename(&tmp, &full).is_err() {
            let _ = std::fs::remove_file(&tmp);
            missing.push(p.to_string());
            continue;
        }
        if let Ok(file) = std::fs::File::options().write(true).open(&full) {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
        #[cfg(unix)]
        if *exec {
            let _ = std::fs::set_permissions(&full, std::os::unix::fs::PermissionsExt::from_mode(0o755));
        }
        let _ = exec;
        back += 1;
    }
    for (p, e) in now.iter().filter(|(p, _)| !then.contains_key(p.as_str())) {
        if claimed(p) {
            left.push(p.clone());
            continue;
        }
        let full = folder_path(&f.root, p);
        if full.is_file() {
            aside(&full, e);
            let _ = std::fs::remove_file(&full);
            gone += 1;
        }
    }
    let name = m["name"].as_str().unwrap_or("");
    f.note("rolled back", name, &me);
    let mut out =
        format!("Back at \"{}\": {} file{} restored, {} made since put aside.", name, back, if back == 1 { "" } else { "s" }, gone);
    if !left.is_empty() {
        out += &format!(" Left alone (claimed by someone else): {}.", left.join(", "));
    }
    if !missing.is_empty() {
        out += &format!(" Not kept on this laptop, so not restored: {}.", missing.join(", "));
    }
    Ok(out)
}
