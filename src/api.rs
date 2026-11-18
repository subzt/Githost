//! What the server answers: the app's own window (from this laptop only), and other laptops (only
//! with requests signed with the folder's code). Also the window itself and the folder picker.

use crate::Lk;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::{json, Value};

use crate::net::{self, Req, Resp, APP_TAG};
use crate::store::{app, safe_path, Folder, FolderCfg};
use crate::{folder_path, git, log, mtime, now_ms, pair, quiet, sync};

pub fn handle(req: &Req) -> Resp {
    if let Some(rest) = req.path.strip_prefix("/p/") {
        return peer(req, rest);
    }
    let host = req.header("Host");
    if !req.remote.ip().is_loopback()
        || ![format!("127.0.0.1:{}", app().port), format!("localhost:{}", app().port)].iter().any(|h| h == host)
    {
        return Resp::err(403, "only this laptop's own window");
    }
    if req.method == "POST" && req.header("X-FS") != "1" {
        return Resp::err(403, "not from the app");
    }
    let s = |k: &str| req.body[k].as_str().unwrap_or("").to_string();
    let done = |r: Result<String, String>| r.map_or_else(|e| Resp::err(400, e), |m| Resp::Json(200, json!({"ok": true, "message": m})));
    let ok = || Resp::Json(200, json!({"ok": true}));
    let c = || app().cfg();
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => return Resp::Page(include_str!("ui.html")),
        ("GET", "/api/ping") => return Resp::Json(200, json!({"app": APP_TAG, "version": env!("CARGO_PKG_VERSION")})),
        ("GET", "/api/state") => return Resp::Json(200, state()),
        ("GET", "/api/setup") => return Resp::Json(200, crate::setup::state()),
        ("POST", "/api/setup/fix") => return done(crate::setup::fix(&s("what"))),
        ("POST", "/api/setup/autostart") => return done(crate::setup::set_autostart_now(req.body["on"] == true).map(|_| "Saved".into())),
        ("POST", "/api/cli") => {
            let args: Vec<String> =
                req.body["args"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(String::from)).collect();
            return done(cli(&s("cwd"), &args, s("agent").trim()));
        }
        ("POST", "/api/setup/cancel") => {
            crate::setup::cancel();
            return ok();
        }
        ("POST", "/api/folders/new") => return done(add_folder(FolderCfg::new(&s("path")))),
        ("POST", "/api/folders/join") => return done(pair::join(&s("code"), &s("path"))),
        ("POST", "/api/folders/remove") => {
            let mut cfg = c();
            cfg.folders.retain(|f| f.id != s("id"));
            app().save(&cfg);
            drop(cfg);
            app().close_folder(&s("id"));
            return ok();
        }
        ("POST", "/api/pick") => {
            return pick_folder(&s("title")).map_or_else(|e| Resp::err(500, e), |p| Resp::Json(200, json!({"path": p})))
        }
        ("POST", "/api/open-url")
            if ["https://github.com/", "https://git-scm.com/", "https://cli.github.com/"].iter().any(|p| s("url").starts_with(p)) =>
        {
            let _ = open::that_detached(s("url"));
            return ok();
        }
        ("POST", "/api/device") if !s("name").trim().is_empty() => {
            let mut cfg = c();
            cfg.device_name = s("name").trim().chars().take(60).collect();
            app().save(&cfg);
            return ok();
        }
        ("POST", "/api/peers/add") if !s("addr").trim().is_empty() && !s("addr").contains(['/', ' ']) => {
            let mut cfg = c();
            if !cfg.manual_peers.contains(&s("addr").trim().to_string()) {
                cfg.manual_peers.push(s("addr").trim().to_string());
                app().save(&cfg);
            }
            return ok();
        }
        ("POST", "/api/peers/remove") => {
            let mut cfg = c();
            cfg.manual_peers.retain(|m| *m != s("addr"));
            app().save(&cfg);
            return ok();
        }
        ("POST", "/api/quit") => {
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(300));
                app().all().iter().for_each(|f| f.save(&mut f.idx.lk()));
                std::process::exit(0)
            });
            return ok();
        }
        _ => {}
    }
    // The rest are about one folder.
    let Some(f) = app().folder(if req.method == "GET" { req.q("f") } else { req.body["f"].as_str().unwrap_or("") }) else {
        return Resp::err(404, "not found");
    };
    match req.path.as_str() {
        "/api/open" => drop(open::that_detached(&f.root)),
        "/api/invite" => return Resp::Json(200, pair::invite(&f.id)),
        "/api/history" => return Resp::Json(200, history(&f, req.q("path"))),
        "/api/tree" => return Resp::Json(200, tree(&f, req.q("seq"))),
        "/api/draft" => return done(draft(&f, &[s("path")], req.body["on"] == true)),
        "/api/check" => {
            let mut c = app().cfg();
            if let Some(fc) = c.folders.iter_mut().find(|x| x.id == f.id) {
                fc.check = s("cmd").trim().to_string();
                app().save(&c);
            }
            drop(c);
            // Run again with the new command, whatever the files say.
            f.st.lk().check_ran = false;
            return ok();
        }
        "/api/checkpoint" => return done(crate::team::checkpoint(&f, &s("name"))),
        "/api/rollback" => return done(crate::team::rollback(&f, &s("id"))),
        "/api/clash" => return clash(&f, req.q("copy")).map_or_else(|e| Resp::err(404, e), |v| Resp::Json(200, v)),
        "/api/clash/resolve" => return done(resolve(&f, &s("copy"), &s("text"))),
        "/api/board" => return Resp::Json(200, board(&f)),
        "/api/board/post" => return done(board_write(&f, "board", &s("text"))),
        "/api/board/now" => return done(board_write(&f, "now", &s("text"))),
        "/api/board/setup" => return done(board_setup(&f)),
        "/api/file" => return Resp::Json(200, file(&f, req.q("path"))),
        "/api/raw" => {
            let (path, full) = (req.q("path"), folder_path(&f.root, req.q("path")));
            let known = safe_path(path) && f.idx.lk().entries.get(path).is_some_and(|e| !e.deleted && e.is_file());
            return match image_type(path).filter(|_| known && full.is_file()) {
                Some(t) => Resp::Raw(full, t),
                None => Resp::err(404, "not a picture in this folder"),
            };
        }
        "/api/folders/remove-laptop" => return done(app().remove_laptop(&f.id, &s("id"))),
        "/api/folders/rekey" => {
            app().rekey(&f.id, None);
            return ok();
        }
        "/api/restore" => return done(restore(&f, &s("path"), &s("hash"))),
        "/api/git" => return Resp::Json(200, git::status(&f)),
        "/api/git/log" => return Resp::Json(200, git::log(&f)),
        "/api/git/show" => return Resp::Json(200, git::show(&f, req.q("c"))),
        "/api/git/diff" => return Resp::Json(200, git::diff(&f, req.q("c"), req.q("path"))),
        "/api/git/connect" => {
            // Kept on screen, not only in a toast: it usually needs something done first.
            let r = git::connect(&f, &s("url"), true);
            if let Err(e) = &r {
                f.git.lk().error = e.clone();
            }
            return done(r);
        }
        "/api/git/commit" => return done(git::commit(&f, &s("message"))),
        "/api/git/switch" => return done(git::switch(&f, &s("url"))),
        "/api/git/pull" => return done(git::pull(&f)),
        "/api/git/push" => return done(git::push(&f)),
        "/api/git/identity" if !s("name").trim().is_empty() && s("email").contains('@') => {
            return done(git::set_identity(&f, &s("name"), &s("email")))
        }
        "/api/git/identity" => return Resp::err(400, "A name and an email address"),
        _ => return Resp::err(404, "not found"),
    }
    ok()
}

