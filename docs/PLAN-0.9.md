# Plan for Githost 0.9

Goal: several people, each with a coding agent, work in one folder without overwriting each other
or breaking each other's build. Same network only; that is the design.

## Part 1: fix what is already there (done, except 7)

1. Encryption cannot be switched off by someone on the network.
2. One crash no longer takes the app down.
3. The board stops re-reading every message, and old messages are cleaned up after 30 days.
4. Board messages cannot load pictures from outside addresses.
5. Remove one laptop from a folder without everyone else joining again.
6. Formatting and lint enforced on every push.
7. Windows setup (firewall, Git install, sign-in) checked on a real Windows laptop.

## Part 2: stop losing work to clashes (done)

8. Automatic merging: two saves of one file that touch different lines are combined.
9. Clash view: when lines really conflict, both versions side by side, picked per section.

## Part 3: make agents cooperate (done; 13 tried with one agent, not yet two real ones)

10. A `githost` command for agents: `claim`, `release`, `say`, `status`, `who`.
11. Enforced claims: a save to a file someone else has claimed is held back as a draft.
12. Agent labels: history and the board show "Ravi's Claude" apart from "Ravi".
13. Agent rules rewritten around the command, and tried with real Codex and Claude Code sessions.

## Part 4: do not break each other's build (done)

14. Private drafts: files marked "not ready" stay on one laptop until shared.
15. Shared test status: one laptop runs a chosen command; everyone sees pass or fail and whose change broke it.
16. Checkpoints: mark "everything works now", roll every laptop back to it.

## Left for 0.10

Desktop notifications, search, blame, a task list on the board, follow someone, a tray icon,
project templates, self-update, a signed Windows download.

Each part is its own pull request and adds its checks to `tests/two_laptops.py`, which CI runs on
Linux and Windows.
