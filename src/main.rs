//! Githost: folders kept the same on every laptop on the Wi-Fi, laptop to laptop with nothing
//! in between, and a GitHub repository behind each one that anyone commits to with one button.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
mod api;
mod git;
mod net;
mod pair;
mod setup;
mod store;
mod sync;
mod team;

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::Mac;
use sha2::{Digest, Sha256};

pub const PORT: u16 = 47800;

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

pub fn random(n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    getrandom::getrandom(&mut v).expect("no randomness");
    v
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// Compares in time that does not depend on where the two differ.
pub fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn sha(s: &str) -> Vec<u8> {
    Sha256::digest(s.as_bytes()).to_vec()
}

pub fn hmac(key: &[u8], msg: &str) -> String {
    let mut m = hmac::Hmac::<Sha256>::new_from_slice(key).unwrap();
    m.update(msg.as_bytes());
    hex(&m.finalize().into_bytes())
}

pub fn mtime(md: &fs::Metadata) -> i64 {
    md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as i64)
}

/// Reads `r` (up to `len` bytes), writing it to `w` when given, and returns the SHA-256 of it.
pub fn hash_copy(r: &mut dyn Read, mut w: Option<&mut File>, len: Option<u64>) -> io::Result<String> {
    let (mut h, mut buf, mut left) = (Sha256::new(), vec![0u8; 1 << 20], len.unwrap_or(u64::MAX));
    while left > 0 {
        let n = r.read(&mut buf[..left.min(1 << 20) as usize])?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        if let Some(w) = w.as_mut() {
            w.write_all(&buf[..n])?;
        }
        left -= n as u64;
    }
    if len.is_some() && left > 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "cut off"));
    }
    Ok(hex(&h.finalize()))
}

pub fn hash_file(p: &Path) -> io::Result<String> {
    hash_copy(&mut File::open(p)?, None, None)
}

/// A path inside the folder, from the / form used everywhere else.
pub fn folder_path(root: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(root.to_path_buf(), |p, s| p.join(s))
}

pub fn url_decode(s: &str) -> String {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        let byte = (b[i] == b'%' && i + 2 < b.len()).then(|| u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).ok()?, 16).ok());
        match byte.flatten() {
            Some(v) => (out.push(v), i += 3),
            None => (out.push(if b[i] == b'+' { b' ' } else { b[i] }), i += 1),
        };
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|c| if c.is_ascii_alphanumeric() || b"-_.~/".contains(&c) { (c as char).to_string() } else { format!("%{:02X}", c) })
        .collect()
}

/// A command that never flashes a console window on Windows (git and gh found even where PATH
/// does not reach them yet, as right after installing them).
pub fn quiet(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(setup::program(program));
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000);
    c
}

/// A lock that is still usable after a thread crashed while holding it: what it guards here is
/// plain state that the next look at the folder puts right, and one part crashing must not stop
/// the rest of the app.
pub trait Lk<T> {
    fn lk(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> Lk<T> for Mutex<T> {
    fn lk(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Runs one round of a background loop; a crash in it is logged and the loop goes on.
pub fn guarded(what: &str, round: impl FnOnce()) -> bool {
    let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(round)).is_ok();
    if !ok {
        log_line(&format!("{}: crashed; carrying on", what));
    }
    ok
}

static LOG: Mutex<Option<File>> = Mutex::new(None);

pub fn log_line(s: &str) {
    let line = format!("{} {}\n", now_ms(), s);
    eprint!("{}", line);
    if let Some(f) = LOG.lk().as_mut() {
        let _ = f.write_all(line.as_bytes());
    }
}

#[macro_export]
macro_rules! log {
    ($($t:tt)*) => { $crate::log_line(&format!($($t)*)) };
}

fn data_dir() -> PathBuf {
    // Settings from before the app was called Githost move over the first time.
    let (old, new) = match std::env::var("APPDATA") {
        Ok(a) => (PathBuf::from(&a).join("FolderSync"), PathBuf::from(a).join("Githost")),
        Err(_) => {
            let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()));
            match cfg!(target_os = "macos") {
                true => (home.join("Library/Application Support/FolderSync"), home.join("Library/Application Support/Githost")),
                false => (home.join(".config/foldersync"), home.join(".config/githost")),
            }
        }
    };
    if old.is_dir() && !new.exists() {
        let _ = fs::rename(&old, &new);
    }
    new
}

const COMMANDS: &[&str] = &["claim", "release", "say", "status", "who", "draft", "share", "check", "checkpoint", "help", "--help", "-h"];
const HELP: &str = "githost: work in a folder shared with Githost without stepping on the others