/// Starts sharing a folder here, new or joined; gives its id.
pub fn add_folder(mut fc: FolderCfg) -> Result<String, String> {
    let p = PathBuf::from(fc.path.trim());
    if !p.is_absolute() {
        return Err("Choose a folder".into());
    }
    std::fs::create_dir_all(&p).map_err(|e| format!("Cannot use that folder: {}", e))?;
    // Windows writes canonical paths as \\?\C:\...; keep them as people write them.
    let p = p.canonicalize().map_or(p, |c| PathBuf::from(c.display().to_string().trim_start_matches(r"\\?\")));
    fc.path = p.display().to_string();
    let mut c = app().cfg();
    if c.folders.iter().any(|f| f.id == fc.id) {
        return Err("This laptop already has that folder".into());
    }
    if let Some(other) = c.folders.iter().map(|f| Path::new(&f.path)).find(|o| p.starts_with(o) || o.starts_with(&p)) {
        return Err(format!("{} is already shared, and one folder cannot be inside another", other.display()));
    }
    c.folders.push(fc.clone());
    app().save(&c);
    drop(c);
    app().open_folder(&fc);
    Ok(fc.id)
}

fn folder_json(f: &Folder) -> Value {
    let (a, peers) = (app(), net::for_folder(&f.id));
    let (files, bytes) = f.idx.lk().files_and_bytes();
    let g = f.git.lk().clone();
    let me = a.me();
    let activity: Vec<Value> = f.act.lk().iter().take(60).map(|x| event_json(f, x, &me)).collect();
    let working = working(f, &me);
    // Copies kept beside a file after a real clash, still waiting for someone to settle them.
    let clashes: Vec<Value> = {
        let ix = f.idx.lk();
        ix.entries
            .iter()
            .filter(|(_, e)| !e.deleted && !e.of.is_empty())
            .filter_map(|(p, e)| {
                ix.entries
                    .get(&e.of)
                    .filter(|o| !o.deleted && o.is_file())
                    .map(|o| json!({"copy": p, "path": e.of, "copy_by": a.name_of(&e.by), "file_by": a.name_of(&o.by)}))
            })
            .collect()
    };
    let (drafts, check_cmd) =
        a.cfg().folders.iter().find(|x| x.id == f.id).map(|x| (x.drafts.clone(), x.check.clone())).unwrap_or_default();
    let (checks, points) = (crate::team::checks(f), crate::team::checkpoints(f));
    let removed = a.cfg().folders.iter().find(|x| x.id == f.id).map(|x| x.removed.clone()).unwrap_or_default();
    let mut members: Vec<Value> = f
        .idx
        .lk()
        .members
        .keys()
        .filter(|m| !removed.contains(m))
        .map(|m| json!({"id": m, "name": a.name_of(m), "online": peers.iter().any(|p| p.id == *m)}))
        .collect();
    members.sort_by(|x, y| x["name"].as_str().cmp(&y["name"].as_str()));
    let st = f.st.lk();
    let invite = pair::invite_for(&a.pairing.lk(), &f.id).map(|i| json!({"code": i.code, "until": i.until}));
    let synced = st.pending == 0 && peers.iter().all(|p| st.synced_with.get(&p.id).is_some_and(|t| now_ms() - t < 8000));
    json!({
        "id": f.id, "name": f.name(), "path": f.root.display().to_string(), "invite": invite, "files": files, "bytes": bytes,
        "pending": st.pending, "current": st.current, "error": st.error, "synced": synced, "peers": peers.iter().map(|p| &p.name).collect::<Vec<_>>(),
        "git": {"repo": g.repo, "branch": g.branch}, "activity": activity, "working": working, "skipped": st.skipped, "unportable": st.unportable,
        "members": members,
        "clashes": clashes,
        "held": st.held.iter().map(|(p, by)| json!({"path": p, "by": if by.is_empty() { String::new() } else { a.name_of(by) }})).collect::<Vec<_>>(),
        "drafts": drafts, "checks": checks, "check_cmd": check_cmd, "check_running": st.check_running, "checkpoints": points,
        "claims": st.claims.iter().map(|c| json!({"who": a.name_of(&c.by), "mine": c.by == me, "agent": c.agent, "doing": c.doing, "files": c.files})).collect::<Vec<_>>(),
        "plain": peers.iter().filter(|p| st.plain.contains(&p.id)).map(|p| &p.name).collect::<Vec<_>>(),
    })
}

fn event_json(f: &Folder, x: &crate::store::Activity, me: &str) -> Value {
    let a = app();
    let over = if x.over.is_empty() { String::new() } else { a.name_of(&x.over) };
    json!({"at": x.at, "kind": x.kind, "path": x.path, "who": a.name_of(&x.who), "mine": x.who == me, "agent": x.agent,
           "kept": if f.kept(&x.kept).is_some() { x.kept.as_str() } else { "" }, "over": over, "over_mine": x.over == me})
}

/// Who is on which file right now: it is open in a program on their laptop (its lock file is
/// there), or they saved it in the last two minutes. A file two people are on is a clash coming.
fn working(f: &Folder, me: &str) -> Vec<Value> {
    let (a, now) = (app(), now_ms());
    let mut on: Vec<(String, String, &str, u64)> = Vec::new(); // path, laptop id, how, when
    {
        let st = f.st.lk();
        on.extend(st.open.iter().map(|p| (p.clone(), me.to_string(), "open", now)));
        for (id, (paths, at)) in st.others_open.iter().filter(|(_, (_, at))| now.saturating_sub(*at) < 10_000) {
            on.extend(paths.iter().map(|p| (p.clone(), id.clone(), "open", *at)));
        }
    }
    // Their clock stamps their saves; how far it is from this one is known from talking to them.
    let clock = f.st.lk().clock.clone();
    let here = |e: &crate::store::Entry| (e.at as i64 - clock.get(&e.by).copied().unwrap_or(0)).max(0) as u64;
    let ix = f.idx.lk();
    for (p, e) in ix.entries.iter().filter(|(p, e)| !e.deleted && e.is_file() && e.at > 0 && !p.starts_with(".githost/")) {
        let at = here(e).min(now);
        if now - at < 120_000 && !on.iter().any(|(q, id, ..)| q == p && *id == e.by) {
            on.push((p.clone(), e.by.clone(), "saved", at));
        }
    }
    drop(ix);
    on.sort();
    on.iter()
        .map(|(p, id, how, at)| {
            let others = on.iter().filter(|(q, i, ..)| q == p && i != id).count();
            json!({"path": p, "who": a.name_of(id), "mine": id == me, "how": how, "at": at, "clash": others > 0})
        })
        .collect()
}

/// Keeps changes to these files or folders on this laptop (a draft), or shares them again.
fn draft(f: &Folder, paths: &[String], on: bool) -> Result<String, String> {
    if paths.iter().any(|p| !safe_path(p)) {
        return Err("Name a file or folder in this folder".into());
    }
    let mut c = app().cfg();
    let fc = c.folders.iter_mut().find(|x| x.id == f.id).ok_or("No such folder")?;
    match (on, paths.is_empty()) {
        (true, _) => paths.iter().for_each(|p| {
            if !fc.drafts.contains(p) {
                fc.drafts.push(p.clone());
            }
        }),
        (false, true) => fc.drafts.clear(),
        (false, false) => fc.drafts.retain(|d| !paths.contains(d)),
    }
    let left = fc.drafts.clone();
    app().save(&c);
    Ok(match (on, left.is_empty()) {
        (true, _) => format!("Private on this laptop until you share: {}", left.join(", ")),
        (false, true) => "Shared. Nothing is kept private now.".into(),
        (false, false) => format!("Shared. Still private: {}", left.join(", ")),
    })
}

/// A path typed in a terminal inside a shared folder, as the folder knows it: relative to the
/// folder, with / between parts. None when it points outside the folder.
fn in_folder(root: &Path, cwd: &Path, typed: &str) -> Option<String> {
    let typed = typed.replace('\\', "/");
    // A full path is taken from the folder's top, any other from where the command was typed.
    let (mut parts, rest): (Vec<String>, String) = match Path::new(&typed).is_absolute() {
        true => (Vec::new(), Path::new(&typed).strip_prefix(root).ok()?.to_string_lossy().replace('\\', "/")),
        false => (cwd.strip_prefix(root).ok()?.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect(), typed),
    };
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()?),
            p => parts.push(p.to_string()),
        }
    }
    let rel = parts.join("/");
    safe_path(&rel).then_some(rel)
}

