//! Getting a laptop ready, from the app's own window: Git and GitHub's `gh` installed, a GitHub
//! sign-in git can push with, and a firewall that lets the other laptops in. Each is checked in the
//! background and fixed with one button; the system asks for the administrator's password (pkexec
//! on Linux, UAC on Windows) only where it has to. Signing in is GitHub's own device flow through
//! `gh`: the window shows the code and opens github.com/login/device.

use crate::Lk;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use crate::store::app;
use crate::{log, now_ms, quiet};

/// The one fix under way (or the last one, with how it ended).
#[derive(Clone, Default)]
struct Task {
    what: String,
    running: bool,
    error: bool,
    message: String,
    code: String,
    at: u64,
}

static STATUS: Mutex<Option<Value>> = Mutex::new(None);
static FIREWALL: Mutex<Option<Value>> = Mutex::new(None);
static TASK: Mutex<Option<Task>> = Mutex::new(None);
/// gh while it waits for the code to be entered, so Cancel can stop it.
static SIGNIN: Mutex<Option<Child>> = Mutex::new(None);

const DEVICE_PAGE: &str = "https://github.com/login/device";
const CANCELLED: &str = "Sign-in cancelled";

/// The full path of git or gh: on PATH, or where their installers put them (a program started
/// before the install still has the old PATH). Any other program is left to the system to find.
pub fn program(name: &str) -> String {
    match name {
        "git" | "gh" => find(name).map_or_else(|| name.to_string(), |p| p.to_string_lossy().into_owned()),
        _ => name.to_string(),
    }
}

fn find(name: &str) -> Option<PathBuf> {
    let exe = if cfg!(windows) { format!("{}.exe", name) } else { name.to_string() };
    let on_path = std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(&exe)).find(|p| p.is_file()));
    on_path.or_else(|| known_places(name).into_iter().find(|p| p.is_file()))
}

#[cfg(windows)]
fn known_places(name: &str) -> Vec<PathBuf> {
    let rel: &[&str] = if name == "git" {
        &[r"Git\cmd\git.exe", r"Programs\Git\cmd\git.exe"]
    } else {
        &[r"GitHub CLI\gh.exe", r"Programs\GitHub CLI\gh.exe"]
    };
    ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .flat_map(|base| rel.iter().map(move |r| Path::new(&base).join(r)))
        .collect()
}

#[cfg(not(windows))]
fn known_places(name: &str) -> Vec<PathBuf> {
    ["/usr/bin", "/usr/local/bin", "/opt/homebrew/bin", "/home/linuxbrew/.linuxbrew/bin"].iter().map(|d| Path::new(d).join(name)).collect()
}

fn output(c: &mut Command) -> Option<(bool, String)> {
    let o = c.stdin(Stdio::null()).output().ok()?;
    Some((o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))))
}

fn git_cmd() -> Command {
    let mut c = quiet(&program("git"));
    c.env("GIT_TERMINAL_PROMPT", "0").env("GCM_INTERACTIVE", "never");
    c
}

/// The GitHub account gh is signed in with, if it is.
fn gh_login() -> Option<String> {
    let (ok, text) = output(quiet(&program("gh")).args(["auth", "status", "--hostname", "github.com"]))?;
    if !ok {
        return None;
    }
    // "Logged in to github.com account NAME (keyring)", or "... as NAME" from older versions.
    let after = text.split_once(" account ").or_else(|| text.split_once("github.com as ")).map(|(_, r)| r)?;
    Some(after.split_whitespace().next()?.trim_matches(|c: char| !c.is_alphanumeric() && c != '-').to_string())
}

