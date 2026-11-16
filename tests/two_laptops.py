#!/usr/bin/env python3
"""Two Githost copies on one machine share a folder, as two laptops would.

    python3 tests/two_laptops.py target/release/githost [rounds]

Checks that joining with a code works, that the traffic between them is encrypted, that both
saving the same file at the same moment loses nothing, that a version saved over or deleted by the
other can be brought back, that an open file (its lock file) shows as being worked on, that a
save-by-rename sends no deletion, and that the history survives a restart. Exits 1 on any failure.
"""
import json, os, random, shutil, subprocess, sys, tempfile, threading, time, urllib.error, urllib.parse, urllib.request

BIN = os.path.abspath(sys.argv[1])
ROUNDS = int(sys.argv[2]) if len(sys.argv) > 2 else 8
PA, PB, PC = 47950, 47960, 47970
TMP = tempfile.mkdtemp(prefix="githost-test-")
A, B = os.path.join(TMP, "a", "share"), os.path.join(TMP, "b", "share")
procs, failures = {}, []


def start(name, port):
    log = open(os.path.join(TMP, name + ".log"), "ab")
    args = [BIN, "--data", os.path.join(TMP, name, "cfg"), "--port", str(port), "--disc", str(port + 1), "--disc-send", f"{PA + 1},{PB + 1},{PC + 1}", "--no-window"]
    # Started from a folder that is then removed, as when run from inside a zip.
    gone = os.path.join(TMP, name + "-started-here")
    os.makedirs(gone, exist_ok=True)
    procs[name] = subprocess.Popen(args, stdout=log, stderr=log, cwd=gone)
    time.sleep(0.3)
    shutil.rmtree(gone, ignore_errors=True)


def stop(name):
    p = procs.pop(name, None)
    if p:
        p.terminate()
        p.wait(timeout=10)


def post(port, path, body):
    r = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=json.dumps(body).encode(), headers={"X-FS": "1"})
    return json.load(urllib.request.urlopen(r, timeout=60))


def post_err(port, path, body):
    """The error a request is refused with, or None when it went through."""
    try:
        post(port, path, body)
    except urllib.error.HTTPError as e:
        return json.load(e).get("error", "refused")
    return None


def get(port, path):
    return json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}{path}", timeout=30))


def tree(d):
    out = {}
    for root, dirs, files in os.walk(d):
        dirs[:] = [x for x in dirs if x not in (".git", ".githost-tmp")]
        for n in files:
            try:
                with open(os.path.join(root, n), "rb") as f:
                    out[os.path.relpath(os.path.join(root, n), d).replace(os.sep, "/")] = f.read()
            except OSError:
                pass
    return out


def settle(secs=45):
    """Both folders the same, and staying so for three seconds."""
    last, since = None, 0
    for _ in range(secs * 4):
        ta, tb = tree(A), tree(B)
        if ta == tb:
            if last == ta and time.time() - since > 3:
                return ta
            if last != ta:
                last, since = ta, time.time()
        else:
            last = None
        time.sleep(0.25)
    return None


def write(path, text):
    with open(path, "w", newline="", encoding="utf-8") as f:
        f.write(text)


def save(path, text, style):
    if style == "inplace":
        write(path, text)
    else:  # how most editors save: a temporary file, moved over the old one
        write(path + ".~save", text)
        os.replace(path + ".~save", path)


def check(what, ok, detail=""):
    print(("ok    " if ok else "FAIL  ") + what + (f"  [{detail}]" if detail and not ok else ""), flush=True)
    if not ok:
        failures.append(what)