/// The `githost` command, for people and coding agents in a terminal inside a shared folder.
fn cli(cwd: &str, args: &[String], agent: &str) -> Result<String, String> {
    let a = app();
    let cwd = Path::new(cwd)
        .canonicalize()
        .map(|c| PathBuf::from(c.display().to_string().trim_start_matches(r"\\?\")))
        .unwrap_or_else(|_| PathBuf::from(cwd));
    let f =
        a.all().into_iter().find(|f| cwd.starts_with(&f.root)).ok_or("This is not inside a folder shared with Githost on this laptop")?;
    let me = a.me();
    let who = |c: &crate::store::Claim| if c.agent.is_empty() { a.name_of(&c.by) } else { format!("{}'s {}", a.name_of(&c.by), c.agent) };
    let (claims, held) = {
        let st = f.st.lk();
        (st.claims.clone(), st.held.clone())
    };
    let mine_file = format!("{}{}.md", NOW, file_safe(&a.cfg().device_name));
    let mut mine =
        crate::store::Claim::parse(&std::fs::read_to_string(folder_path(&f.root, &mine_file)).unwrap_or_default(), &me, now_ms());
    let save = |c: &crate::store::Claim| {
        let full = folder_path(&f.root, &mine_file);
        full.parent().map(std::fs::create_dir_all);
        std::fs::write(full, c.text()).map_err(|e| e.to_string())
    };
    // The words after the command: -m takes the next one, the rest are files.
    let (mut files, mut doing, mut i) = (Vec::new(), None, 1);
    while i < args.len() {
        match args[i].as_str() {
            "-m" | "--message" => {
                doing = args.get(i + 1).cloned();
                i += 1;
            }
            _ if args[0] == "say" || args[0] == "checkpoint" => {}
            p => files.push(in_folder(&f.root, &cwd, p).ok_or(format!("{} is not in {}", p, f.name()))?),
        }
        i += 1;
    }
    match args.first().map(String::as_str) {
        Some("claim") => {
            if files.is_empty() {
                return Err("Name the files: githost claim src/login.ts -m \"what you are doing\"".into());
            }
            // Refused whole when anyone else has any of them, saying who and what they are doing.
            let taken: Vec<String> = files
                .iter()
                .filter_map(|p| {
                    claims
                        .iter()
                        .find(|c| {
                            c.by != me
                                && (c.covers(p)
                                    || c.files
                                        .iter()
                                        .any(|x| crate::store::Claim { files: vec![p.clone()], ..Default::default() }.covers(x)))
                        })
                        .map(|c| (p, c))
                })
                .map(|(p, c)| {
                    format!("{} is claimed by {}{}", p, who(c), if c.doing.is_empty() { String::new() } else { format!(" ({})", c.doing) })
                })
                .collect();
            if !taken.is_empty() {
                return Err(format!("Not claimed. {}. Work on something else, or ask on the board: githost say \"...\"", taken.join("; ")));
            }
            for p in files {
                if !mine.covers(&p) {
                    mine.files.push(p);
                }
            }
            if let Some(d) = doing {
                mine.doing = d;
            }
            mine.agent = agent.to_string();
            save(&mine)?;
            Ok(format!("Claimed: {}. Others are kept off these until you run: githost release", mine.files.join(", ")))
        }
        Some("release") => {
            let before = mine.files.len();
            match files.is_empty() {
                true => mine.files.clear(),
                false => mine.files.retain(|x| !files.contains(x)),
            }
            if mine.files.is_empty() {
                mine.doing.clear();
            }
            save(&mine)?;
            Ok(format!(
                "Released {}. {}",
                before - mine.files.len(),
                if mine.files.is_empty() { "You hold nothing now.".to_string() } else { format!("Still yours: {}", mine.files.join(", ")) }
            ))
        }
        Some("say") => {
            let text = args[1..].join(" ");
            if text.trim().is_empty() {
                return Err("Say what? githost say \"finished the login form\"".into());
            }
            let rel = format!(
                "{}{}-{}-{}{}.md",
                BOARD,
                now_ms(),
                file_safe(&a.cfg().device_name),
                crate::hex(&crate::random(2)),
                if agent.is_empty() { String::new() } else { format!("~{}", file_safe(agent)) }
            );
            let full = folder_path(&f.root, &rel);
            full.parent().map(std::fs::create_dir_all);
            std::fs::write(full, format!("{}\n", text.trim())).map_err(|e| e.to_string())?;
            Ok("Posted on the board".into())
        }
        Some("who") => {
            let p = files.first().ok_or("Name a file: githost who src/login.ts")?;
            let mut out = Vec::new();
            match crate::store::owner(&claims, p) {
                Some(c) if c.by == me => out.push(format!("{} is yours (claimed)", p)),
                Some(c) => out.push(format!(
                    "{} is claimed by {}{}. Do not change it.",
                    p,
                    who(c),
                    if c.doing.is_empty() { String::new() } else { format!(": {}", c.doing) }
                )),
                None => out.push(format!("Nobody has claimed {}", p)),
            }
            for w in working(&f, &me).iter().filter(|w| w["path"] == p.as_str() && w["mine"] != true) {
                out.push(format!(
                    "{} {} right now",
                    w["who"].as_str().unwrap_or(""),
                    if w["how"] == "open" { "has it open" } else { "saved it" }
                ));
            }
            Ok(out.join("\n"))
        }
        Some("status") => {
            let mut out = vec![format!("{}: {}", f.name(), f.root.display())];
            let peers = net::for_folder(&f.id);
            out.push(match peers.is_empty() {
                true => "No other laptop is here right now".into(),
                false => format!("Here now: {}", peers.iter().map(|p| p.name.clone()).collect::<Vec<_>>().join(", ")),
            });
            out.push(String::new());
            out.push(if claims.is_empty() { "Nothing is claimed.".into() } else { "Claimed:".into() });
            for c in &claims {
                out.push(format!(
                    "  {}{}: {}{}",
                    if c.by == me { "you" } else { "" },
                    if c.by == me { String::new() } else { who(c) },
                    if c.files.is_empty() { "(no files)".to_string() } else { c.files.join(", ") },
                    if c.doing.is_empty() { String::new() } else { format!("  [{}]", c.doing) }
                ));
            }
            if !held.is_empty() {
                out.push(String::new());
                out.push("Changed here but NOT shared:".into());
                out.extend(held.iter().filter(|(_, by)| !by.is_empty()).map(|(p, by)| format!("  {} (claimed by {})", p, a.name_of(by))));
                out.extend(
                    held.iter().filter(|(_, by)| by.is_empty()).map(|(p, _)| format!("  {} (your draft; githost share sends it)", p)),
                );
            }
            for c in crate::team::checks(&f) {
                out.push(String::new());
                out.push(format!(
                    "Check on {}'s laptop: {} (githost check shows the output)",
                    c["who"].as_str().unwrap_or(""),
                    if c["ok"] == true { "passing" } else { "FAILING" }
                ));
            }
            let clashes: Vec<String> = f
                .idx
                .lk()
                .entries
                .iter()
                .filter(|(_, e)| !e.deleted && !e.of.is_empty())
                .map(|(p, e)| format!("  {} (the other version is {})", e.of, p))
                .collect();
            if !clashes.is_empty() {
                out.push(String::new());
                out.push("Clashes to settle (merge the copy into the file, then delete the copy):".into());
                out.extend(clashes);
            }
            let b = board(&f);
            let all = b["messages"].as_array().cloned().unwrap_or_default();
            let msgs: Vec<String> = all[all.len().saturating_sub(6)..]
                .iter()
                .map(|m| {
                    let (who, agent) = (m["who"].as_str().unwrap_or(""), m["agent"].as_str().unwrap_or(""));
                    let from = if agent.is_empty() { who.to_string() } else { format!("{}'s {}", who, agent) };
                    format!("  {}: {}", from, m["text"].as_str().unwrap_or("").lines().next().unwrap_or(""))
                })
                .collect();
            if !msgs.is_empty() {
                out.push(String::new());
                out.push("Board, newest last:".into());
                out.extend(msgs);
            }
            Ok(out.join("\n"))
        }
        Some("draft") if files.is_empty() => Err("Name the files: githost draft src/login.ts".into()),
        Some("draft") => draft(&f, &files, true),
        Some("share") => draft(&f, &files, false),
        Some("checkpoint") => crate::team::checkpoint(&f, &args[1..].join(" ")),
        Some("check") => {
            let all = crate::team::checks(&f);
            if all.is_empty() {
                return Err("No check has run for this folder yet. One is set in Githost's window, under the folder's menu: Check.".into());
            }
            let mut out = Vec::new();
            for c in &all {
                let t = |k: &str| c[k].as_str().unwrap_or("").to_string();
                out.push(format!(
                    "{} on {}'s laptop: `{}` ({} s, {} s ago)",
                    if c["ok"] == true { "PASSED" } else { "FAILED" },
                    t("who"),
                    t("cmd"),
                    c["secs"],
                    now_ms().saturating_sub(c["at"].as_u64().unwrap_or(0)) / 1000
                ));
                if c["ok"] != true {
                    let changed: Vec<String> = c["changed"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|x| format!("{} ({})", x["path"].as_str().unwrap_or(""), x["who"].as_str().unwrap_or("")))
                        .collect();
                    if !changed.is_empty() {
                        out.push(format!("Changed since it last passed: {}", changed.join(", ")));
                    }
                    out.push(t("output"));
                }
            }
            match all.iter().all(|c| c["ok"] == true) {
                true => Ok(out.join("\n")),
                false => Err(out.join("\n")),
            }
        }
        _ => Err("Try: githost help".into()),
    }
}

/// The shared scratchpad, kept as plain files in the folder so that coding agents (Codex, Claude
/// Code and the like) can read and write it as easily as people can in the window. Every message
/// is a file of its own under .githost/board/, so two laptops posting at once never touch the same
/// file; what each laptop is doing now is one file per laptop under .githost/now/. Who wrote what
/// comes from the sync itself (which laptop made the file), not from anything the file says.
const BOARD: &str = ".githost/board/";
const NOW: &str = ".githost/now/";
const RULES_FILE: &str = ".githost/AGENTS.md";
const POINTER: &str = "<!-- githost:begin -->\n## This folder is shared live (Githost)\n\nOther people and their coding agents are changing these files at the same time, on other laptops.\nBefore changing anything, read `.githost/AGENTS.md` and follow it.\n<!-- githost:end -->\n";
const RULES: &str = r#"# Working in this folder together

This folder is kept the same on several laptops by Githost: every file saved here appears on the
others about a second later, and theirs appear here. Several people, each with their own coding
agent, are working in it at the same time. These rules keep that from going wrong. They are for
agents and people alike.

## The `githost` command

Run it in a terminal anywhere inside this folder.

    githost status                         who has claimed what, clashes, newest board messages
    githost who <file>                     who has a file, and who is on it right now
    githost claim <file>... -m "doing X"   take files or folders; refused if someone has them
    githost release [<file>...]            give them back (all of yours when none is named)
    githost say "message"                  post on the board for everyone

Set `GITHOST_AGENT` to your name (Claude, Codex, ...) so the others see whose agent is talking.
If `githost` is not found, the same goes through the app on this laptop:

    curl -s -X POST -H "X-FS: 1" http://127.0.0.1:47800/api/cli \
      -d '{"cwd":"<this folder>","args":["claim","src/login.ts","-m","login form"],"agent":"Claude"}'

## Before you change anything

1. `githost status`. Read what is claimed and the last board messages.
2. `githost claim` every file you are going to change, with `-m` saying what you are doing. Claim
   a folder to take everything in it. If it is refused, someone has the file: do not change it.
   Work on something else, or ask them with `githost say`.

A claim is enforced: a change to a file someone else has claimed is held on the laptop that made
it and reaches nobody until the claim is released (and is put aside if it clashes with what the
claimer does meanwhile). So an unclaimed edit to a claimed file is wasted work.

## While you work

- Keep edits small and save whole, working files. Everyone gets every save at once, so a
  half-finished file breaks their build too.
- A file may change under you at any time. Read it again right before you edit it; never write
  back a version you read a while ago.
- Two people changing different lines of one file at the same moment are merged by Githost. The
  same lines are a clash: `githost status` lists it, and a copy named like
  `name (Laptop's copy).ext` sits beside the file. Merge the copy into the file, delete the copy,
  and say so on the board.
- New files nobody has claimed are fine to create; claim them if you will keep working on them.

## When you are done

1. `githost release`.
2. `githost say` what you changed, in which files, and anything others must now do differently
   (an interface, a schema, a shared type, a dependency).

## Git: leave it to Githost

Each laptop has its own `.git`, and Githost moves all of them together when someone presses
Commit in its window. So:

- Never run `git commit`, `push`, `pull`, `merge`, `rebase`, `reset`, `checkout`, `switch`,
  `restore`, `stash` or `clean` here. Anything that rewrites files or history on one laptop is sent
  to everyone as if you had typed it into their files.
- Reading is fine: `git status`, `git diff`, `git log`, `git show`, `git blame`.
- When a piece of work is ready, say so on the board; a person commits it from Githost.

## Build output and secrets

- Build output, dependencies and caches (`target/`, `node_modules/`, `dist/`, `.venv/`, ...) must
  be in `.gitignore`: what is ignored stays on each laptop. Add the line before you first build.
- Each laptop builds and runs tests for itself. A test may fail because someone else is midway
  through a change; check `githost status` before fixing what is not yours.
- Never put passwords, keys or tokens in any file here, the board included.

## Without the command

Everything above is plain files under `.githost/`: one file per board message in
`.githost/board/` (create a new one to post; never edit or delete one), and one file per laptop in
`.githost/now/` holding `Doing:`, `Files:` (comma separated) and `Agent:` lines, which is what a
claim is.
"#;

fn board(f: &Folder) -> Value {
    let (a, me) = (app(), app().me());
    let clock = f.st.lk().clock.clone();
    let mut found: Vec<(u64, String, String, bool, String)> = Vec::new(); // when, path, by, is a message, hash
    {
        let ix = f.idx.lk();
        for (p, e) in ix.entries.range(".githost/".to_string()..).take_while(|(p, _)| p.starts_with(".githost/")) {
            let (msg, now) = (p.starts_with(BOARD), p.starts_with(NOW));
            if (msg || now) && !e.deleted && e.is_file() && e.size <= 64 * 1024 {
                let at =
                    if e.at > 0 { (e.at as i64 - clock.get(&e.by).copied().unwrap_or(0)).max(0) as u64 } else { e.mtime.max(0) as u64 };
                found.push((at, p.clone(), e.by.clone(), msg, e.hash.clone()));
            }
        }
    }
    found.sort();
    // A message is read from disk once, and again only when its content has changed.
    let mut cache = f.board_cache.lk();
    cache.retain(|p, _| found.iter().any(|x| x.1 == *p));
    let mut read = |p: &str, hash: &str| match cache.get(p) {
        Some((h, text)) if h == hash => text.clone(),
        _ => {
            let text = std::fs::read(folder_path(&f.root, p))
                .map(|b| String::from_utf8_lossy(&b[..b.len().min(8000)]).trim().to_string())
                .unwrap_or_default();
            cache.insert(p.to_string(), (hash.to_string(), text.clone()));
            text
        }
    };
    let total = found.iter().filter(|x| x.3).count();
    let mut item = |(at, p, by, _, hash): &(u64, String, String, bool, String)| {
        // A message posted through the command by an agent has the agent's name after a ~ in its file name.
        let agent = p.rsplit('/').next().and_then(|n| n.strip_suffix(".md")).and_then(|n| n.rsplit_once('~')).map_or("", |(_, a)| a);
        json!({"at": at, "path": p, "who": a.name_of(by), "mine": *by == me, "agent": agent, "text": read(p, hash)})
    };
    let messages: Vec<Value> =
        found.iter().filter(|x| x.3).skip(total.saturating_sub(200)).map(&mut item).filter(|m| m["text"] != "").collect();
    let now: Vec<Value> = found.iter().filter(|x| !x.3).map(&mut item).filter(|m| m["text"] != "").collect();
    drop(cache);
    json!({"messages": messages, "now": now, "total": total, "rules": folder_path(&f.root, RULES_FILE).is_file(), "me_file": format!("{}{}.md", NOW, file_safe(&a.cfg().device_name))})
}

fn file_safe(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '-' }).collect();
    if s.trim_matches(['.', '-']).is_empty() {
        "laptop".into()
    } else {
        s
    }
}

/// A message from the window (a new file), or what this laptop is doing now (its one file).
fn board_write(f: &Folder, kind: &str, text: &str) -> Result<String, String> {
    let text = text.trim();
    let name = file_safe(&app().cfg().device_name);
    let rel = match kind {
        "now" => format!("{}{}.md", NOW, name),
        _ if text.is_empty() => return Err("Write something first".into()),
        _ => format!("{}{}-{}-{}.md", BOARD, now_ms(), name, crate::hex(&crate::random(2))),
    };
    let full = folder_path(&f.root, &rel);
    std::fs::create_dir_all(full.parent().unwrap()).map_err(|e| e.to_string())?;
    std::fs::write(&full, if text.is_empty() { String::new() } else { format!("{}\n", text) }).map_err(|e| e.to_string())?;
    Ok(if kind == "now" { "Saved".into() } else { "Posted".into() })
}

/// Writes the rules for working together where coding agents look for instructions: the rules
/// themselves in .githost/AGENTS.md, and a pointer to them in the folder's AGENTS.md (Codex and
/// others) and CLAUDE.md (Claude Code), added to what those already say.
fn board_setup(f: &Folder) -> Result<String, String> {
    let w = |rel: &str, text: &str| {
        let full = folder_path(&f.root, rel);
        full.parent().map(std::fs::create_dir_all);
        std::fs::write(full, text).map_err(|e| format!("{}: {}", rel, e))
    };
    w(RULES_FILE, RULES)?;
    for name in ["AGENTS.md", "CLAUDE.md"] {
        let had = std::fs::read_to_string(folder_path(&f.root, name)).unwrap_or_default();
        if !had.contains("<!-- githost:begin -->") {
            let gap = if had.is_empty() || had.ends_with("\n\n") {
                ""
            } else if had.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };
            w(name, &format!("{}{}{}", had, gap, POINTER))?;
        }
    }
    let _ = std::fs::create_dir_all(folder_path(&f.root, BOARD));
    let _ = std::fs::create_dir_all(folder_path(&f.root, NOW));
    git::keep_out_of_commits(&f.root);
    Ok("Agents that open this folder are now told how to work with the others".into())
}