/// What is installed and signed in. Cheap enough to look again every few seconds.
fn check_tools() -> Value {
    let git = find("git").is_some() && output(git_cmd().arg("--version")).is_some_and(|(ok, _)| ok);
    let gh = find("gh").is_some();
    let helpers = if git {
        output(git_cmd().args(["config", "--get-regexp", "^credential"])).map(|(_, t)| t).unwrap_or_default()
    } else {
        String::new()
    };
    let gh_helper = helpers.contains("auth git-credential");
    // Git Credential Manager (part of Git for Windows) signs in by itself on the first push.
    let manager = helpers.lines().any(|l| l.split_whitespace().nth(1).is_some_and(|h| h.contains("manager")));
    let login = if gh { gh_login() } else { None };
    let github = git && (manager || (login.is_some() && gh_helper));
    let os = if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };
    json!({"os": os, "git": git, "gh": gh, "login": login.unwrap_or_default(), "github": github, "manager": manager, "gh_helper": gh_helper, "autostart": autostart()})
}

/// Whether the firewall lets the other laptops reach this one. "ok" is null when it cannot tell.
#[cfg(all(unix, not(target_os = "macos")))]
fn check_firewall() -> Value {
    let (tcp, udp) = (app().port, app().disc_port);
    if std::fs::read_to_string("/etc/ufw/ufw.conf").is_ok_and(|c| c.lines().any(|l| l.trim() == "ENABLED=yes")) {
        let Ok(rules) = std::fs::read_to_string("/etc/ufw/user.rules") else { return json!({"kind": "ufw", "ok": null}) };
        let has = |proto: &str, port: u16| {
            rules.lines().any(|l| {
                l.starts_with("-A ufw-user-input")
                    && l.contains(&format!("-p {} ", proto))
                    && l.contains(&format!("--dport {} ", port))
                    && l.contains("ACCEPT")
            })
        };
        return json!({"kind": "ufw", "ok": has("tcp", tcp) && has("udp", udp)});
    }
    if output(quiet("firewall-cmd").arg("--state")).is_some_and(|(ok, _)| ok) {
        let open = |p: String| output(quiet("firewall-cmd").arg(format!("--query-port={}", p))).is_some_and(|(_, t)| t.trim() == "yes");
        return json!({"kind": "firewalld", "ok": open(format!("{}/tcp", tcp)) && open(format!("{}/udp", udp))});
    }
    json!({"kind": "", "ok": null})
}

#[cfg(windows)]
const FIREWALL_CHECK: &str = r#"
$p = $env:FS_EXE
$r = @(Get-NetFirewallApplicationFilter -Program $p -ErrorAction SilentlyContinue | Get-NetFirewallRule -ErrorAction SilentlyContinue |
  Where-Object { $_.Enabled -eq 'True' -and $_.Direction -eq 'Inbound' } | ForEach-Object { @{ a = $_.Action.ToString(); p = $_.Profile.ToString() } })
$n = @(Get-NetConnectionProfile -ErrorAction SilentlyContinue | ForEach-Object { $_.NetworkCategory.ToString() })
$off = @(Get-NetFirewallProfile -ErrorAction SilentlyContinue | Where-Object { $_.Enabled -eq 'False' } | ForEach-Object { $_.Name })
@{ rules = $r; nets = $n; off = $off } | ConvertTo-Json -Compress -Depth 4
"#;

/// On Windows: every network this laptop is on is covered by an allow rule for this program and by
/// no block rule (a "Cancel" on Windows' own question leaves block rules behind), or has its
/// firewall off.
#[cfg(windows)]
fn check_firewall() -> Value {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
    let script = app().data.join("firewall-check.ps1");
    let _ = std::fs::write(&script, FIREWALL_CHECK);
    let mut c = quiet("powershell.exe");
    c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"]).arg(&script).env("FS_EXE", &exe);
    let Some((true, text)) = output(&mut c) else { return json!({"kind": "windows", "ok": null}) };
    let Ok(v) = serde_json::from_str::<Value>(text.trim()) else { return json!({"kind": "windows", "ok": null}) };
    let list = |k: &str| -> Vec<Value> {
        match &v[k] {
            Value::Array(a) => a.clone(),
            Value::Null => vec![],
            x => vec![x.clone()],
        }
    };
    let s = |x: &Value| x.as_str().unwrap_or("").to_string();
    let off: Vec<String> = list("off").iter().map(s).collect();
    let rules: Vec<(String, String)> = list("rules").iter().map(|r| (s(&r["a"]), s(&r["p"]))).collect();
    let covers = |profile: &str, cat: &str| profile == "Any" || profile.split(", ").any(|p| p == cat);
    let ok = list("nets").iter().map(|n| if s(n) == "DomainAuthenticated" { "Domain".to_string() } else { s(n) }).all(|cat| {
        off.contains(&cat)
            || (rules.iter().any(|(a, p)| a == "Allow" && covers(p, &cat)) && !rules.iter().any(|(a, p)| a == "Block" && covers(p, &cat)))
    });
    json!({"kind": "windows", "ok": ok})
}