try:
    # The window's script must at least parse (checked with node, where there is one).
    node = shutil.which("node")
    if node:
        page = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "src", "ui.html"), encoding="utf-8").read()
        js = os.path.join(TMP, "ui.js")
        write(js, page[page.index("<script>") + 8 : page.rindex("</script>")])
        r = subprocess.run([node, "--check", js], capture_output=True, text=True)
        check("the window's script parses", r.returncode == 0, r.stderr[-400:])
    os.makedirs(A), os.makedirs(B)
    start("a", PA), start("b", PB)
    time.sleep(2.5)
    post(PA, "/api/device", {"name": "Alpha"}), post(PB, "/api/device", {"name": "Beta"})
    post(PA, "/api/peers/add", {"addr": f"127.0.0.1:{PB}"}), post(PB, "/api/peers/add", {"addr": f"127.0.0.1:{PA}"})
    fid = post(PA, "/api/folders/new", {"path": A})["message"]
    code = post(PA, "/api/invite", {"f": fid})["code"]
    time.sleep(4)
    check("join with the 4-digit code", post(PB, "/api/folders/join", {"code": str(code), "path": B}).get("ok"))
    write(os.path.join(A, "doc.txt"), "start\n")
    os.makedirs(os.path.join(A, "sub"))
    write(os.path.join(A, "sub", "deep.txt"), "x\n")
    check("first files reach the other laptop", settle() is not None)
    fa = get(PA, "/api/state")["folders"][0]
    su = get(PA, "/api/setup")
    for _ in range(40):
        if "git" in su:
            break
        time.sleep(0.5)
        su = get(PA, "/api/setup")
    check("git is found and runs although the folder Githost was started from is gone", su.get("git") is True, str(su))
    check("traffic between them is encrypted", fa["peers"] == ["Beta"] and fa["plain"] == [], str(fa.get("plain")))

    lost = []
    for r in range(ROUNDS):
        ca, cb = f"round {r} from ALPHA {random.random()}\n", f"round {r} from BETA {random.random()}\n"
        style, gap = ("inplace", "rename")[r % 2], (0, 0, 0.2, 0.6)[r % 4]
        ta = threading.Thread(target=save, args=(os.path.join(A, "doc.txt"), ca, style))
        tb = threading.Thread(target=lambda: (time.sleep(gap), save(os.path.join(B, "doc.txt"), cb, style)))
        ta.start(), tb.start(), ta.join(), tb.join()
        t = settle()
        if t is None:
            failures.append(f"round {r} did not converge")
            t = {**tree(A), **tree(B)}
        lost += [(r, w) for w, c in (("Alpha", ca), ("Beta", cb)) if c.encode() not in set(t.values())]
    check(f"{ROUNDS} rounds of both saving one file at once: same on both, nothing lost", not lost and not any("converge" in f for f in failures), str(lost))

    # Two people change different lines of one file at the same moment: one file with both changes.
    lines = [f"line {i}\n" for i in range(1, 21)]
    write(os.path.join(A, "code.txt"), "".join(lines))
    settle()
    time.sleep(1.5)
    la, lb = list(lines), list(lines)
    la[2], lb[16] = "ALPHA changed line 3\n", "BETA changed line 17\n"
    ta = threading.Thread(target=write, args=(os.path.join(A, "code.txt"), "".join(la)))
    tb = threading.Thread(target=write, args=(os.path.join(B, "code.txt"), "".join(lb)))
    ta.start(), tb.start(), ta.join(), tb.join()
    t = settle() or {}
    both = list(lines)
    both[2], both[16] = la[2], lb[16]
    check("edits to different lines of one file are merged into one", t.get("code.txt") == "".join(both).encode() and not any(k.startswith("code (") for k in t), str(sorted(t)))

    # The same line changed by both is a real clash: a copy is kept, and the window settles it part by part.
    time.sleep(1.5)
    la, lb = list(both), list(both)
    la[9], lb[9], lb[1] = "ALPHA's line 10\n", "BETA's line 10\n", "BETA also changed line 2\n"
    ta = threading.Thread(target=write, args=(os.path.join(A, "code.txt"), "".join(la)))
    tb = threading.Thread(target=write, args=(os.path.join(B, "code.txt"), "".join(lb)))
    ta.start(), tb.start(), ta.join(), tb.join()
    t = settle() or {}
    time.sleep(2)
    ca = [c for c in get(PA, "/api/state")["folders"][0]["clashes"] if c["path"] == "code.txt"]
    cb = [c for c in get(PB, "/api/state")["folders"][0]["clashes"] if c["path"] == "code.txt"]
    check("the same line changed by both is shown as a clash on both laptops", len(ca) == 1 and ca == cb and any(k.startswith("code (") for k in t), f"{ca} {cb}")
    if ca:
        d = get(PB, "/api/clash?f=" + fid + "&copy=" + urllib.parse.quote(ca[0]["copy"]))
        parts = [x for x in d["sections"] if "same" not in x]
        check("only the line both changed needs choosing", len(parts) == 1 and {parts[0]["file"], parts[0]["copy"]} == {la[9], lb[9]}, str(parts))
        text = "".join(x["same"] if "same" in x else x["file"] + x["copy"] for x in d["sections"])
        post(PB, "/api/clash/resolve", {"f": fid, "copy": ca[0]["copy"], "text": text})
        t = settle() or {}
        got = t.get("code.txt", b"").decode()
        check("settling it leaves one file with the choice, on both, and no copy", la[9] in got and lb[9] in got and lb[1] in got and not any(k.startswith("code (") for k in t) and get(PA, "/api/state")["folders"][0]["clashes"] == [c for c in get(PA, "/api/state")["folders"][0]["clashes"] if c["path"] != "code.txt"], str(sorted(t)))

    # The githost command, as a coding agent uses it: claim, be refused, be held back, release.
    def cli(port, cwd, *args, agent=""):
        env = {k: v for k, v in os.environ.items() if k not in ("CLAUDECODE", "CODEX_SANDBOX", "CODEX_HOME")}
        env.update(GITHOST_PORT=str(port), GITHOST_AGENT=agent)
        r = subprocess.run([BIN, *args], cwd=cwd, env=env, capture_output=True, text=True, timeout=30)
        return r.returncode, (r.stdout + r.stderr).strip()

    def wait_for(test, secs=20):
        for _ in range(secs * 4):
            if test():
                return True
            time.sleep(0.25)
        return False

    read = lambda d: open(os.path.join(d, "code.txt"), encoding="utf-8").read()
    rc, out = cli(PA, A, "claim", "code.txt", "-m", "refactoring", agent="Claude")
    check("an agent claims a file", rc == 0 and "code.txt" in out, out)
    wait_for(lambda: any(not c["mine"] for c in get(PB, "/api/state")["folders"][0]["claims"]))
    rc, out = cli(PB, B, "claim", "code.txt", "-m", "me too", agent="Codex")
    check("a second agent's claim on it is refused, and says who has it", rc == 1 and "Alpha's Claude" in out and "refactoring" in out, f"{rc} {out}")
    rc, out = cli(PB, B, "who", "code.txt")
    check("who has a file can be asked", rc == 0 and "claimed by Alpha's Claude" in out, out)
    before = read(A)
    write(os.path.join(B, "code.txt"), before.replace("line 5\n", "BETA ignored the claim on line 5\n"))
    held = wait_for(lambda: [h["path"] for h in get(PB, "/api/state")["folders"][0]["held"]] == ["code.txt"])
    time.sleep(4)
    check("a change to a file someone else claimed is held back, not sent", held and read(A) == before, str(get(PB, "/api/state")["folders"][0]["held"]))
    check("and the claimer is told on the board", wait_for(lambda: any("which Alpha has claimed" in m["text"] for m in get(PA, f"/api/board?f={fid}")["messages"])))
    write(os.path.join(A, "code.txt"), before.replace("line 15\n", "ALPHA's claimed work on line 15\n"))
    got = wait_for(lambda: "ALPHA's claimed work" in read(B))
    check("the claimer's work still arrives, merged with the change held there", got and "BETA ignored the claim" in read(B) and "BETA ignored" not in read(A), read(B)[:200])
    rc, out = cli(PA, A, "release")
    check("releasing", rc == 0 and "nothing" in out, out)
    both = wait_for(lambda: "BETA ignored the claim" in read(A) and "ALPHA's claimed work" in read(A), 30)
    check("after the release the held change goes out, and both have both", both and settle() is not None, read(A)[:300])
    ev = get(PB, f"/api/history?f={fid}&path=code.txt")["events"]
    check("a change made under an agent's claim carries the agent's name", any(e["who"] == "Alpha" and e["agent"] == "Claude" for e in ev), str([(e["who"], e["agent"], e["kind"]) for e in ev][:6]))
    rc, out = cli(PA, A, "say", "refactor done, code.txt is free", agent="Claude")
    wait_for(lambda: any(m["agent"] == "Claude" and "refactor done" in m["text"] for m in get(PB, f"/api/board?f={fid}")["messages"]))
    rc2, st = cli(PB, B, "status")
    check("say and status", rc == 0 and rc2 == 0 and "refactor done" in st and "Nothing is claimed" in st, st)
    rc, out = cli(PA, TMP, "status")
    check("outside a shared folder the command says so", rc == 1 and "not inside" in out, out)

    # A draft: changes kept on one laptop until shared.
    deep = lambda d: open(os.path.join(d, "sub", "deep.txt"), encoding="utf-8").read()
    rc, out = cli(PB, B, "draft", "sub/deep.txt")
    write(os.path.join(B, "sub", "deep.txt"), "x\nBeta's unfinished idea\n")
    isdraft = wait_for(lambda: [(h["path"], h["by"]) for h in get(PB, "/api/state")["folders"][0]["held"]] == [("sub/deep.txt", "")])
    time.sleep(4)
    check("a draft stays on its own laptop", rc == 0 and isdraft and deep(A) == "x\n", f"{out} {deep(A)!r}")
    rc, out = cli(PB, B, "share")
    check("sharing sends it", rc == 0 and wait_for(lambda: "unfinished idea" in deep(A)) and settle() is not None, out)

    # A checkpoint, a check that everyone sees, a change that breaks it, and rolling back.
    good = read(A)
    check("marking a checkpoint", "Marked" in post(PA, "/api/checkpoint", {"f": fid, "name": "all good"}).get("message", ""))
    wait_for(lambda: len(get(PB, "/api/state")["folders"][0]["checkpoints"]) == 1)
    cmd = f'"{sys.executable}" -c "import sys; sys.exit(open(\'code.txt\').read().count(\'BROKEN\'))"'
    post(PA, "/api/check", {"f": fid, "cmd": cmd})
    seen = lambda want: [(c["who"], c["ok"]) for c in get(PB, "/api/state")["folders"][0]["checks"]] == [("Alpha", want)]
    check("one laptop's check passing is seen on the other", wait_for(lambda: seen(True), 40), str(get(PB, "/api/state")["folders"][0]["checks"]))
    write(os.path.join(B, "code.txt"), good + "BROKEN by Beta\n")
    write(os.path.join(B, "junk.txt"), "made after the checkpoint\n")
    failing = wait_for(lambda: seen(False), 40)
    c = (get(PB, "/api/state")["folders"][0]["checks"] or [{}])[0]
    check("a change that breaks it turns it red, with what changed and who changed it", failing and ("code.txt", "Beta") in [(x["path"], x["who"]) for x in c.get("changed", [])], str(c))
    rc, out = cli(PB, B, "check")
    check("the command gives an agent the failure", rc == 1 and "FAILED" in out and "code.txt (Beta)" in out, out[:300])
    cp = get(PB, "/api/state")["folders"][0]["checkpoints"][0]
    msg = post(PB, "/api/rollback", {"f": fid, "id": cp["id"]}).get("message", "")
    t = settle() or {}
    check("rolling back from the other laptop restores the files on both", t.get("code.txt", b"").decode() == good and "junk.txt" not in t, msg + str(sorted(t)))
    check("and the check passes again", wait_for(lambda: seen(True), 40))
    post(PA, "/api/check", {"f": fid, "cmd": ""})

    # A save from a program still showing old text: no clash for the sync, but Alpha's work is replaced.
    write(os.path.join(A, "notes.txt"), "ALPHA's careful work\n")
    settle()
    time.sleep(1.5)
    write(os.path.join(B, "notes.txt"), "BETA's stale save\n")
    settle()
    ev = get(PA, f"/api/history?f={fid}&path=notes.txt")["events"]
    kept = [e for e in ev if e["kept"] and e["over_mine"]]
    check("a version saved over by the other is kept", bool(kept), str(ev))
    if kept:
        post(PA, "/api/restore", {"f": fid, "path": "notes.txt", "hash": kept[0]["kept"]})
        t = settle()
        check("bringing it back restores it on both", bool(t) and t.get("notes.txt") == b"ALPHA's careful work\n")
    os.remove(os.path.join(B, "notes.txt"))
    settle()
    ev = get(PA, f"/api/history?f={fid}&path=notes.txt")["events"]
    check("a file deleted by the other is kept", ev[0]["kind"] == "deleted" and bool(ev[0]["kept"]), str(ev[:1]))

    write(os.path.join(B, ".~lock.doc.txt#"), "x")
    with open(os.path.join(A, "doc.txt"), "a") as f:
        f.write("more\n")
    time.sleep(5)
    w = [(x["who"], x["path"], x["how"], x["clash"]) for x in get(PA, "/api/state")["folders"][0]["working"] if x["path"] == "doc.txt"]
    check("a file open on one laptop and saved on the other shows as a clash", ("Beta", "doc.txt", "open", True) in w and ("Alpha", "doc.txt", "saved", True) in w, str(w))
    check("lock files stay on their own laptop", not os.path.exists(os.path.join(A, ".~lock.doc.txt#")))
    os.remove(os.path.join(B, ".~lock.doc.txt#"))
    dels = [e for e in get(PA, f"/api/history?f={fid}&path=doc.txt")["events"] if e["kind"] == "deleted"]
    check("saving by rename sends no deletion", not dels, str(dels))

    tr = get(PA, f"/api/tree?f={fid}&seq=")
    check("the file browser lists the folder", any(e["p"] == "sub/deep.txt" for e in tr["entries"]) and get(PA, f"/api/tree?f={fid}&seq={tr['seq']}").get("same"))
    check("a file's text can be read in the window", get(PA, f"/api/file?f={fid}&path=sub/deep.txt").get("text") == deep(A))
    check("nothing outside the folder can be read", "error" in get(PA, f"/api/file?f={fid}&path=../a.log"))

    # The board: a message posted in one window, one written as a file (as an agent would), and
    # what each laptop is doing now, all reach the other with the right name on them.
    post(PA, "/api/board/post", {"f": fid, "text": "Starting on the login form"})
    os.makedirs(os.path.join(B, ".githost", "board"), exist_ok=True)
    write(os.path.join(B, ".githost", "board", "agent-note-1.md"), "Beta's agent: I need src/auth.ts when you are done\n")
    post(PB, "/api/board/now", {"f": fid, "text": "Doing: tests\nFiles: sub/deep.txt"})
    settle()
    time.sleep(2)
    bd = get(PA, f"/api/board?f={fid}")
    said = [(m["who"], m["text"][:14]) for m in bd["messages"]]
    check("board messages from a window and from a file reach the other, with who wrote them", ("Alpha", "Starting on th") in said and ("Beta", "Beta's agent: ") in said, str(said))
    check("what each laptop is doing now is shown", [(x["who"], "Files: sub/deep.txt" in x["text"]) for x in bd["now"]] == [("Beta", True)], str(bd["now"]))
    post(PA, "/api/board/setup", {"f": fid})
    t = settle()
    check("the rules for agents reach every laptop", bool(t) and "githost:begin" in t.get("AGENTS.md", b"").decode() and "githost:begin" in t.get("CLAUDE.md", b"").decode() and b"Never run `git commit`" in t.get(".githost/AGENTS.md", b""))
    check("the board is not listed among the project's files", not any(e["p"].startswith(".githost") for e in get(PA, f"/api/tree?f={fid}&seq=")["entries"]))

    n = get(PA, f"/api/history?f={fid}&path=")["total"]
    stop("a")
    time.sleep(1)
    start("a", PA)
    time.sleep(3)
    check("the history survives a restart", get(PA, f"/api/history?f={fid}&path=")["total"] == n and n > 0)

    # Two laptops in one folder connected to different repositories: both are told, and one click
    # moves a laptop to the other's, files untouched.
    def bare(name):
        work, repo = os.path.join(TMP, name + "-work"), os.path.join(TMP, name + ".git")
        g = lambda *a, cwd=work: subprocess.run(["git", "-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "init.defaultBranch=main", *a], cwd=cwd, check=True, capture_output=True)
        os.makedirs(work)
        g("init", "-q", "--bare", repo, cwd=TMP)
        g("init", "-q")
        write(os.path.join(work, "README.md"), name + "\n")
        g("add", "-A"), g("commit", "-q", "-m", "first in " + name), g("branch", "-M", "main"), g("push", "-q", repo, "main")
        return repo.replace(os.sep, "/")

    if shutil.which("git"):
        r1, r2 = bare("one"), bare("two")
        gs = lambda port: get(port, f"/api/git?f={fid}")
        check("connecting a repository", post(PA, "/api/git/connect", {"f": fid, "url": r1}).get("ok"))
        check("the other laptop connects to the same one by itself", wait_for(lambda: gs(PB)["remote"] == r1, 40), str(gs(PB)))
        before = tree(B)
        msg = post(PB, "/api/git/switch", {"f": fid, "url": r2}).get("message", "")
        check("a laptop can be moved to another repository, its files untouched", "Now connected" in msg and gs(PB)["remote"] == r2 and tree(B) == before, msg)
        told = wait_for(lambda: [(d["who"], d["remote"]) for d in gs(PA)["differs"]] == [("Beta", r2)] and [(d["who"], d["remote"]) for d in gs(PB)["differs"]] == [("Alpha", r1)], 30)
        check("both laptops are told they are on different repositories", told, f"{gs(PA)['differs']} {gs(PB)['differs']}")
        post(PB, "/api/git/switch", {"f": fid, "url": gs(PB)["differs"][0]["remote"] if gs(PB)["differs"] else r1})
        same = wait_for(lambda: gs(PA)["differs"] == [] and gs(PB)["differs"] == [] and gs(PB)["remote"] == r1 and gs(PA)["head"] == gs(PB)["head"] != "", 30)
        check("one click puts it back on the other's, and the warning goes", same and tree(B) == before, f"{gs(PA)['differs']} {gs(PB)['differs']} {gs(PA)['head']} {gs(PB)['head']}")
        bad = post_err(PB, "/api/git/switch", {"f": fid, "url": os.path.join(TMP, "nowhere.git").replace(os.sep, "/")})
        check("a repository that does not answer changes nothing", bad and gs(PB)["remote"] == r1, str(bad))
        settle()

    # Nobody can make a laptop answer in the clear by taking the "encrypt this" header off.
    import hashlib, hmac as hm
    cfg = json.load(open(os.path.join(TMP, "b", "cfg", "config.json")))
    key, me, t = bytes.fromhex(cfg["folders"][0]["key"]), cfg["device_id"], str(int(time.time()))
    target = f"/p/{fid}/changes?since=0"
    def ask(suffix, header):
        mac = hm.new(key, f"fs1|{me}|{t}|{target}{suffix}".encode(), hashlib.sha256).hexdigest()
        h = {"X-FS-Device": me, "X-FS-Time": t, "X-FS-Auth": mac, **({"X-FS-Enc": "1"} if header else {})}
        try:
            r = urllib.request.urlopen(urllib.request.Request(f"http://127.0.0.1:{PA}{target}", headers=h), timeout=10)
            return r.status, r.headers.get("X-FS-Enc") is not None
        except urllib.error.HTTPError as e:
            return e.code, False
    check("a request for an encrypted reply is answered encrypted", ask("|enc", True) == (200, True), str(ask("|enc", True)))
    check("with the encryption header stripped it is refused, not answered in the clear", ask("|enc", False)[0] == 403, str(ask("|enc", False)))

    # A third laptop joins; then Beta is removed. Gamma stays in sync without joining again.
    C = os.path.join(TMP, "c", "share")
    os.makedirs(C)
    start("c", PC)
    time.sleep(2.5)
    post(PC, "/api/device", {"name": "Gamma"})
    for x, y in ((PC, PA), (PC, PB), (PA, PC), (PB, PC)):
        post(x, "/api/peers/add", {"addr": f"127.0.0.1:{y}"})
    code = post(PA, "/api/invite", {"f": fid})["code"]
    time.sleep(4)
    post(PC, "/api/folders/join", {"code": str(code), "path": C})
    for _ in range(120):
        if tree(C) == tree(A) == tree(B):
            break
        time.sleep(0.5)
    check("a third laptop joins and gets everything", tree(C) == tree(A) and len(tree(C)) > 2)
    time.sleep(4)
    members = {m["name"]: m["id"] for m in get(PA, "/api/state")["folders"][0]["members"]}
    check("the folder lists its laptops", set(members) == {"Beta", "Gamma"}, str(members))
    post(PA, "/api/folders/remove-laptop", {"f": fid, "id": members.get("Beta", "")})
    time.sleep(6)
    write(os.path.join(A, "after-removal.txt"), "not for Beta\n")
    for _ in range(60):
        if os.path.exists(os.path.join(C, "after-removal.txt")):
            break
        time.sleep(0.5)
    time.sleep(4)
    check("the laptop that stays gets the new key by itself and keeps syncing", os.path.exists(os.path.join(C, "after-removal.txt")))
    check("the removed laptop gets nothing more", not os.path.exists(os.path.join(B, "after-removal.txt")))
    write(os.path.join(C, "from-gamma.txt"), "still in\n")
    for _ in range(40):
        if os.path.exists(os.path.join(A, "from-gamma.txt")):
            break
        time.sleep(0.5)
    time.sleep(3)
    check("and it works the other way too, still without Beta", os.path.exists(os.path.join(A, "from-gamma.txt")) and not os.path.exists(os.path.join(B, "from-gamma.txt")))
    fa = get(PA, "/api/state")["folders"][0]
    check("the one who removed it shows no error", fa["error"] == "" and fa["peers"] == ["Gamma"], f"{fa['error']} {fa['peers']}")
    stop("c")
    shutil.rmtree(os.path.join(B, ".githost-tmp"), ignore_errors=True)
    for name in ("after-removal.txt", "from-gamma.txt"):
        os.remove(os.path.join(A, name))
    time.sleep(3)

    # Access reset on Alpha shuts Beta out until it joins again.
    post(PA, "/api/folders/rekey", {"f": fid})
    time.sleep(4)
    write(os.path.join(A, "after.txt"), "only for laptops let back in\n")
    time.sleep(6)
    check("after access is reset the other laptop gets nothing", not os.path.exists(os.path.join(B, "after.txt")))
    code = post(PA, "/api/invite", {"f": fid})["code"]
    time.sleep(4)
    check("joining again with a new code", "again" in post(PB, "/api/folders/join", {"code": str(code), "path": B}).get("message", ""))
    t = settle()
    check("and it is in sync again", bool(t) and "after.txt" in t)
except Exception as e:  # noqa: BLE001
    failures.append(f"stopped early: {e!r}")
    print("FAIL  stopped early:", ascii(e))
finally:
    for name in list(procs):
        stop(name)
    if failures:
        for name in ("a", "b"):
            try:
                print(f"--- {name}.log\n" + open(os.path.join(TMP, name + ".log"), errors="replace").read()[-3000:])
            except OSError:
                pass
    shutil.rmtree(TMP, ignore_errors=True)

print(f"\n{'FAILED: ' + '; '.join(failures) if failures else 'All passed'}")
sys.exit(1 if failures else 0)