/// A clash laid out for the window: the stretches the file and its copy agree on, and between
/// them the stretches where each says something else, worked out from the version both started
/// with (as git would mark them).
fn clash(f: &Folder, copy: &str) -> Result<Value, String> {
    let (ce, fe) = {
        let ix = f.idx.lk();
        let ce = ix.entries.get(copy).filter(|e| !e.deleted && !e.of.is_empty()).cloned().ok_or("That clash is settled already")?;
        let fe = ix.entries.get(&ce.of).filter(|e| !e.deleted && e.is_file()).cloned().ok_or("The file it belongs to is gone")?;
        (ce, fe)
    };
    let (file_full, copy_full) = (folder_path(&f.root, &ce.of), folder_path(&f.root, copy));
    let read = |p: &Path| {
        std::fs::read(p)
            .ok()
            .filter(|b| b.len() as u64 <= crate::store::MERGE_MAX && !b.contains(&0))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    let (Some(file_text), Some(copy_text)) = (read(&file_full), read(&copy_full)) else {
        return Err("These are not text files; open the folder and keep the one you want".into());
    };
    let scratch = f.root.join(sync::SCRATCH);
    let _ = std::fs::create_dir_all(&scratch);
    let empty = scratch.join("empty.base");
    let _ = std::fs::write(&empty, "");
    let base = crate::store::ancestor(&ce, &fe).and_then(|h| f.base(&h)).unwrap_or(empty);
    let out = quiet("git")
        .args(["merge-file", "-p", "-L", "file", "-L", "base", "-L", "copy"])
        .arg(&file_full)
        .arg(&base)
        .arg(&copy_full)
        .stdin(Stdio::null())
        .output();
    let mut sections: Vec<Value> = Vec::new();
    match out.ok().filter(|o| o.status.code().is_some_and(|c| (0..127).contains(&c))) {
        Some(o) => {
            let text = String::from_utf8_lossy(&o.stdout).into_owned();
            let (mut same, mut a, mut b, mut state) = (String::new(), String::new(), String::new(), 0);
            for line in text.split_inclusive('\n') {
                match (state, line.trim_end()) {
                    (0, "<<<<<<< file") => {
                        if !same.is_empty() {
                            sections.push(json!({"same": std::mem::take(&mut same)}));
                        }
                        state = 1;
                    }
                    (1, "=======") => state = 2,
                    (2, ">>>>>>> copy") => {
                        sections.push(json!({"file": std::mem::take(&mut a), "copy": std::mem::take(&mut b)}));
                        state = 0;
                    }
                    (0, _) => same.push_str(line),
                    (1, _) => a.push_str(line),
                    (_, _) => b.push_str(line),
                }
            }
            if !same.is_empty() {
                sections.push(json!({"same": same}));
            }
        }
        // No git here: the two whole, to choose between.
        None => sections.push(json!({"file": file_text, "copy": copy_text})),
    }
    let a = app();
    Ok(json!({"path": ce.of, "copy": copy, "sections": sections, "file_by": a.name_of(&fe.by), "copy_by": a.name_of(&ce.by)}))
}

/// Settles a clash with the text chosen in the window: it becomes the file, and the copy (and the
/// file as it was) are put aside, where they can still be brought back.
fn resolve(f: &Folder, copy: &str, text: &str) -> Result<String, String> {
    let (ce, fe) = {
        let ix = f.idx.lk();
        let ce = ix.entries.get(copy).filter(|e| !e.deleted && !e.of.is_empty()).cloned().ok_or("That clash is settled already")?;
        let fe = ix.entries.get(&ce.of).filter(|e| !e.deleted && e.is_file()).cloned().ok_or("The file it belongs to is gone")?;
        (ce, fe)
    };
    let (file_full, copy_full) = (folder_path(&f.root, &ce.of), folder_path(&f.root, copy));
    if std::fs::read(&file_full).ok().as_deref() != Some(text.as_bytes()) {
        let scratch = f.root.join(sync::SCRATCH);
        std::fs::create_dir_all(&scratch).map_err(|e| e.to_string())?;
        let tmp = scratch.join(format!("{}.resolve", crate::hex(&crate::random(8))));
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        let kept = f.keep(&file_full, &fe.hash);
        if let Err(e) = std::fs::rename(&tmp, &file_full) {
            if kept {
                let _ = std::fs::rename(f.kept_dir.join(&fe.hash), &file_full);
            }
            return Err(format!("cannot write (open in another program?): {}", e));
        }
        if kept {
            f.stamp_kept(&fe.hash);
        }
        f.note_kept("resolved", &ce.of, &app().me(), if kept { &fe.hash } else { "" }, "");
    } else {
        f.note("resolved", &ce.of, &app().me());
    }
    if f.keep(&copy_full, &ce.hash) {
        f.stamp_kept(&ce.hash);
    } else {
        let _ = std::fs::remove_file(&copy_full);
    }
    Ok(format!("Settled {}", ce.of.rsplit('/').next().unwrap_or(&ce.of)))
}

fn image_type(path: &str) -> Option<&'static str> {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        _ => return None,
    })
}

