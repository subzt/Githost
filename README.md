# Githost

Folders kept the same on every laptop on the same Wi-Fi, laptop to laptop with nothing in
between, and a GitHub repository behind each one that anyone commits to with one button.

- **Share a folder** and **Invite**: your pals type the 4-digit code (`4821`) under **Join with a code**.
  Every save on one laptop shows up on the others within a second or two: new files, edits,
  deletes, moves, whole folders.
- **Connect a GitHub repository** once, on any laptop. The others connect to it by themselves.
- **Commit and push** from any laptop. Everyone's history moves with it, nobody pulls.
- **History**: every commit with who made it and when, the files it changed, and their diffs.
- **Changes**, live: what is not committed yet as a tree of folders, with the lines added and
  removed in each file and folder, and which laptop changed each one.
- **Contributors**: each person's commits and lines added and removed over the whole history.
- A commit made on any laptop carries that laptop's own name and email and is pushed with that
  person's own GitHub sign-in, so GitHub shows who really made it. There is no host: every laptop
  has the whole folder and its own `.git`.

<img src="docs/images/timeline.png" width="820" alt="A project: changes not committed yet as a tree with lines added and removed, and who has done what">

| A commit, its files and a diff | Inviting with a 4-digit code |
| --- | --- |
| <img src="docs/images/commit.png" width="400"> | <img src="docs/images/invite.png" width="400"> |
| **Joining on another laptop** | **Before any folder is shared** |
| <img src="docs/images/join.png" width="400"> | <img src="docs/images/welcome.png" width="400"> |

## Getting started