#[cfg(target_os = "macos")]
fn check_firewall() -> Value {
    json!({"kind": "", "ok": null})
}

/// Looks again now (after a fix), and every few seconds from start (the firewall less often).
pub fn refresh() {
    *STATUS.lk() = Some(check_tools());
}

fn refresh_firewall() {
    *FIREWALL.lk() = Some(check_firewall());
}

pub fn start() {
    std::thread::spawn(|| {
        for n in 0..u64::MAX {
            if !TASK.lk().as_ref().is_some_and(|t| t.running) {
                refresh();
                if n % 6 == 0 {
                    refresh_firewall();
                }
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    });
}

/// Starting with the laptop, without a window: a desktop entry on Linux, a Run key on Windows.
#[cfg(all(unix, not(target_os = "macos")))]
fn autostart_file() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("autostart/githost.desktop"))
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn autostart() -> bool {
    autostart_file().is_some_and(|p| p.is_file())
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn set_autostart(on: bool) -> Result<(), String> {
    let file = autostart_file().ok_or("No home folder")?;
    if !on {
        return std::fs::remove_file(&file).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e.to_string()) });
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(file.parent().unwrap()).map_err(|e| e.to_string())?;
    let entry = format!("[Desktop Entry]\nType=Application\nName=Githost\nComment=Keeps shared folders in sync\nExec=\"{}\" --no-window\nX-GNOME-Autostart-enabled=true\n", exe.display());
    std::fs::write(&file, entry).map_err(|e| e.to_string())
}

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
pub fn autostart() -> bool {
    output(quiet("reg").args(["query", RUN_KEY, "/v", "Githost"])).is_some_and(|(ok, _)| ok)
}

#[cfg(windows)]
pub fn set_autostart(on: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let r = match on {
        true => output(quiet("reg").args([
            "add",
            RUN_KEY,
            "/v",
            "Githost",
            "/t",
            "REG_SZ",
            "/d",
            &format!("\"{}\" --no-window", exe.display()),
            "/f",
        ])),
        false => output(quiet("reg").args(["delete", RUN_KEY, "/v", "Githost", "/f"])),
    };
    match r {
        Some((true, _)) => Ok(()),
        Some((false, _)) if !on => Ok(()),
        Some((false, t)) => Err(last_line(&t)),
        None => Err("Windows' reg tool did not start".into()),
    }
}

#[cfg(target_os = "macos")]
pub fn autostart() -> bool {
    false
}

#[cfg(target_os = "macos")]
pub fn set_autostart(_on: bool) -> Result<(), String> {
    Err("Add Githost under System Settings, General, Login Items".into())
}

/// Sets it and looks again at once, so the window shows it.
pub fn set_autostart_now(on: bool) -> Result<(), String> {
    let r = set_autostart(on);
    refresh();
    r
}

/// Makes `githost` something that can be typed in a terminal, which is how coding agents use
/// it: a link in ~/.local/bin on Linux and macOS, a one-line .cmd where Windows already looks.
pub fn install_command() {
    let Ok(exe) = std::env::current_exe() else { return };
    #[cfg(unix)]
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let (dir, link) = (home.join(".local/bin"), home.join(".local/bin/githost"));
        if std::fs::read_link(&link).ok().as_ref() != Some(&exe) && std::fs::create_dir_all(&dir).is_ok() {
            // Only ever a link of this app's own making is replaced.
            if std::fs::symlink_metadata(&link).map_or(true, |m| m.file_type().is_symlink()) {
                let _ = std::fs::remove_file(&link);
                let _ = std::os::unix::fs::symlink(&exe, &link);
            }
        }
    }
    #[cfg(windows)]
    if let Some(dir) =
        std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Microsoft").join("WindowsApps")).filter(|d| d.is_dir())
    {
        let text = format!("@\"{}\" %*\r\n", exe.display());
        if std::fs::read_to_string(dir.join("githost.cmd")).ok().as_deref() != Some(text.as_str()) {
            let _ = std::fs::write(dir.join("githost.cmd"), text);
        }
    }
}