/// Everything in the folder for the window's file browser: each file and folder with who last
/// changed it and when. Nothing is sent again while the index has not moved.
fn tree(f: &Folder, seen: &str) -> Value {
    let a = app();
    let clock = f.st.lk().clock.clone();
    let ix = f.idx.lk();
    if seen.parse() == Ok(ix.seq) {
        return json!({"seq": ix.seq, "same": true});
    }
    let entries: Vec<Value> = ix
        .entries
        .iter()
        .filter(|(p, e)| !e.deleted && !p.starts_with(".githost/") && p.as_str() != ".githost")
        .map(|(p, e)| {
            let at = if e.at > 0 { (e.at as i64 - clock.get(&e.by).copied().unwrap_or(0)).max(0) } else { e.mtime };
            json!({"p": p, "d": e.hash == "dir", "l": e.hash.strip_prefix("link:"), "s": e.size, "by": a.name_of(&e.by), "at": at, "ag": e.agent})
        })
        .collect();
    json!({"seq": ix.seq, "entries": entries})
}

/// A file's text for the window (up to 1 MB of it), or what it is when it is not text.
fn file(f: &Folder, path: &str) -> Value {
    let full = folder_path(&f.root, path);
    let known = safe_path(path) && f.idx.lk().entries.get(path).is_some_and(|e| !e.deleted && e.is_file());
    let Some(md) = std::fs::metadata(&full).ok().filter(|m| known && m.is_file()) else {
        return json!({"error": "That file is not here now"});
    };
    if image_type(path).is_some() {
        return json!({"size": md.len(), "image": true});
    }
    use std::io::Read;
    let mut buf = Vec::new();
    let _ = std::fs::File::open(&full).map(|file| file.take(1 << 20).read_to_end(&mut buf));
    match String::from_utf8(buf) {
        Ok(text) if !text.contains('\0') => json!({"size": md.len(), "text": text, "cut": md.len() > 1 << 20}),
        // Cut in the middle of a letter: still text.
        Err(e) if md.len() > 1 << 20 && e.utf8_error().valid_up_to() > (1 << 20) - 8 => {
            let n = e.utf8_error().valid_up_to();
            json!({"size": md.len(), "text": String::from_utf8_lossy(&e.as_bytes()[..n]), "cut": true})
        }
        _ => json!({"size": md.len(), "binary": true}),
    }
}