1. Open the releases page (TODO: the download address, once Githost has a new home) and download, under
   **Assets**:
   - Windows: **githost.exe** (or extract it from **githost-windows-x64.zip**) and run it.
   - Linux: **githost-linux-x64.tar.gz**, extract it, and run `./githost` from the `githost` folder
     (x86-64, any distribution from Ubuntu 22.04's age on).

   Windows and Linux laptops share the same folders. It opens its own window (Chrome, Edge,
   Chromium, Brave or Vivaldi in app mode), or a tab in your usual browser when none of those is
   installed.
2. **This laptop**, at the top of the window, lists anything still missing here, each with one
   button:
   - **Install** / **Sign in**: Git, and on Linux GitHub CLI, are installed for you (Windows with
     winget, Linux with pacman, apt, dnf or zypper, after your password). Then Githost shows a code
     and opens github.com/login/device: type the code there and approve. That is the GitHub
     sign-in every push uses, and commits get your GitHub name and its no-reply email unless you
     already set a name. On Windows, Git's own Credential Manager signs you in on the first push
     instead.
   - **Allow**: lets the other laptops through the firewall (a Windows Firewall rule after
     Windows asks for permission, or ufw/firewalld rules after your password). Without it, the
     others cannot find or reach this laptop.

   When everything is ready, the card is gone.
3. **Share a folder**, choose the folder, and read out the 4-digit code it shows. On the other
   laptops: **Join with a code**, type it, and choose an empty folder to keep it in. The code works
   for 10 minutes, for as many laptops as you give it to; **Invite** makes a new one later. Each
   shared folder can have its own invite open at the same time, each with its own code.
4. Paste the repository (`owner/repo` is enough) and **Connect**. An empty shared folder gets the
   repository's files, which then go to every laptop; a folder that already has files keeps them
   and takes the history beside them. The other laptops connect by themselves. Each pal needs to be
   a collaborator on the repository to push.

If two laptops in a folder are connected to different repositories, both say so, with a button to
use the other's; **Change repository…** in the folder's ⋯ menu moves a laptop to another one at
any time. The files stay as they are, and commits the new repository does not have are kept on a
branch of their own.

Closing the window keeps the folders syncing. Opening the app again brings the window back;
**Settings → Quit** stops it, and **Settings** can start it with the laptop. Syncing works without Git; only the repository part needs it.

On Linux, choosing folders uses `kdialog` on KDE and `zenity` elsewhere; with neither, the app says
to install one. Starting with the laptop is a switch in **Settings** (it writes a `githost.desktop` with
`Exec=/path/to/githost --no-window` in `~/.config/autostart/`).

### If laptops cannot find each other

- **This laptop** shows **Allow** on a laptop whose firewall keeps the others out; do that on each
  laptop. Joining says which laptop it heard but could not reach.
- By hand, on Linux: `sudo ufw allow 47800/tcp && sudo ufw allow 47801/udp`, or with firewalld
  `sudo firewall-cmd --permanent --add-port=47800/tcp --add-port=47801/udp && sudo firewall-cmd --reload`.
  On Windows: allow `githost.exe` under Windows Security → Firewall & network protection → Allow an
  app through firewall, for the kind of network you are on.
- Networks that keep laptops from seeing each other at all (some office and hotel Wi-Fi): add the
  other laptop's address under **Settings → Laptops by address**.

### If you opened the HTML file and cannot choose a folder

`src/ui.html` is the app's interface, served by the executable. Opening it directly in a browser
does not start Githost, so it cannot open the folder picker or sync files. Run `githost.exe` (or `githost` on Linux) instead;
its window connects to the app on this laptop at `http://127.0.0.1:47800/`.

GitHub's **Code → Download ZIP** and the release's **Source code** downloads contain source code,
so they do not include an executable. Download the executable from the release's **Assets**, or
build and start it from the source folder with `cargo run --release` (requires
[Rust](https://www.rust-lang.org/tools/install)). If the app has stopped, run the executable again.

## The window

Each shared folder opens like a repository's page:

- **Files**: the folder as a table, folders first, each file with who last saved it and when, an
  `M` or `A` where it differs from the last commit, and a green dot where someone else is on it
  right now. Click through folders, open a file to read it with line numbers (pictures show as
  pictures, Markdown as a page), and the folder's README is shown under the table.
- **Changes**: what is not committed yet, with lines added and removed, and Commit and push.
- **Activity**: commits (with their files and diffs) and what each laptop changed between them,
  and who has contributed what.
- **Board**: what each laptop is doing now and a thread for everyone and their agents.
- **History**: every save and deletion, for the folder or one file.

## Everyone with their own coding agent

When each person points an agent (Codex, Claude Code, any other) at the shared folder, the agents
are changing the same files at the same time without knowing about each other. The **Board** tab is
what they and you share:

- **The board** is a thread everyone writes to. Each message is a file of its own in
  `.githost/board/`, so an agent posts by creating a file and reads by listing the folder, and two
  laptops posting at once never touch the same file. Who wrote a message comes from the sync
  itself (which laptop made the file), not from what the file says.
- **What each laptop is doing now** sits above the thread, one file per laptop in `.githost/now/`,
  with the files it is on after `Files:`. Two laptops listing the same file are marked in red
  before either has saved anything.
- **Set up for agents** writes the rules into `.githost/AGENTS.md` and points the folder's
  `AGENTS.md` and `CLAUDE.md` at them, on every laptop: read the board first, say which files you
  are on, leave files someone else has, save whole working files, and never run git commands that
  change files or history (each laptop has its own `.git`, moved together by the Commit button, so
  one agent's `git checkout` or `git stash` would rewrite everyone's files). **Copy a first message
  for your agent** gives the same in one paragraph to paste.

**The `githost` command** is how agents (and people in a terminal) use all of this. Githost puts
it on the path when it starts (`~/.local/bin/githost`, or `githost.cmd` on Windows):

```
githost status                         who has claimed what, clashes, newest board messages
githost who <file>                     who has a file, and who is on it right now
githost claim <file>... -m "doing X"   take files or folders; refused if someone has them
githost release [<file>...]            give them back
githost say "message"                  post on the board
```

**Claims are enforced.** A claim is refused when someone else has the file, naming who and what
they are doing. If a laptop changes a claimed file anyway, the change stays on that laptop: the
window and `githost status` say it is not shared, the claimer is told on the board, and the
claimer's own work keeps arriving, merged into the held change where the lines differ (a held
change that clashes is put aside, where it can be brought back). It goes out when the claim is
released. With `GITHOST_AGENT` set (or under Claude Code or Codex, which are recognised), claims,
board messages and changes made under a claim read "Ravi's Claude" rather than "Ravi".

`.githost/` travels between laptops but is left out of commits (through each laptop's
`.git/info/exclude`). The rules ask agents to behave; nothing stops one that ignores them, which
is what the kept versions and conflict copies below are for.

## Not breaking each other's build

- **Drafts.** **Keep private** on a file (or `githost draft <file>`) keeps your changes to it on
  your laptop; everyone else's changes to it still arrive and are merged in. **Share** (or
  `githost share`) sends them.
- **Check.** One laptop gives the folder a command to run (⋯ → Check…), such as the project's
  tests. It runs a few seconds after files stop changing, and every laptop shows the result
  beside the folder's name: passing, or failing with what changed since it last passed, who changed
  it, and the output. `githost check` gives agents the same. The command runs only on the laptop
  that set it and is never sent to the others.
- **Checkpoints.** ⋯ → Checkpoints… (or `githost checkpoint "name"`) marks the folder as it is now.
  **Roll back** gives every file the content it had then, on every laptop, and puts aside files
  made since. What it replaces can be brought back from History; files someone else has claimed
  are left alone.

## Two people on one file

Githost makes sure nobody's edit is ever lost, merges what can be merged, and shows a clash
before it happens:

- **Working now** lists who is on which file: a file open in Word, Excel, LibreOffice, Vim or Emacs
  (found by the lock file those keep beside it), and any file saved in the last two minutes. A file
  two people are on turns red, and you are told once.
- **Saved at the same moment, different lines**: the two are merged into one file, as git would
  (text files up to 1 MB, with Git installed). The timeline says so, and each side's own version is
  kept aside.
- **Saved at the same moment, the same lines**: the later save stays under the file's name, the
  other is kept beside it as `name (Laptop's copy).ext`, and every laptop shows the clash with
  **Settle it**: the parts both agree on are already merged, and for each part they do not you
  click the version to keep, or both.
- **Saved over** (your program still showed the old text when you saved): the version that was
  replaced is put aside on each laptop that had it, for 30 days (up to 1 GB). The timeline says
  "saved over your version" with **Bring yours back**, which can itself be undone the same way. The
  same goes for a file someone else deleted.
- **History** (under the folder's name, or by clicking a changed file): every save and deletion
  with who and when, for the whole folder or one file, kept across restarts (the newest 5,000).
  It is this laptop's own record: what happened while it was off shows as one change when it is back.

## What travels

Everything in the folder, empty folders and symbolic links included, except what its `.gitignore`
and `.syncignore` files list (at the top and in any folder below it, read as git reads them), and
except `.git` itself, which each laptop keeps for its own. So `node_modules/`, build output and logs
stay put when the repository ignores them.

A link travels as a link, never as what it points to. A link to a folder becomes a junction on a
Windows laptop without Developer Mode; a link to a file needs Developer Mode there, and the app says
so when it does. Nothing is ever written through a link to somewhere outside the folder.

When two laptops change the same file before either has the other's change, the later edit keeps
the name and the other is kept beside it as `name (LAPTOP's copy).ext`, on both laptops. A file
edited on one laptop and deleted on another is kept.

## How it works

- Laptops find each other by UDP broadcast on port 47801 every two seconds; the app listens on
  TCP 47800. On networks that keep laptops apart (some guest and hotspot networks), add the
  other laptop by address in **Settings**.
- Each folder has a random 256-bit key, and every request between laptops is signed with it
  (HMAC-SHA256), so only laptops that joined can read or change the folder. A laptop joins by
  proving it was told the invite's code through SPAKE2 (over Ristretto): each try tests one guess,
  nothing seen on the network lets anyone test more, and five tries that do not finish close the
  invite. With invites open for several folders, a try is answered for all of them at once and the
  joining laptop finds the one its code fits, so it is still one guess, counted against each. Only then is the folder's key passed across, hidden under the handshake's own key. Folders
  shared with a 12-letter code before 0.3 keep working. The files themselves cross the
  network unencrypted, as on a file share; use it on networks you trust.
- Each laptop keeps an index of the folder: a SHA-256 hash and a version vector per file. Every
  second each laptop asks the others what changed since it last asked, takes what is newer, and
  checks every file's hash before putting it in place. A file that moved is copied from where it
  is now rather than sent again.
- Every laptop has its own `.git`; only the files travel. The laptop that commits (or pulls) tells
  the others which commit it is on, and they move their branch to it with `git reset --mixed`,
  which changes no file, since their files are already the same. A laptop with commits the others
  do not have is never moved.

## Safety

- What laptops send each other is encrypted (ChaCha20-Poly1305) with a key made from the folder's
  key, and every request is signed with it. File names in requests are not hidden. A laptop still
  on a version before 0.8 is answered in the clear, and the window says so until it is updated.
- **Laptops…** (the folder's ⋯ menu) lists the laptops in a folder and removes one. The folder
  gets a new key; each laptop that stays picks its copy up by itself (it is readable by that laptop
  alone) the next time it talks to the one that did the removing, and the removed laptop keeps the
  files it has and gets nothing more. **Remove all of them** shuts everyone out until they join
  again with a new code.
- Asking for an encrypted reply is part of what a request signs, so nobody on the network can
  have a laptop answer in the clear, and a laptop that has once answered encrypted is never again
  taken unencrypted.
- Git on every laptop is set, for these folders only, not to change line endings and not to compare
  the "may be run" mark, so Windows and Linux laptops see the same files as unchanged. That mark
  itself travels between Linux laptops.
- A file whose name Windows cannot have (`< > : " | ? *`, a name ending in a dot, or one differing
  from another only in capitals) stays off the Windows laptops, and both sides say which files.

## Limits

- **Working now** knows a file is open only for programs that keep a lock file (Word, Excel,
  LibreOffice, Vim, Emacs); for others it knows when the file is saved.
- The whole folder is looked through every second and a changed file is sent whole, which suits
  projects of thousands of files, not hundreds of thousands or very large files.
- The Windows download is not signed, so Windows asks before running it the first time.

- Same network only (or one reachable by address).
- Built and tested on Windows and Linux. The code builds for macOS (the window uses Chrome there
  too) but has not been tried on it.

## Building

```bash
cargo build --release
```

`python3 tests/two_laptops.py target/release/githost` runs two copies on one machine through
joining, saving one file at once, restoring and resetting access; CI runs it on Linux and Windows.

The app is `target/release/githost.exe` (`target/release/githost` on Linux). For trying two on one laptop:
`--data DIR --port N --disc N --disc-send N,M --no-window`.

Pushing a `v*` tag runs the Windows release workflow, which tests and builds the app and attaches
`githost.exe` and `githost-windows-x64.zip` to the GitHub release. The ZIP includes this README and
its screenshots; users can run the executable without installing Rust.