pub fn state() -> Value {
    let mut v = STATUS.lk().clone().unwrap_or(json!({"checking": true}));

    v["firewall"] = FIREWALL.lk().clone().unwrap_or(json!({"kind": "", "ok": null}));
    v["task"] = TASK.lk().as_ref().map_or(
        Value::Null,
        |t| json!({"what": t.what, "running": t.running, "error": t.error, "message": t.message, "code": t.code, "at": t.at}),
    );
    v
}

fn say(message: &str) {
    if let Some(t) = TASK.lk().as_mut() {
        t.message = message.to_string();
    }
}

/// Starts a fix in the background; the window follows it through state().
pub fn fix(what: &str) -> Result<String, String> {
    let job: fn() -> Result<String, String> = match what {
        "github" => github,
        "firewall" => open_firewall,
        _ => return Err("Nothing to set up by that name".into()),
    };
    {
        let mut t = TASK.lk();
        if t.as_ref().is_some_and(|t| t.running) {
            return Err("Already setting something up; wait for it to finish".into());
        }
        *t = Some(Task { what: what.to_string(), running: true, message: "Starting…".into(), at: now_ms(), ..Default::default() });
    }
    std::thread::spawn(move || {
        let r = job();
        refresh();
        refresh_firewall();
        if let Err(e) = &r {
            log!("setup {}: {}", what_of(), e);
        }
        if let Some(t) = TASK.lk().as_mut() {
            let cancelled = r.as_ref().is_err_and(|e| e == CANCELLED);
            (t.running, t.error, t.code, t.at) = (false, r.is_err() && !cancelled, String::new(), now_ms());
            t.message = r.unwrap_or_else(|e| e);
        }
    });
    Ok("Started".into())
}

fn what_of() -> String {
    TASK.lk().as_ref().map(|t| t.what.clone()).unwrap_or_default()
}