/// A folder's history, newest first: all of it, or one file's (and what was at a path under it).
fn history(f: &Folder, path: &str) -> Value {
    let me = app().me();
    let under = format!("{}/", path);
    let act = f.act.lk();
    let events: Vec<Value> = act
        .iter()
        .filter(|x| x.kind != "followed" && (path.is_empty() || x.path == path || x.path.starts_with(&under)))
        .take(500)
        .map(|x| event_json(f, x, &me))
        .collect();
    json!({"events": events, "total": act.len()})
}

/// Brings back a version that was put aside. What is at the path now is put aside in turn, so this
/// can be undone the same way; the others get it as a change made here.
fn restore(f: &Folder, path: &str, hash: &str) -> Result<String, String> {
    let from = f.kept(hash).filter(|_| safe_path(path)).ok_or("That version is no longer kept on this laptop")?;
    let full = folder_path(&f.root, path);
    let scratch = f.root.join(sync::SCRATCH);
    std::fs::create_dir_all(&scratch).map_err(|e| e.to_string())?;
    let tmp = scratch.join(format!("{}.restore", hash));
    std::fs::copy(&from, &tmp).map_err(|e| e.to_string())?;
    let now = f.idx.lk().entries.get(path).filter(|e| !e.deleted && e.is_file()).cloned();
    let mut put_aside = String::new();
    if let Some(e) = now.filter(|e| full.is_file() && e.hash != hash) {
        if f.keep(&full, &e.hash) {
            f.stamp_kept(&e.hash);
            put_aside = e.hash;
        }
    }
    full.parent().map(std::fs::create_dir_all);
    std::fs::rename(&tmp, &full).map_err(|e| format!("cannot write (open in another program?): {}", e))?;
    // Its time is now, so this is the newest version everywhere.
    if let Ok(file) = std::fs::File::options().write(true).open(&full) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
    f.note_kept("restored", path, &app().me(), &put_aside, "");
    Ok(format!("Brought back {}", path.rsplit('/').next().unwrap_or(path)))
}