  githost status                 who has claimed what, clashes, and the newest board messages
  githost who <file>             who has a file, and who is working on it now
  githost claim <file>... [-m \"what you are doing\"]
                                 take files (or folders) for yourself; refused if someone has them
  githost release [<file>...]    give them back (all of yours when none is named)
  githost say \"message\"         post on the board for everyone
  githost draft <file>...        keep your changes to these on this laptop until you share them
  githost share [<file>...]      send them to everyone (all your drafts when none is named)
  githost check                  the last result of the folder's check (its tests), and its output
  githost checkpoint \"name\"     mark the folder as it is now, to roll back to from the window

Run it inside the shared folder. Set GITHOST_AGENT to the agent's name (Claude, Codex, ...) so the
others see whose agent it is, and GITHOST_PORT when Githost is not on its usual port.";

/// The `githost` command: passes what was typed to the app running on this laptop and prints
/// what it answers. Exits 0 when it went through, 1 when it was refused, 2 when Githost is not running.
fn command(args: &[String]) -> ! {
    // A Windows program without a console of its own writes to the one it was started from.
    #[cfg(windows)]
    {
        extern "system" {
            fn AttachConsole(pid: u32) -> i32;
        }
        unsafe { AttachConsole(u32::MAX) };
    }
    if matches!(args[0].as_str(), "help" | "--help" | "-h") {
        println!("{}", HELP);
        std::process::exit(0);
    }
    let port = std::env::var("GITHOST_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(PORT);
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    // Whose agent is typing: said outright, or told from what the agent's own program sets.
    let agent = env("GITHOST_AGENT")
        .or_else(|| env("CLAUDECODE").map(|_| "Claude".to_string()))
        .or_else(|| env("CODEX_SANDBOX").or_else(|| env("CODEX_HOME")).map(|_| "Codex".to_string()))
        .unwrap_or_default();
    let cwd = std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default();
    match net::post_local(port, "/api/cli", &serde_json::json!({"cwd": cwd, "args": args, "agent": agent})) {
        Ok(v) => {
            let text = v["message"].as_str().or(v["error"].as_str()).unwrap_or("");
            match v["ok"] == true {
                true => println!("{}", text),
                false => eprintln!("{}", text),
            }
            std::process::exit(if v["ok"] == true { 0 } else { 1 })
        }
        Err(_) => {
            eprintln!("Githost is not running on this laptop (nothing answers on port {}). Start it, then try again.", port);
            std::process::exit(2)
        }
    }
}

/// The numbers in a version like "0.9.2", for telling which of two is newer.
fn version_numbers(v: &str) -> Vec<u32> {
    v.split('.').map(|n| n.parse().unwrap_or(0)).collect()
}

/// Takes the port for this copy. When another Githost already has it: an older one is asked to
/// quit so this newer one can take over; otherwise its window is shown and this copy ends.
fn take_port(port: u16, data: &Path, disc: u16, disc_send: &[u16], window: bool) -> Option<std::net::TcpListener> {
    let bind = || std::net::TcpListener::bind(("0.0.0.0", port));
    if let Ok(l) = bind() {
        return Some(l);
    }
    let ping = net::request("GET", ([127, 0, 0, 1], port).into(), "/api/ping", &[], Duration::from_secs(2)).and_then(|r| r.json());
    let Ok(ping) = ping else {
        log!("port {} is taken by another program", port);
        return None;
    };
    if ping["app"] != net::APP_TAG {
        log!("port {} is taken by another program", port);
        return None;
    }
    // A copy from before versions were reported has none, which counts as older.
    let running = ping["version"].as_str().unwrap_or("0");
    if version_numbers(running) < version_numbers(env!("CARGO_PKG_VERSION")) {
        log!("Githost {} is running; asking it to quit so {} can start", running, env!("CARGO_PKG_VERSION"));
        let _ = net::post_local(port, "/api/quit", &serde_json::json!({}));
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(200));
            if let Ok(l) = bind() {
                return Some(l);
            }
        }
        log!("the older Githost did not quit");
    }
    if window {
        store::init(data.to_path_buf(), port, disc, disc_send.to_vec());
        api::open_window(port);
    }
    None
}

fn main() {
    // --data DIR, --port N, --disc N, --disc-send N,N (to run two on one laptop), --no-window
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|a| COMMANDS.contains(&a.as_str())) {
        command(&args[1..]);
    }
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let data = arg("--data").map(PathBuf::from).unwrap_or_else(data_dir);
    let port = arg("--port").and_then(|p| p.parse().ok()).unwrap_or(PORT);
    let disc = arg("--disc").and_then(|p| p.parse().ok()).unwrap_or(PORT + 1);
    let disc_send = arg("--disc-send").map(|s| s.split(',').filter_map(|x| x.parse().ok()).collect()).unwrap_or(vec![disc]);
    let window = !args.iter().any(|a| a == "--no-window");
    let _ = fs::create_dir_all(&data);
    // Work from the app's own folder, which stays put. The folder Githost was started from may go
    // (run from inside a zip, or its download folder replaced by a newer one), and git, gh and
    // everything else it starts then refuse to run at all.
    let _ = std::env::set_current_dir(&data);
    std::panic::set_hook(Box::new(|info| log_line(&format!("crash: {}", info))));
    *LOG.lk() = fs::OpenOptions::new().create(true).append(true).open(data.join("log.txt")).ok();

    let Some(listener) = take_port(port, &data, disc, &disc_send, window) else {
        return;
    };
    let usual_place = arg("--data").is_none();
    store::init(data, port, disc, disc_send);
    setup::start();
    if usual_place {
        setup::install_command();
    }
    let a = store::app();
    log!("Githost {} as {} on port {}", env!("CARGO_PKG_VERSION"), a.cfg().device_name, port);
    let folders = a.cfg().folders.clone();
    for fc in folders {
        a.open_folder(&fc);
    }
    std::thread::spawn(|| loop {
        let h = git::handle();
        *store::app().handle.lk() = h;
        std::thread::sleep(Duration::from_secs(10));
    });
    net::start();
    if window {
        api::open_window(port);
    }
    net::serve(listener, api::handle);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crash_does_not_stop_the_rest() {
        let m = std::sync::Arc::new(Mutex::new(1));
        let m2 = m.clone();
        // A round that crashes while holding a lock: the loop carries on, and the lock still opens.
        assert!(!guarded("test", move || {
            let _held = m2.lk();
            panic!("on purpose");
        }));
        assert!(m.is_poisoned());
        *m.lk() += 1;
        assert_eq!(*m.lk(), 2);
        assert!(guarded("test", || {}));
    }
}