pub fn cancel() {
    if let Some(mut c) = SIGNIN.lk().take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// Git, gh when it is needed, a GitHub sign-in git pushes with, and a name and email on commits.
fn github() -> Result<String, String> {
    if find("git").is_none() {
        say("Installing Git…");
        install("git")?;
    }
    let tools = check_tools();
    if tools["manager"] == true {
        identity_from_gh();
        return Ok("Git is ready. GitHub asks you to sign in the first time you push.".into());
    }
    if find("gh").is_none() {
        say("Installing GitHub CLI…");
        install("gh")?;
    }
    if gh_login().is_none() {
        signin()?;
    }
    say("Letting git use the sign-in…");
    match output(quiet(&program("gh")).args(["auth", "setup-git", "--hostname", "github.com"])) {
        Some((true, _)) => {}
        Some((false, t)) => return Err(format!("Signed in, but git could not be set up to use it: {}", t.trim())),
        None => return Err("GitHub CLI did not start".into()),
    }
    identity_from_gh();
    Ok(format!("Signed in to GitHub as {}", gh_login().unwrap_or_default()))
}

/// The commit name and email from the GitHub account, when this laptop has none yet: GitHub's
/// private no-reply address, which still shows the commits as the account's.
fn identity_from_gh() {
    let get = |k: &str| output(git_cmd().args(["config", "--global", k])).map(|(_, t)| t.trim().to_string()).unwrap_or_default();
    let (name, email) = (get("user.name"), get("user.email"));
    if !name.is_empty() && !email.is_empty() || find("gh").is_none() {
        return;
    }
    let Some((true, t)) = output(quiet(&program("gh")).args(["api", "user", "--jq", r#""\(.id)\t\(.login)\t\(.name // "")""#])) else {
        return;
    };
    let mut p = t.trim().split('\t');
    let (Some(id), Some(login)) = (p.next(), p.next()) else { return };
    let full = p.next().filter(|n| !n.trim().is_empty()).unwrap_or(login);
    if name.is_empty() {
        let _ = output(git_cmd().args(["config", "--global", "user.name", full]));
    }
    if email.is_empty() {
        let _ = output(git_cmd().args(["config", "--global", "user.email", &format!("{}+{}@users.noreply.github.com", id, login)]));
    }
}

/// gh's device sign-in: it prints the code, the window shows it and opens GitHub's page, and gh
/// finishes when the code has been entered there (or gives up after about 15 minutes).
fn signin() -> Result<(), String> {
    say("Asking GitHub for a sign-in code…");
    let mut c = quiet(&program("gh"));
    c.args(["auth", "login", "--hostname", "github.com", "--git-protocol", "https", "--web"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|e| format!("GitHub CLI did not start ({})", e))?;
    let err = child.stderr.take().expect("piped");
    *SIGNIN.lk() = Some(child);
    let reader = std::thread::spawn(move || {
        let mut all = String::new();
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            if let Some(code) = line.split_once("one-time code: ").map(|(_, r)| r.trim().to_string()).filter(|c| c.len() >= 8) {
                if let Some(t) = TASK.lk().as_mut() {
                    (t.code, t.message) = (code, "Enter this code on GitHub, then approve".into());
                }
                let _ = open::that_detached(DEVICE_PAGE);
            }
            all.push_str(&line);
            all.push('\n');
        }
        all
    });
    let status = loop {
        let mut slot = SIGNIN.lk();
        let Some(child) = slot.as_mut() else { break None };
        match child.try_wait() {
            Ok(Some(s)) => {
                slot.take();
                break Some(s);
            }
            Ok(None) => {}
            Err(_) => break None,
        }
        drop(slot);
        std::thread::sleep(Duration::from_millis(400));
    };
    let text = reader.join().unwrap_or_default();
    match status {
        Some(s) if s.success() => Ok(()),
        Some(_) => Err(format!("GitHub sign-in did not finish: {}", last_line(&text))),
        None => Err(CANCELLED.into()),
    }
}

fn last_line(t: &str) -> String {
    t.lines().map(str::trim).rfind(|l| !l.is_empty() && !l.contains("clipboard")).unwrap_or("no reason given").to_string()
}

/// Installs git or gh with the system's own package manager.
#[cfg(all(unix, not(target_os = "macos")))]
fn install(tool: &str) -> Result<(), String> {
    let managers = [
        ("pacman", "pacman -S --needed --noconfirm", "git", "github-cli"),
        ("apt-get", "apt-get update && apt-get install -y", "git", "gh"),
        ("dnf", "dnf install -y", "git", "gh"),
        ("zypper", "zypper --non-interactive install", "git", "gh"),
    ];
    let Some((_, cmd, g, h)) = managers.iter().find(|m| Path::new("/usr/bin").join(m.0).is_file()) else {
        return Err(format!(
            "Install {} with your system's package manager, then try again",
            if tool == "git" { "git" } else { "GitHub CLI (gh)" }
        ));
    };
    as_admin(&format!("{} {}", cmd, if tool == "git" { g } else { h }))?;
    find(tool).map(|_| ()).ok_or_else(|| format!("{} was not installed", tool))
}

#[cfg(target_os = "macos")]
fn install(tool: &str) -> Result<(), String> {
    let Some(brew) = known_places("brew").into_iter().find(|p| p.is_file()) else {
        return Err(format!("Install {} with Homebrew, then try again", tool));
    };
    let _ = output(quiet(&brew.to_string_lossy()).args(["install", tool]));
    find(tool).map(|_| ()).ok_or_else(|| format!("{} was not installed", tool))
}

/// winget asks for the administrator's permission itself.
#[cfg(windows)]
fn install(tool: &str) -> Result<(), String> {
    let (id, page) = if tool == "git" { ("Git.Git", "https://git-scm.com/download/win") } else { ("GitHub.cli", "https://cli.github.com") };
    let r = output(quiet("winget").args([
        "install",
        "--id",
        id,
        "-e",
        "--silent",
        "--accept-package-agreements",
        "--accept-source-agreements",
        "--disable-interactivity",
    ]));
    if r.is_none() {
        let _ = open::that_detached(page);
        return Err(format!("This Windows has no winget to install {} with; its download page is open, so install it from there", tool));
    }
    // winget also answers with an error when it was already installed, so look for it instead.
    find(tool).map(|_| ()).ok_or_else(|| format!("{} was not installed: {}", tool, last_line(&r.map(|(_, t)| t).unwrap_or_default())))
}

/// Runs a shell command as root through polkit's password prompt.
#[cfg(all(unix, not(target_os = "macos")))]
fn as_admin(cmd: &str) -> Result<(), String> {
    if !Path::new("/usr/bin/pkexec").is_file() {
        return Err(format!("This needs the administrator's password; run this in a terminal: sudo sh -c '{}'", cmd));
    }
    say("Waiting for the administrator's password…");
    let (ok, text) = output(quiet("pkexec").args(["sh", "-c", cmd])).ok_or("The password prompt did not open")?;
    match ok {
        true => Ok(()),
        false if text.contains("Not authorized") || text.contains("dismissed") || text.trim().is_empty() => {
            Err("The password prompt was closed; nothing was changed".into())
        }
        false => Err(last_line(&text)),
    }
}

/// Lets the other laptops reach this one: the app's port (TCP) and the one laptops find each other on (UDP).
#[cfg(all(unix, not(target_os = "macos")))]
fn open_firewall() -> Result<String, String> {
    let (tcp, udp) = (app().port, app().disc_port);
    let kind = check_firewall()["kind"].as_str().unwrap_or("").to_string();
    match kind.as_str() {
        "ufw" => as_admin(&format!("ufw allow {}/tcp comment Githost && ufw allow {}/udp comment Githost", tcp, udp))?,
        "firewalld" => {
            as_admin(&format!("firewall-cmd --permanent --add-port={}/tcp --add-port={}/udp && firewall-cmd --reload", tcp, udp))?
        }
        _ => return Ok("No firewall here needs changing".into()),
    }
    Ok("The other laptops can reach this one now".into())
}

#[cfg(target_os = "macos")]
fn open_firewall() -> Result<String, String> {
    Ok("macOS asks by itself the first time".into())
}

/// One administrator prompt (UAC): any old rules for this program go (a block rule beats an allow
/// rule), and one rule lets it in on every kind of network. Everything it serves to other laptops is
/// signed with a folder's key, and the window's own part answers only this laptop.
#[cfg(windows)]
fn open_firewall() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?.display().to_string().replace('%', "%%");
    let script = app().data.join("firewall-allow.cmd");
    let body = format!(
        "@echo off\r\nnetsh advfirewall firewall delete rule name=all dir=in program=\"{0}\" >nul 2>&1\r\nnetsh advfirewall firewall add rule name=\"Githost\" dir=in action=allow program=\"{0}\" enable=yes profile=any >nul\r\nexit /b %errorlevel%\r\n",
        exe
    );
    std::fs::write(&script, body).map_err(|e| e.to_string())?;
    say("Waiting for Windows to ask for permission…");
    let mut c = quiet("powershell.exe");
    c.args(["-NoProfile", "-NonInteractive", "-Command", "try { $p = Start-Process -FilePath $env:FS_SCRIPT -Verb RunAs -Wait -WindowStyle Hidden -PassThru; exit $p.ExitCode } catch { exit 1223 }"])
        .env("FS_SCRIPT", &script);
    let code = c.stdin(Stdio::null()).status().map_err(|e| e.to_string())?.code();
    let _ = std::fs::remove_file(&script);
    match code {
        Some(0) => Ok("The other laptops can reach this one now".into()),
        Some(1223) => Err("Windows' permission question was closed; nothing was changed".into()),
        c => Err(format!("The firewall rule was not added (code {:?})", c)),
    }
}