fn state() -> Value {
    let a = app();
    let folders = a.all();
    let mut peers: Vec<Value> = a
        .peers
        .lock()
        .unwrap()
        .values()
        .filter(|p| p.online())
        .map(|p| {
            let shared: Vec<String> = folders.iter().filter(|f| p.folders.contains(&f.id)).map(|f| f.name()).collect();
            json!({"name": p.name, "shared": shared, "others": p.folders.len() > shared.len()})
        })
        .collect();
    peers.sort_by(|x, y| x["name"].as_str().cmp(&y["name"].as_str()));
    let folders: Vec<Value> = folders.iter().map(|f| folder_json(f)).collect();
    let handles = a.handles();
    let c = a.cfg();
    json!({
        "device": {"name": c.device_name}, "handles": handles, "version": env!("CARGO_PKG_VERSION"), "folders": folders, "peers": peers, "manual": c.manual_peers,
        "addresses": net::local_v4().iter().map(|(ip, _)| ip.to_string()).collect::<Vec<_>>(),
    })
}

fn peer(req: &Req, rest: &str) -> Resp {
    let r = match rest {
        "hello" => return Resp::Json(200, net::hello(false)),
        "pair/start" => pair::start(req.q("x")),
        "pair/finish" => pair::finish(req.q("sid"), req.q("confirm")),
        _ => Err(String::new()),
    };
    if rest.starts_with("pair/") {
        return r.map_or_else(|e| Resp::err(403, e), |v| Resp::Json(200, v));
    }
    let Some((f, what)) = rest.split_once('/').and_then(|(id, what)| Some((app().folder(id)?, what))) else {
        return Resp::err(404, "no such folder");
    };
    // Asked without the folder's key, by a laptop that was just turned away: its new key, if one
    // was left for it when another laptop was removed. Only its own secret opens it.
    if what == "rekey" {
        let c = app().cfg();
        let left = c
            .folders
            .iter()
            .find(|x| x.id == f.id)
            .and_then(|fc| Some(json!({"wrapped": fc.rekeys.get(req.q("dev"))?, "removed": fc.removed})));
        return left.map_or_else(|| Resp::err(404, "nothing for this laptop"), |v| Resp::Json(200, v));
    }
    if !sync::verify(&f, req) {
        return Resp::err(403, "wrong code");
    }
    // A removed laptop that signs with the folder's present key was let back in with a new code.
    {
        let (dev, mut c) = (req.header("X-FS-Device"), app().cfg());
        if let Some(fc) = c.folders.iter_mut().find(|x| x.id == f.id).filter(|fc| fc.removed.iter().any(|r| r == dev)) {
            fc.removed.retain(|r| r != dev);
            app().save(&c);
        }
    }
    let git = git::for_peers(&f); // before the index is held, as it takes it too
    let ix = f.idx.lk();
    let resp = match what {
        "changes" => {
            let entries = ix.changes_since(req.q("since").parse().unwrap_or(0));
            let open = f.st.lk().open.clone();
            Resp::Json(
                200,
                json!({"seq": ix.seq, "entries": entries, "git": git, "open": open, "now": now_ms(), "pub": pair::device_pub()}),
            )
        }
        "file" => {
            let (path, full) = (req.q("path"), folder_path(&f.root, req.q("path")));
            let ok = safe_path(path)
                && ix
                    .entries
                    .get(path)
                    .zip(std::fs::metadata(&full).ok())
                    .is_some_and(|(e, md)| !e.deleted && e.hash == req.q("hash") && md.len() == e.size && mtime(&md) == e.mtime);
            if ok {
                Resp::File(full)
            } else {
                Resp::err(409, "changed")
            }
        }
        _ => Resp::err(404, "not found"),
    };
    // Encrypted for a laptop that asks for it (every one from 0.8 on does).
    match req.header("X-FS-Enc") {
        "1" => Resp::Sealed(f.enc_key(), Box::new(resp)),
        _ => resp,
    }
}

/// The app's window: Edge or Chrome in app mode, with no tabs or address bar and its own place on the taskbar.
pub fn open_window(port: u16) {
    let url = format!("http://127.0.0.1:{}/", port);
    let mut found: Vec<PathBuf> = ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .flat_map(|b| [r"Microsoft\Edge\Application\msedge.exe", r"Google\Chrome\Application\chrome.exe"].map(|e| Path::new(&b).join(e)))
        .collect();
    found.push(PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"));
    // Linux: any Chromium-based browser on PATH (they all take --app); otherwise the default browser.
    #[cfg(all(unix, not(target_os = "macos")))]
    found.extend(
        [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
            "microsoft-edge-stable",
            "brave",
            "brave-browser",
            "vivaldi",
            "vivaldi-stable",
        ]
        .iter()
        .filter_map(|n| on_path(n)),
    );
    let spawned = found.into_iter().find(|p| p.is_file()).map(|b| {
        std::process::Command::new(b)
            .arg(format!("--app={}", url))
            .arg(format!("--user-data-dir={}", app().data.join("window").display()))
            .args(["--window-size=1180,780", "--no-first-run", "--no-default-browser-check"])
            .stderr(Stdio::null())
            .spawn()
    });
    if !matches!(spawned, Some(Ok(_))) {
        let _ = open::that_detached(&url);
    }
}

/// The system's folder picker, in front of the app's window ("" when closed). On Windows, the modern
/// one through its COM interface; only the methods up to GetResult need their places in the table.
#[cfg(windows)]
const PICKER: &str = r#"
Add-Type -TypeDefinition @"
using System; using System.Runtime.InteropServices;
public static class P {
  [ComImport, Guid("DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7")] class D {}
  [ComImport, Guid("42f85136-db7e-439c-85f1-e4075d135fc8"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)] interface I {
    [PreserveSig] int Show(IntPtr p); void a(); void b(); void c(); void d(); void e(); void SetOptions(uint o); void GetOptions(out uint o);
    void f(); void g(); void h(); void i(); void j(); void k(); void SetTitle([MarshalAs(UnmanagedType.LPWStr)] string t); void l(); void m(); void GetResult(out S s); }
  [ComImport, Guid("43826D1E-E718-42EE-BC55-A1E261C37BFE"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)] interface S {
    void a(); void b(); void Name(uint n, [MarshalAs(UnmanagedType.LPWStr)] out string s); }
  [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
  public static string Pick(string t) {
    var d = (I)new D(); uint o; d.GetOptions(out o); d.SetOptions(o | 0x60); d.SetTitle(t);
    if (d.Show(GetForegroundWindow()) != 0) return ""; S s; d.GetResult(out s); string r; s.Name(0x80058000, out r); return r; }
}
"@
[Console]::OutputEncoding = [Text.Encoding]::UTF8
[P]::Pick($env:FS_TITLE)
"#;

/// The full path of a program on PATH, if it is there.
#[cfg(unix)]
fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
}

/// On Linux: KDE's own picker on KDE, GTK's (zenity) elsewhere, whichever of the two is installed.
#[cfg(all(unix, not(target_os = "macos")))]
fn linux_picker(title: &str) -> Result<std::process::Command, String> {
    let kde = std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.to_uppercase().contains("KDE"));
    let start = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    let kdialog = || {
        on_path("kdialog").map(|p| {
            let mut c = quiet(&p.to_string_lossy());
            c.args(["--getexistingdirectory", &start, "--title", title]);
            c
        })
    };
    let zenity = || {
        on_path("zenity").map(|p| {
            let mut c = quiet(&p.to_string_lossy());
            c.args(["--file-selection", "--directory", "--title", title]);
            c
        })
    };
    let found = if kde { kdialog().or_else(zenity) } else { zenity().or_else(kdialog) };
    found.ok_or_else(|| "Choosing a folder needs zenity or kdialog; install one of them (for example: sudo pacman -S zenity, or sudo apt install zenity)".into())
}

fn pick_folder(title: &str) -> Result<String, String> {
    #[cfg(windows)]
    let mut c = {
        let script = app().data.join("pick.ps1");
        let _ = std::fs::write(&script, PICKER);
        let mut c = quiet("powershell.exe");
        c.args(["-NoProfile", "-NonInteractive", "-STA", "-ExecutionPolicy", "Bypass", "-File"]).arg(script).env("FS_TITLE", title);
        c
    };
    #[cfg(target_os = "macos")]
    let mut c = quiet("osascript");
    #[cfg(target_os = "macos")]
    c.arg("-e").arg(format!("POSIX path of (choose folder with prompt \"{}\")", title.replace('"', "")));
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut c = linux_picker(title)?;
    match c.stdin(Stdio::null()).output() {
        // Closing the picker prints nothing, which is "" here.
        Ok(o) => Ok(String::from_utf8_lossy(&o.stdout).trim().trim_end_matches(['/', '\\']).to_string()),
        Err(e) => {
            log!("folder picker: {}", e);
            Err(format!("The folder picker did not open ({})", e))
        }
    }
}
