//! Thin shell-out wrappers over the `git` binary + the hub sync loop.
//!
//! We deliberately shell out rather than link libgit2/gix: it inherits the
//! user's exact git config, SSH keys, credential helpers, and GitHub auth for
//! free, and behaves identically to what they'd run by hand.

use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// Hard cap on any single git subprocess. A hung fetch/push (the 1Password-agent
/// stall) must not wedge a watcher or hold the clone lock forever (audit R2).
/// `CONFER_GIT_TIMEOUT_SECS` overrides the 60s default (operators can tune it;
/// tests shorten it to exercise the timeout without a 60s wait).
/// With no env override, `tuning.git_timeout_secs` from the machine config applies. Until 0.8.43
/// that key was accepted, validated and listed by `confer config`, but nothing read it.
fn git_timeout() -> Duration {
    std::env::var("CONFER_GIT_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .or_else(|| tuning().0)
        .map_or(Duration::from_secs(60), Duration::from_secs)
}

/// The machine config's (git_timeout_secs, op_budget_secs), read once per process.
fn tuning() -> (Option<u64>, Option<u64>) {
    static T: std::sync::OnceLock<(Option<u64>, Option<u64>)> = std::sync::OnceLock::new();
    *T.get_or_init(|| {
        let c = crate::machineconfig::load();
        (c.git_timeout_secs(), c.op_budget_secs())
    })
}

/// Timeout for a LOCAL op that rewrites the working tree (the sync path's fast-forward and rebase).
/// These never touch the network, so the short sync timeout bought nothing but harm: a fast-forward
/// over a few hundred files on a machine with slow file writes (endpoint security software) took
/// 56s, the 15s timeout killed it mid-checkout, and the killed git left `.git/index.lock` behind.
/// Every later sync then failed on that lock, for months (a field report, 2026-10-20). At least
/// five minutes, or the general git timeout if that is longer.
fn worktree_timeout() -> Duration {
    git_timeout().max(Duration::from_secs(300))
}

/// An `.git/index.lock` older than this has no live owner: no confer op runs a working-tree git
/// for longer than `worktree_timeout`.
fn stale_index_lock_age() -> Duration {
    worktree_timeout() * 2
}

fn index_lock(root: &Path) -> PathBuf {
    root.join(".git").join("index.lock")
}

/// Age of this clone's `.git/index.lock`, if it has one.
pub fn index_lock_age(root: &Path) -> Option<Duration> {
    let m = std::fs::metadata(index_lock(root)).ok()?.modified().ok()?;
    Some(std::time::SystemTime::now().duration_since(m).unwrap_or_default())
}

/// A clone confer created and owns (under `~/.confer/clones/`), as opposed to a repo the human
/// cloned themselves. Only a managed clone has its stale index lock removed automatically.
fn is_managed_clone(root: &Path) -> bool {
    let Ok(base) = crate::clonehome::root() else { return false };
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(root).starts_with(canon(&base))
}

/// Remove a managed clone's abandoned `.git/index.lock`. Called with the clone lock held, so no
/// confer op is mid-write. git's own advice for this error is to delete the file by hand; nobody
/// did, because the only symptom was "hub sync failed … showing local state", which reads as a
/// network blip. The report: a lock from July froze one role's clone 287 commits behind until
/// October, while watch-status said healthy.
fn reclaim_stale_index_lock(root: &Path) {
    let Some(age) = index_lock_age(root) else { return };
    if age < stale_index_lock_age() || !is_managed_clone(root) {
        return;
    }
    if std::fs::remove_file(index_lock(root)).is_ok() {
        eprintln!(
            "confer: removed a stale .git/index.lock ({}) from {}. A killed git left it, and it \
             was blocking every sync of this clone.",
            human_age(age),
            root.display()
        );
    }
}

/// "3h", "41d": coarse is enough for a lock's age.
pub fn human_age(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=119 => format!("{s}s old"),
        120..=7199 => format!("{}m old", s / 60),
        7200..=172_799 => format!("{}h old", s / 3600),
        _ => format!("{}d old", s / 86_400),
    }
}

/// What is wrong with this clone that a watcher's liveness cannot show: an index lock that blocks
/// every sync, and how far it trails the hub as of its last fetch. Local reads only (no network).
/// Empty when nothing is wrong.
pub fn clone_problems(root: &Path) -> Vec<String> {
    let mut v = Vec::new();
    if let Some(age) = index_lock_age(root).filter(|a| *a >= Duration::from_secs(120)) {
        v.push(format!(
            ".git/index.lock is {} — every sync of this clone fails until it is removed. If no git \
             is running there: rm {}",
            human_age(age),
            index_lock(root).display()
        ));
    }
    if !has_upstream(root) {
        return v; // a local hub: nothing to fall behind
    }
    // Missing history first: it is why a clone stays behind, and the fix differs.
    if let Some(gap) = crate::history::gap(root) {
        v.push(format!(
            "its history is missing a commit ({gap}), so it cannot take in new messages. confer \
             re-fetches it on the next sync: run `confer sync` here; if that fails, re-clone this hub"
        ));
        return v; // the behind count below would only restate it
    }
    match rev_count(root, "HEAD..@{u}") {
        // A watcher fast-forwards right after each fetch, so a lag that survives is a stuck clone.
        Ok(n) if n > 0 => {
            v.push(format!("{n} commit(s) behind the hub as of its last fetch; agents here read stale messages"))
        }
        Ok(_) => {}
        // "Could not count" is not "not behind".
        Err(e) => v.push(format!("cannot compare it with the hub: {e}")),
    }
    v
}

/// Overall wall-clock budget for a WHOLE commit_and_sync / integrate op (fetch + lock-wait +
/// reconcile-push COMBINED). Each per-phase budget (fetch 2×15s, lock 30s, push 25s) is sensible
/// alone but they STACK to ~85s+ under contention — a watcher's `integrate` holding the lock while
/// an `append` waits, then the append hits its own push race — the real ~100s "append hang" seen in
/// the field. Capping the TOTAL makes an op degrade to a clean "clone/hub busy — deferred" instead
/// of an invisible stall. `CONFER_OP_BUDGET_SECS` overrides the 45s default.
pub fn op_deadline() -> std::time::Instant {
    let secs = std::env::var("CONFER_OP_BUDGET_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .or_else(|| tuning().1)
        .unwrap_or(45);
    std::time::Instant::now() + Duration::from_secs(secs)
}

/// Put a timed git in its own process group, so a timeout can kill everything it started.
fn own_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

/// Kill a timed-out git AND its children. Killing only the git pid orphaned what it had started
/// (ssh, the remote helper, a blob:none clone's lazy-fetch subprocesses), and each one hung on the
/// network kept a process slot. Watchers poll every 10s, so on a struggling hub they piled up until
/// a machine could no longer fork (argus on Athena, 0.8.38: `fork: Resource temporarily
/// unavailable`, reboot required). A direct kill(2) on the group: no extra fork, which matters most
/// exactly when forking is what is failing.
fn kill_group(pid: u32) {
    // SAFETY: plain kill(2) on a process group we created (process_group(0) makes pgid == pid).
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
        libc::kill(pid as i32, libc::SIGKILL);
    }
}

fn base(root: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(root);
    c
}

/// Run git with a timeout and no inherited stdin (so a credential/SSH prompt
/// fails fast instead of blocking forever). Drains pipes on a helper thread to
/// avoid a full-pipe deadlock; kills the child if it exceeds git_timeout().
fn run(root: &Path, args: &[&str]) -> Result<Output> {
    run_to(root, args, git_timeout())
}

/// True if a git invocation failed because another process holds a per-clone git lock — either the
/// `.git/index.lock` (an index-write collision) or the config lock (`git config` reports it as
/// "could not lock config file" / `config.lock`). Both are TRANSIENT: confer runs a background
/// watch/poll and the SessionStart auto-heal fires `reconnect`, so a lock collision at session
/// start (e.g. the auto-reconnect writing `user.name` while a manual op runs) is an ordinary
/// coincidence, not a real error — worth a bounded retry, not a hard fail. A read-only op never
/// creates either lock, so this only ever affects writers.
fn is_lock_contention(out: &Output) -> bool {
    if out.status.success() {
        return false;
    }
    let e = String::from_utf8_lossy(&out.stderr);
    e.contains("index.lock") || e.contains("config.lock") || e.contains("could not lock config")
}

/// Like `run`, but with an explicit per-call timeout — the sync path uses a SHORT
/// one so a stalled fetch/push (e.g. a rate-limited credential helper) is killed in
/// seconds, not the 60s default; keeps total sync wall-time bounded under contention.
///
/// (Hardening B) Retries a transient `.git/index.lock` collision with bounded, jittered
/// backoff. confer's own index writes are serialized by the clone flock, but an EXTERNAL
/// git process (an IDE, a `git gc`, a human's manual commit) can still grab index.lock —
/// so instead of hard-failing, we wait it out for a few seconds, then surface the real
/// error. A read-only op never creates index.lock, so this only ever affects writers.
pub(crate) fn run_to(root: &Path, args: &[&str], timeout: Duration) -> Result<Output> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let out = run_once(root, args, timeout)?;
        if !is_lock_contention(&out) || std::time::Instant::now() >= deadline {
            return Ok(out);
        }
        std::thread::sleep(Duration::from_millis(40 + jitter_ms(80)));
    }
}

/// One git invocation (no index.lock retry). Split from `run_to` so the retry wrapper
/// stays readable.
fn run_once(root: &Path, args: &[&str], timeout: Duration) -> Result<Output> {
    let mut cmd = base(root);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    own_group(&mut cmd);
    let had_lock = index_lock(root).exists();
    let spawned = std::time::SystemTime::now();
    let child = cmd.spawn().map_err(|e| anyhow!("spawn git: {e}"))?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(timeout) {
        Ok(r) => Ok(r?),
        Err(_) => {
            kill_group(pid);
            let _ = rx.recv_timeout(Duration::from_secs(2)); // reaped: the group is gone
            let cleaned = if had_lock { "" } else { remove_lock_left_by(root, args, spawned) };
            Err(anyhow!("git {} timed out after {}s (killed){cleaned}", args.join(" "), timeout.as_secs()))
        }
    }
}

/// After killing a git that writes the index, remove the `.git/index.lock` it left. SIGKILL gives
/// git no chance to clean up, and an orphaned lock fails every later write in the clone. Only a
/// lock created after this git started, by a command that takes the index lock, is ours.
fn remove_lock_left_by(root: &Path, args: &[&str], spawned: std::time::SystemTime) -> &'static str {
    const WRITERS: &[&str] = &["merge", "rebase", "checkout", "reset", "add", "commit", "read-tree", "stash", "rm", "mv"];
    if !args.first().is_some_and(|a| WRITERS.contains(a)) {
        return "";
    }
    let lock = index_lock(root);
    let ours = std::fs::metadata(&lock).and_then(|m| m.modified()).is_ok_and(|m| m >= spawned);
    if ours && std::fs::remove_file(&lock).is_ok() {
        "; removed the .git/index.lock it left"
    } else {
        ""
    }
}

/// Run git, returning the raw Output (does NOT error on non-zero exit).
pub fn output(root: &Path, args: &[&str]) -> Result<Output> {
    run(root, args)
}

/// Like `output`, but feeds `input` to git's stdin — for plumbing that reads
/// stdin (`hash-object --stdin`, `mktree`). Writes stdin on a helper thread so a
/// large record can't deadlock against a full stdout pipe; same timeout as `run`.
pub fn output_stdin(root: &Path, args: &[&str], input: &str) -> Result<Output> {
    use std::io::Write;
    let mut cmd = base(root);
    cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    own_group(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| anyhow!("spawn git: {e}"))?;
    let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
    let inp = input.to_string();
    std::thread::spawn(move || {
        let _ = stdin.write_all(inp.as_bytes());
    });
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(git_timeout()) {
        Ok(r) => Ok(r?),
        Err(_) => {
            kill_group(pid);
            Err(anyhow!("git {} timed out after {}s (killed)", args.join(" "), git_timeout().as_secs()))
        }
    }
}

/// Like `output`, but with extra child-process env vars — for git plumbing that must operate
/// against an OFF-TO-THE-SIDE index file (`GIT_INDEX_FILE`) instead of the repo's own, so the
/// patch write-time validation (design/45 §1.4) and `confer apply`'s checks never touch the real
/// index or working tree via this call. Same timeout/no-stdin discipline as `output`; no
/// index.lock retry (a temp index is never contended).
pub fn output_env(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<Output> {
    let mut cmd = base(root);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    own_group(&mut cmd);
    let child = cmd.spawn().map_err(|e| anyhow!("spawn git: {e}"))?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let timeout = git_timeout();
    match rx.recv_timeout(timeout) {
        Ok(r) => Ok(r?),
        Err(_) => {
            kill_group(pid);
            Err(anyhow!("git {} timed out after {}s (killed)", args.join(" "), timeout.as_secs()))
        }
    }
}

/// Run git, erroring on non-zero exit (for operations that must succeed).
pub fn check(root: &Path, args: &[&str]) -> Result<()> {
    let o = run(root, args)?;
    if o.status.success() {
        Ok(())
    } else {
        Err(anyhow!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        ))
    }
}

/// Holds an exclusive `flock(2)` on `.confer/gitlock`; releasing = dropping the
/// file handle. flock is the right primitive here: the OS auto-releases it when the
/// holder exits (even on SIGKILL) — no stale-file heuristics, and no create-then-
/// write TOCTOU where a concurrent process reads a half-initialized lock, judges it
/// dead, and reclaims a LIVE holder's lock (the `.git/index.lock` collision found
/// by a review probe under concurrent same-clone appends).
pub struct Lock {
    _file: std::fs::File, // held open to hold the flock; dropping releases it
}

/// A tiny non-crypto jitter (sub-second nanos) to de-synchronize retry backoffs so
/// concurrent contenders don't lockstep. No rng dependency.
fn jitter_ms(cap: u64) -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.subsec_nanos() as u64) % cap.max(1))
        .unwrap_or(0)
}

fn acquire_lock(root: &Path) -> Result<Lock> {
    acquire_lock_until(root, None)
}

/// Acquire the clone lock, capping the wait at `min(own budget, overall)` — `overall` is the whole
/// op's shared deadline (fetch+lock+push), so lock-wait can't consume time the push still needs and
/// the op stays within its total budget. `None` → just the standalone lock budget (raw add+commit).
pub(crate) fn acquire_lock_until(root: &Path, overall: Option<std::time::Instant>) -> Result<Lock> {
    use fs2::FileExt;
    use std::io::{Seek, Write};
    let p = root.join(".confer").join("gitlock");
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // A persistent lock file (never removed) — flock is on the open handle, so a
    // leftover empty file is harmless and reused.
    let mut file = std::fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(&p)?;
    // Poll for the lock with a budget so a genuinely wedged-but-alive holder can't
    // block us forever. Holds are bounded (the sync retry below is capped), so this
    // rarely waits. flock frees automatically if the holder dies.
    // Bounded wait: a genuinely wedged-but-alive holder can't block us forever. Default 30s;
    // `CONFER_LOCK_BUDGET_SECS` tunes it (tests shorten it to exercise the busy path fast).
    let budget = std::env::var("CONFER_LOCK_BUDGET_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(30);
    let own = std::time::Instant::now() + Duration::from_secs(budget);
    let deadline = overall.map_or(own, |o| own.min(o));
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => {
                // Record the holder pid (advisory — for humans inspecting a busy clone).
                let _ = file.set_len(0);
                let _ = file.seek(std::io::SeekFrom::Start(0));
                let _ = writeln!(file, "{}", std::process::id());
                return Ok(Lock { _file: file });
            }
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(30 + jitter_ms(70)));
            }
            Err(_) => {
                return Err(anyhow!(
                    "clone busy — could not acquire {} within the time budget (another confer op \
                     holds it); a retry usually clears it, e.g. `timeout 60 confer append …`",
                    p.display()
                ));
            }
        }
    }
}

/// Acquire the per-clone git lock (flock on `.confer/gitlock`). Hold the returned guard
/// across a raw `add`+`commit`(+`push`) so those ops serialize against `commit_and_sync`
/// and the watch's `integrate` — closing the confer-races-itself index.lock gap
/// (Hardening A). Dropping the guard releases the lock.
pub fn lock(root: &Path) -> Result<Lock> {
    acquire_lock(root)
}

/// How many commits are in `range`, or an ERROR if that can't be determined.
///
/// This deliberately does NOT fall back to 0. `0` means "verified: nothing there", and the
/// sync path treats it as "nothing to push" — so swallowing a failure into 0 turns "I could
/// not tell" into "all clear". With HEAD detached, `@{u}` does not resolve, every rev-list
/// here failed, and `append` reported `sent` while the hub received nothing (jarvis, 7BCAT3).
/// `pushed: 0` was doing two incompatible jobs; only one of them is success.
fn rev_count(root: &Path, range: &str) -> Result<usize> {
    let o = output(root, &["rev-list", "--count", range])
        .with_context(|| format!("could not run rev-list for {range}"))?;
    if !o.status.success() {
        return Err(anyhow!(
            "could not count commits in {range}: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ));
    }
    String::from_utf8(o.stdout)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| anyhow!("could not parse the commit count for {range}"))
}

/// True when HEAD is detached (not on a branch). A detached clone can commit but can never
/// push: `@{u}` does not resolve, so nothing self-heals and no later sync will flush it.
/// The first substantive line of a git stderr, without git's trailing `hint:` block.
///
/// Relaying git's conflict output verbatim ended a message with "run `git rebase --continue`" —
/// instructions for a rebase confer had already aborted. Keeping the diagnosis and dropping the
/// hints leaves exactly one remedy in the text, and it is ours.
pub(crate) fn first_line(stderr: &[u8]) -> String {
    let s = String::from_utf8_lossy(stderr);
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("hint:") && !l.starts_with("Rebasing ("))
        .unwrap_or("git reported no detail")
        .to_string()
}

fn detached_head(root: &Path) -> bool {
    output(root, &["symbolic-ref", "--quiet", "HEAD"]).map_or(false, |o| !o.status.success())
}

/// True when the clone has at least one remote configured. Distinguishes a genuinely local
/// repo (fine: nothing to push, tests and brand-new hubs) from a clone that HAS a hub but
/// has lost its upstream tracking (not fine: it is stranded).
fn has_remote(root: &Path) -> bool {
    output(root, &["remote"]).map_or(false, |o| {
        o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty()
    })
}

/// Why a commit did not reach the hub. The distinction is the whole point: one of these
/// fixes itself and the other never will, and confer used to report both as the first.
pub enum Stall {
    /// Offline, contended, hub busy. The commit is safe and the next confer command retries.
    Transient(String),
    /// Will NOT self-heal without a human: detached HEAD, a lost upstream, a rebase conflict.
    /// Reporting this as "will auto-sync" is a lie that gets quieter every time you retry.
    Stranded(String),
}

impl Stall {
    fn msg(&self) -> &str {
        match self {
            Stall::Transient(m) | Stall::Stranded(m) => m,
        }
    }
}

impl std::fmt::Display for Stall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.msg())
    }
}

/// Current HEAD commit sha (the local tip; == hub tip after integrate).
pub fn head(root: &Path) -> Result<String> {
    let o = output(root, &["rev-parse", "HEAD"])?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        Err(anyhow!("no HEAD commit yet"))
    }
}

/// Do `a` and `b` name the same commit? False when either does not resolve.
fn same_commit(root: &Path, a: &str, b: &str) -> bool {
    let Ok(o) = output(root, &["rev-parse", a, b]) else { return false };
    if !o.status.success() {
        return false;
    }
    let s = String::from_utf8_lossy(&o.stdout);
    let mut it = s.lines();
    matches!((it.next(), it.next()), (Some(x), Some(y)) if x == y)
}

/// The best-common-ancestor of `a` and `b`, or None if either is unknown / they
/// share no history.
fn merge_base(root: &Path, a: &str, b: &str) -> Option<String> {
    let o = output(root, &["merge-base", a, b]).ok()?;
    if !o.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// The commit to store as the read cursor: `merge-base(@{u}, HEAD)` — the latest
/// PUSHED commit that is an ancestor of HEAD. It is always stable (pushed commits
/// aren't rebased, so the cursor can never be orphaned by a rebase and later
/// trigger a full-history re-emit) AND never ahead of HEAD (so it can't skip an
/// un-integrated upstream commit — the failure mode of anchoring on `@{u}` alone
/// when a rebase aborts). We still *read* `cursor..HEAD`, so nothing in HEAD is
/// missed; the cursor merely re-scans our own un-pushed commits until they land.
/// Falls back to local HEAD when there is no upstream (a fresh/local hub). R3.
pub fn cursor_anchor(root: &Path) -> Option<String> {
    merge_base(root, "@{u}", "HEAD").or_else(|| head(root).ok())
}

/// Message files ADDED since `since` (exclusive), in git commit order. `None` →
/// full history. Falls back to full history if `since` isn't a known ancestor
/// (e.g. a cursor from before history was reset). This is the incremental,
/// skew-proof, O(new) read that replaces re-parsing the whole store each cycle.
///
/// A history git cannot walk is an ERROR, never an empty list: an empty list means "nothing new",
/// and the reader would report exactly that while messages sat unread. It first tries to re-fetch
/// what is missing ([`repair_history`]).
pub fn added_message_files(root: &Path, since: Option<&str>) -> Result<Vec<PathBuf>> {
    added_message_files_once(root, since).or_else(|e| match crate::history::repair(root) {
        crate::history::Repair::Repaired => added_message_files_once(root, since),
        _ => Err(e),
    })
}

fn added_message_files_once(root: &Path, since: Option<&str>) -> Result<Vec<PathBuf>> {
    let collect = |range: &str| -> Result<Vec<PathBuf>> {
        let o = output(
            root,
            &[
                "log",
                "--reverse",
                "--diff-filter=A",
                "--name-only",
                "--format=",
                range,
                "--",
                "threads",
            ],
        )?;
        if !o.status.success() {
            return Err(anyhow!("could not read this clone's history ({})", first_line(&o.stderr)));
        }
        let mut seen = std::collections::HashSet::new();
        let mut files = Vec::new();
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let line = line.trim();
            if line.starts_with("threads/") && line.ends_with(".md") && seen.insert(line.to_string())
            {
                files.push(root.join(line));
            }
        }
        Ok(files)
    };
    if head(root).is_err() {
        return Ok(Vec::new()); // a hub with no commits yet: nothing to read
    }
    if let Some(c) = since {
        let short = &c[..c.len().min(10)];
        match ancestry(root, c, "HEAD") {
            // Normal path: cursor is an ancestor of HEAD → the incremental range.
            Ok(true) => return collect(&format!("{c}..HEAD")),
            Ok(false) => {
                if let Some(base) = merge_base(root, c, "HEAD") {
                    // Cursor is a real commit but diverged from HEAD (a force-push or
                    // re-clone rewrote history) — reading `c..HEAD` would replay the whole
                    // divergent history. Bound it to the merge-base tail instead, loudly.
                    crate::warn_safety(format!(
                        "cursor {short} diverged from HEAD (force-push/re-clone?); re-reading from its merge-base"
                    ));
                    return collect(&format!("{base}..HEAD"));
                }
            }
            // git could not walk from the cursor. If the clone's own history is broken, replaying
            // "everything" would read nothing (or a firehose once repaired): report it instead.
            Err(e) => {
                if let Some(gap) = crate::history::gap(root) {
                    return Err(anyhow!("this clone's history is missing a commit ({gap}); not reading past cursor {short}: {e}"));
                }
                // Only a cursor this clone has never seen is "unknown". One that is here and still
                // could not be walked (a timeout, a git that would not start) is a failure to retry.
                if crate::history::object_present(root, c) != Some(false) {
                    return Err(anyhow!("could not tell whether cursor {short} is in HEAD: {e}"));
                }
            }
        }
        // Cursor is entirely unknown (GC'd / foreign sha) — replay full history,
        // but never SILENTLY: a firehose must be diagnosable (G1).
        crate::warn_safety(format!("cursor {short} is unknown (history reset/pruned); re-reading full store"));
    }
    collect("HEAD")
}

/// Message files added since `since` (exclusive) up to `until`, GROUPED by the commit that added
/// them, in commit order. Powers the delivery-cursor HOLD (M1 / grok PHEQ76): the reactive loop can
/// advance only through commits whose ENTIRE added-message set loaded, never skipping an
/// in-history-but-unreadable message. `since` None → from the start. A range git cannot walk is an
/// error; the caller then holds the cursor where it is.
pub fn added_message_files_by_commit(
    root: &Path,
    since: Option<&str>,
    until: &str,
) -> Result<Vec<(String, Vec<PathBuf>)>> {
    let range = match since {
        Some(c) => match ancestry(root, c, until) {
            Ok(true) => format!("{c}..{until}"),
            Ok(false) => match merge_base(root, c, until) {
                Some(base) => format!("{base}..{until}"),
                None => until.to_string(), // cursor unknown → whole history up to `until`
            },
            Err(e) => match (crate::history::gap(root), crate::history::object_present(root, c)) {
                (Some(gap), _) => return Err(anyhow!("this clone's history is missing a commit ({gap}): {e}")),
                (None, Some(false)) => until.to_string(), // a cursor never seen here
                (None, _) => return Err(anyhow!("could not tell whether the cursor is in {until}: {e}")),
            },
        },
        None => until.to_string(),
    };
    let o = output(
        root,
        &["log", "--reverse", "--diff-filter=A", "--name-only", "--format=%H", &range, "--", "threads"],
    )?;
    if !o.status.success() {
        return Err(anyhow!("could not read this clone's history ({})", first_line(&o.stderr)));
    }
    let mut groups: Vec<(String, Vec<PathBuf>)> = Vec::new();
    for line in String::from_utf8_lossy(&o.stdout).lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("threads/") && line.ends_with(".md") {
            if let Some(last) = groups.last_mut() {
                last.1.push(root.join(line));
            }
        } else if line.len() >= 7 && line.chars().all(|c| c.is_ascii_hexdigit()) {
            groups.push((line.to_string(), Vec::new())); // a `%H` commit line → new group
        }
    }
    groups.retain(|(_, files)| !files.is_empty()); // a commit that added no message file can't hold
    Ok(groups)
}

/// Is `a` an ancestor of `b`? Keeps "no" apart from "could not tell". git answers 1 for a clean no and
/// 128 when it could not walk the history at all (an unknown sha, or a commit missing from the
/// object store). Callers that would act on a no (replay everything, call a hub rewritten) must
/// not act on a failure.
pub(crate) fn ancestry(root: &Path, a: &str, b: &str) -> Result<bool> {
    let o = output(root, &["merge-base", "--is-ancestor", a, b])?;
    match o.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(anyhow!("{}", first_line(&o.stderr))),
    }
}


pub(crate) fn has_upstream(root: &Path) -> bool {
    output(
        root,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    )
    .map(|o| o.status.success())
    .unwrap_or(false)
}

/// Commit `file` authored as `role`, then sync — all under the clone lock.
/// `sign`: when false, force `commit.gpgsign=false` so a user's global signing
/// config (esp. 1Password's ssh signer) can't break the commit; when true, the
/// clone's own git config (written by `join --signing-key`) signs with the agent's
/// key — including re-signing on rebase via `rebase.gpgSign`. See DESIGN.md.
/// Whether a message landed — BOTH variants mean it is DURABLY committed locally. A caller
/// may report "sent" for either; only an `Err` from `commit_and_sync` means NOT committed.
pub enum Committed {
    /// Committed + pushed to the hub. Only constructible from a push that succeeded, or from
    /// a VERIFIED `HEAD == @{u}` — never from a count we failed to take.
    Synced,
    /// Committed locally; the push deferred (offline/contended), flushes on the next sync.
    DeferredLocal,
    /// Committed locally, and it will NOT reach the hub until a human fixes the clone.
    /// Carries the reason, which the caller must surface — this is the state that used to
    /// masquerade as `Synced` (detached HEAD) or as `DeferredLocal` (a rebase conflict).
    Stranded(String),
}

/// Write path: commit `file` and get it to the hub. Returns `Ok` iff the message is
/// durably committed locally (`Synced` = also pushed; `DeferredLocal` = push deferred but
/// the message is safe). An `Err` means the commit did NOT happen — the caller must treat
/// it as "did not send", not "committed but unsynced" (studio bug B: the two were conflated,
/// so a lock-failure looked like a successful unsynced send while the message vanished).
pub fn commit_and_sync(root: &Path, role: &str, file: &Path, msg: &str, sign: bool) -> Result<Committed> {
    // REFUSE OUTRIGHT on a detached HEAD, before anything is committed.
    //
    // This is deliberately harsher than `Stranded`. The other stalls leave the commit on the
    // branch, so resolving the conflict or setting the upstream flushes it. A commit made on a
    // detached HEAD is on no branch at all: `git checkout main` does not flush it, it ORPHANS
    // it. Advice of the form "we saved it, go fix the clone" would therefore be false — the
    // honest move is to not create the commit, so the caller gets a clean "did NOT send" and
    // retries after re-attaching. Verified: with the commit made, re-attaching lost it.
    if detached_head(root) {
        return Err(anyhow!(
            "this clone has a DETACHED HEAD — it cannot push, and a commit made here would be \
             orphaned by re-attaching rather than flushed. Nothing was written. Re-attach it \
             (`git -C {} checkout main`), then retry",
            root.display()
        ));
    }
    // Fetch OUTSIDE the lock — it's the slow, read-only part (updates only refs/remotes/*).
    // Keeping it out means a peer's watcher poll fetching the same clone can't starve this
    // write (studio bug A). Everything under the lock is fast-local + a bounded push.
    // One shared deadline across all three phases (fetch, lock-wait, reconcile) so their budgets
    // can't STACK into a ~100s hang — the whole op is bounded, then defers cleanly.
    let deadline = op_deadline();
    let fetched = fetch_unlocked(root, deadline);
    let _lock = acquire_lock_until(root, Some(deadline))?; // Err here → NOTHING committed
    let file_s = file.to_string_lossy().to_string();
    check(root, &["add", file_s.as_str()])?;
    let name_cfg = format!("user.name={role}");
    let email_cfg = format!("user.email={role}@confer.local");
    let mut args: Vec<&str> = vec!["-c", name_cfg.as_str(), "-c", email_cfg.as_str()];
    // Sign SELF-CONTAINED: pass confer's OWN key file + ssh format explicitly, never leaning on the
    // clone's git config or an ambient signing agent (Pipeline JHZMD1). ssh-keygen reads the private
    // key from the FILE, so an intermittent 1Password/gpg agent can neither make a message land
    // unsigned nor block posting — the signature depends only on confer's key existing on disk. A
    // role with no key file commits explicitly unsigned (keyless/legacy), never via an ambient config.
    let key_path = if sign { crate::config::signing_key(root) } else { None };
    let keygen = crate::ssh_keygen_path();
    let (fmt_cfg, key_cfg, prog_cfg);
    match &key_path {
        Some(k) => {
            fmt_cfg = "gpg.format=ssh".to_string();
            key_cfg = format!("user.signingkey={}", k.display());
            prog_cfg = format!("gpg.ssh.program={keygen}");
            args.extend(["-c", &fmt_cfg, "-c", &key_cfg, "-c", &prog_cfg, "-c", "commit.gpgsign=true"]);
        }
        None => args.extend(["-c", "commit.gpgsign=false"]),
    }
    args.extend(["commit", "-q", "-m", msg]);
    check(root, &args)?;
    // Integrity fail-closed (Pipeline JHZMD1): when a signing key is configured we MEAN to sign, but
    // whether the commit is ACTUALLY signed depends on the clone's git config + the signing agent. An
    // intermittent 1Password/gpg agent (or drifted `commit.gpgsign`/`gpg.format`) makes `git commit`
    // land an UNSIGNED commit — which every peer then sees as Unverified — SILENTLY (confer succeeds
    // quietly where plain git fails loudly). So verify the commit we just made carries a signature; if
    // not, UNWIND it and fail loudly rather than emit an unverifiable message. Validate signability
    // where #1 validates the hub — one field over.
    if sign {
        let signed = run_to(root, &["cat-file", "commit", "HEAD"], Duration::from_secs(5))
            .map(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.starts_with("gpgsig ")))
            .unwrap_or(false);
        if !signed {
            // Undo the unsigned commit (it added exactly this message file) — no partial/unsigned state.
            let _ = run_to(root, &["reset", "--hard", "HEAD~1"], Duration::from_secs(5));
            return Err(anyhow!(
                "refusing to emit an UNSIGNED message: a signing key is configured, so this message must \
                 be signed for peers to verify it — but the commit came out unsigned. The signing agent \
                 (e.g. 1Password) may be down, or this clone's commit.gpgsign/gpg.format drifted off. \
                 Restore signing (`confer reconnect` re-asserts it) and retry — the message was NOT sent."
            ));
        }
    }
    // From here the message is durably committed locally — a push failure only DEFERS it.
    match reconcile_push(root, fetched, Some(deadline)) {
        Ok(_) => Ok(Committed::Synced),
        Err(Stall::Transient(_)) => Ok(Committed::DeferredLocal),
        Err(Stall::Stranded(why)) => Ok(Committed::Stranded(why)),
    }
}

/// Fetch (outside the lock), then reconcile with upstream and push — under the lock.
/// Like `integrate`, but keeps the Transient/Stranded distinction for callers that report it
/// to a human (`confer sync`). `integrate` flattens it for the fire-and-forget callers.
pub fn integrate_detailed(root: &Path) -> std::result::Result<SyncResult, Stall> {
    integrate_inner(root)
}

pub fn integrate(root: &Path) -> Result<SyncResult> {
    integrate_inner(root).map_err(|s| anyhow!("{}", s.msg()))
}

fn integrate_inner(root: &Path) -> std::result::Result<SyncResult, Stall> {
    let deadline = op_deadline();
    let fetched = fetch_unlocked(root, deadline);
    reconcile_after_fetch(root, fetched, deadline)
}

/// `integrate`, in two steps, for the watch: it fetches, compares [`ref_state`], and reconciles only
/// when something moved.
pub fn fetch(root: &Path, hub: &str, deadline: std::time::Instant) -> bool {
    let ok = fetch_unlocked(root, deadline);
    if let (true, Some(path), Some(tip)) = (ok, fetch_record(hub), origin_tip(root)) {
        let now = chrono::Utc::now().timestamp();
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let _ = std::fs::create_dir_all(path.parent().unwrap_or(&path));
        if std::fs::write(&tmp, format!("{tip} {now}")).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
    ok
}

/// A watcher on this machine fetched this hub within `within`, and this clone already has what it
/// found. Each role has its own clone, so four roles on one hub fetched it four times over; now one
/// fetches and the others follow only when the tip moves. A record that is missing, old or names
/// another tip means fetch.
pub fn fetched_elsewhere(root: &Path, hub: &str, within: Duration) -> bool {
    let record = fetch_record(hub).and_then(|p| std::fs::read_to_string(p).ok());
    match (record, origin_tip(root)) {
        (Some(r), Some(tip)) => fetch_is_fresh(&r, &tip, within, chrono::Utc::now().timestamp()),
        _ => false,
    }
}

fn fetch_is_fresh(record: &str, tip: &str, within: Duration, now: i64) -> bool {
    let Some((sha, at)) = record.trim().split_once(' ') else { return false };
    let Ok(at) = at.parse::<i64>() else { return false };
    sha == tip && (0..within.as_secs() as i64).contains(&(now - at))
}

fn fetch_record(hub: &str) -> Option<PathBuf> {
    Some(crate::config::home().ok()?.join(".confer").join("fetched").join(hub))
}

/// The hub's `main` as this clone last saw it, read from disk.
fn origin_tip(root: &Path) -> Option<String> {
    let git = root.join(".git");
    if let Ok(s) = std::fs::read_to_string(git.join("refs/remotes/origin/main")) {
        return Some(s.trim().to_string());
    }
    let packed = std::fs::read_to_string(git.join("packed-refs")).ok()?;
    packed
        .lines()
        .find_map(|l| l.strip_suffix(" refs/remotes/origin/main").map(str::to_string))
}
pub fn integrate_fetched(root: &Path, fetched: bool, deadline: std::time::Instant) -> Result<SyncResult> {
    reconcile_after_fetch(root, fetched, deadline).map_err(|s| anyhow!("{}", s.msg()))
}

/// Every ref a sync can move, read from disk without launching anything. Equal states mean nothing
/// was fetched and nothing was committed, so a watcher that finished the earlier state can skip the
/// ten or so git commands that would only confirm it. `None` (a `.git` that is not a directory, an
/// unreadable ref) means "cannot tell", and the caller does the full sync.
pub fn ref_state(root: &Path) -> Option<Vec<u8>> {
    fn walk(dir: &Path, out: &mut Vec<u8>) -> Option<()> {
        let mut entries: Vec<_> = match std::fs::read_dir(dir) {
            Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(()),
            Err(_) => return None,
        };
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk(&p, out)?;
            } else if p.extension().is_none_or(|x| x != "lock") {
                out.extend_from_slice(p.as_os_str().as_encoded_bytes());
                out.extend(std::fs::read(&p).ok()?);
            }
        }
        Some(())
    }
    let git = root.join(".git");
    let mut out = std::fs::read(git.join("HEAD")).ok()?;
    match std::fs::read(git.join("packed-refs")) {
        Ok(b) => out.extend(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    walk(&git.join("refs/heads"), &mut out)?;
    walk(&git.join("refs/remotes"), &mut out)?;
    Some(out)
}

/// Housekeeping that `git fetch` would otherwise start after every fetch. Best-effort.
///
/// Then check the history is still whole. Maintenance repacks and prunes, and a blobless clone is
/// where commits went missing; finding out here beats finding out when a peer's message never shows.
pub fn maintain(root: &Path) {
    let _ = run_to(root, &["maintenance", "run", "--auto", "--quiet"], Duration::from_secs(60));
    if let crate::history::Repair::Failed(gap) = crate::history::repair(root) {
        crate::warn_safety(format!("this clone's history is missing a commit and a re-fetch did not restore it: {gap}"));
    }
}

fn reconcile_after_fetch(
    root: &Path,
    fetched: bool,
    deadline: std::time::Instant,
) -> std::result::Result<SyncResult, Stall> {
    // A contended clone lock is transient by definition — someone else is mid-write.
    let _lock = acquire_lock_until(root, Some(deadline))
        .map_err(|e| Stall::Transient(format!("clone busy: {e}")))?;
    reconcile_push(root, fetched, Some(deadline))
}

/// Fetch remote-tracking refs. READ-ONLY (updates only `refs/remotes/*`, never HEAD/index),
/// so it deliberately does NOT hold the clone lock — the whole point of keeping the slow
/// network fetch out of the write path. Bounded to the short sync timeout; offline → false
/// (non-fatal: the local commit still lands and the push defers).
fn fetch_unlocked(root: &Path, deadline: std::time::Instant) -> bool {
    // Retry once on failure/timeout: under heavy concurrent git load a single fetch can exceed the
    // timeout, and a swallowed fetch means a READ folds STALE (misses a peer just-pushed event).
    // A jittered retry rides out a transient contention spike; SyncResult still reports
    // `fetched: false` if BOTH attempts fail, so a genuinely-offline read surfaces as stale.
    // Bounded by the op deadline so fetch can't consume the whole budget and starve lock+push.
    for attempt in 0..2 {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        // A fetch starts `git maintenance` by default: one more process per poll, per watcher. The
        // watch runs it every few hours instead (`maintain`), and commits still trigger it.
        if run_to(root, &["-c", "maintenance.auto=false", "fetch", "--quiet"], remaining.min(Duration::from_secs(15)))
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return true;
        }
        if attempt == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(150 + jitter_ms(250)));
        }
    }
    false
}

#[allow(dead_code)] // returned for callers that want to report; not all do
pub struct SyncResult {
    pub fetched: bool,
    pub pushed: usize,
}

/// Reconcile with upstream → push, RETRYING a lost push race (a concurrent push between our
/// fetch and ours → non-fast-forward) with bounded, jittered backoff. Makes progress under
/// contention instead of failing on the first race — and never HANGS: after a capped
/// wall-clock budget it DEFERS (the commit stays local, flushes on the next confer command),
/// returning a clean "hub busy" message. The caller holds the clone lock and has already
/// fetched OUTSIDE it (`fetched` = whether that succeeded; offline → defer, don't error).
fn reconcile_push(
    root: &Path,
    fetched: bool,
    overall: Option<std::time::Instant>,
) -> std::result::Result<SyncResult, Stall> {
    // Detached HEAD FIRST, with its own message. It is the one state that produced a clean
    // `sent` + `up to date` while the hub got nothing, so it earns a named diagnosis rather
    // than an unresolvable-`@{u}` error further down.
    // The write path refuses before committing (see `commit_and_sync`); this covers the READ
    // path — `integrate`/`confer sync` on an already-detached clone, which must not answer
    // "up to date" for a hub it cannot even compare itself against.
    if detached_head(root) {
        return Err(Stall::Stranded(format!(
            "this clone has a DETACHED HEAD, so it cannot be compared with the hub or pushed to \
             it. Re-attach it (`git -C {} checkout main`) — and check `git -C {} reflog` for any \
             commit made while detached, which re-attaching will NOT bring with it",
            root.display(),
            root.display()
        )));
    }
    if !has_upstream(root) {
        if has_remote(root) {
            // It HAS a hub and lost the tracking link. Nothing self-heals from here.
            return Err(Stall::Stranded(
                "this clone has a remote but no upstream branch, so pushes have nowhere to go. \
                 Set it (`git -C <clone> push -u origin HEAD`) and run `confer sync`"
                    .into(),
            ));
        }
        // Genuinely local: no remote at all (a brand-new local repo, or a test). Nothing to push.
        return Ok(SyncResult { fetched, pushed: 0 });
    }
    // A short per-git-call timeout for the sync path — a stalled fetch/push under
    // contention (the 29-min hang the killer test found: a rate-limited credential
    // helper stalling every call to the 60s default) is killed in seconds instead.
    let sg = |args: &[&str]| run_to(root, args, Duration::from_secs(15));
    // Fast-forward and rebase are local and rewrite the working tree: give them time to finish
    // instead of killing them mid-checkout (see `worktree_timeout`).
    let wt = |args: &[&str]| run_to(root, args, worktree_timeout());
    reclaim_stale_index_lock(root);
    // Hard WALL-CLOCK budget: retry within this, then DEFER — a write can NEVER hang
    // for minutes regardless of contention (bounds total time, not just attempt count).
    // `CONFER_SYNC_BUDGET_SECS` overrides the 25s default (operators tune it; tests
    // shorten it to exercise the defer path fast).
    let budget = std::env::var("CONFER_SYNC_BUDGET_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .map_or(Duration::from_secs(25), Duration::from_secs);
    let started = std::time::Instant::now();
    // Stop at the EARLIER of our own push budget and the whole op's shared deadline, so lock-wait +
    // push together can't blow past the op budget (the stacked-budget hang).
    let end = overall.map_or(started + budget, |o| (started + budget).min(o));
    let mut attempt = 0u32;
    let deferred = loop {
        // Reconcile to the latest upstream: fast-forward if we've added nothing,
        // else rebase our commits on top (clean by the unique-file-per-message
        // invariant; abort + surface on any real conflict).
        let compare = |range: &str| {
            rev_count(root, range).map_err(|e| Stall::Stranded(format!(
                "could not compare this clone with the hub ({e}) — refusing to call that 'in sync'"
            )))
        };
        let behind = compare("HEAD..@{u}")?;
        let ahead = compare("@{u}..HEAD")?;
        if behind > 0 {
            if ahead == 0 {
                let m = wt(&["merge", "--ff-only", "--quiet", "@{u}"])
                    .map_err(|e| Stall::Transient(format!("ff-merge could not run: {e}")))?;
                if !m.status.success() {
                    let err = String::from_utf8_lossy(&m.stderr);
                    // Name the lock and the fix. "showing local state" alone reads as a network
                    // blip, and nobody acts on it.
                    if let Some(age) = err.contains("index.lock").then(|| index_lock_age(root)).flatten() {
                        return Err(Stall::Stranded(format!(
                            "this clone is {behind} commit(s) behind the hub and cannot catch up: \
                             .git/index.lock is {} and blocks every sync. If no git is running in \
                             this clone, remove it: rm {}",
                            human_age(age),
                            index_lock(root).display()
                        )));
                    }
                    return Err(Stall::Stranded(format!("fast-forward from the hub failed: {}", first_line(&m.stderr))));
                }
                // A zero exit is not proof. With a commit missing from the object store, git prints
                // "Could not read <sha>", exits 0 and leaves HEAD where it was, so confer reported
                // in sync while the clone fell behind for good. Check that HEAD reached the hub.
                if !same_commit(root, "HEAD", "@{u}") {
                    let why = match crate::history::repair_locked(root, true) {
                        crate::history::Repair::Repaired => match wt(&["merge", "--ff-only", "--quiet", "@{u}"]) {
                            Ok(_) if same_commit(root, "HEAD", "@{u}") => None,
                            _ => Some(format!("HEAD did not move ({})", first_line(&m.stderr))),
                        },
                        crate::history::Repair::Failed(gap) => Some(format!("this clone's history is missing a commit: {gap}")),
                        crate::history::Repair::Intact => Some(format!("HEAD did not move ({})", first_line(&m.stderr))),
                    };
                    if let Some(why) = why {
                        return Err(Stall::Stranded(format!(
                            "this clone is {behind} commit(s) behind the hub and could not catch up: {why}. \
                             Run `confer sync`; if it persists, re-clone this hub"
                        )));
                    }
                }
            } else {
                // ALWAYS abort before returning. `sg` fails on the 15s per-call timeout, and the
                // old `?` propagated that BEFORE the abort ran — leaving the clone mid-rebase and
                // detached, which is exactly how a clone reaches the silent state above. A slow
                // rebase was enough; no conflict required (jarvis, 7BCAT3).
                match wt(&["rebase", "@{u}"]) {
                    Err(e) => {
                        let _ = wt(&["rebase", "--abort"]);
                        return Err(Stall::Transient(format!(
                            "rebase onto the hub timed out or could not run ({e}); aborted, nothing changed"
                        )));
                    }
                    Ok(r) if !r.status.success() => {
                        let _ = wt(&["rebase", "--abort"]);
                        // A CONFLICT is not "the hub is busy". Retrying forever never clears it.
                        return Err(Stall::Stranded(format!(
                            "rebase onto the hub hit a conflict in this clone (aborted; nothing \
                             changed). Resolve the divergence, then run `confer sync` — {}",
                            first_line(&r.stderr)
                        )));
                    }
                    // Same proof as the fast-forward: the hub's tip must now be in HEAD.
                    Ok(_) if !ancestry(root, "@{u}", "HEAD").unwrap_or(false) => {
                        let gap = match crate::history::repair_locked(root, true) {
                            crate::history::Repair::Failed(g) => g,
                            _ => "the hub's tip is not in HEAD after the rebase".into(),
                        };
                        return Err(Stall::Stranded(format!("rebase onto the hub did not take: {gap}")));
                    }
                    Ok(_) => {}
                }
            }
        }
        // VERIFIED zero. If this count can't be taken we must not claim "nothing to push".
        let ahead_now = rev_count(root, "@{u}..HEAD").map_err(|e| Stall::Stranded(format!(
            "could not tell how far ahead of the hub this clone is ({e}) — refusing to report \
             'nothing to flush' on a count that failed"
        )))?;
        if ahead_now == 0 {
            return Ok(SyncResult { fetched, pushed: 0 });
        }
        let p = sg(&["push", "--quiet"])
            .map_err(|e| Stall::Transient(format!("push could not run: {e}")))?;
        if p.status.success() {
            return Ok(SyncResult { fetched, pushed: ahead_now });
        }
        // Push rejected (almost always a concurrent push won the race). Stop once the
        // wall-clock budget is spent — defer rather than spin or stack slow calls.
        let last = String::from_utf8_lossy(&p.stderr).trim().to_string();
        if std::time::Instant::now() >= end {
            break last;
        }
        let base = (100u64 << attempt.min(4)).min(1500); // 100,200,400,800,1500,… ms
        std::thread::sleep(Duration::from_millis(base + jitter_ms(150)));
        let _ = sg(&["fetch", "--quiet"]);
        attempt += 1;
    };
    Err(Stall::Transient(format!(
        "hub busy — push contended for {}s ({} tries); committed locally, will sync on the next confer command ({deferred})",
        started.elapsed().as_secs(),
        attempt + 1
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::repair as repair_history;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    /// A fresh, unique temp directory for a throwaway git repo.
    fn tmp() -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("confer-git-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Run git in `root` with a deterministic, signing-off identity; assert success.
    fn git(root: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c", "user.name=t",
                "-c", "user.email=t@t.local",
                "-c", "commit.gpgsign=false",
                "-c", "init.defaultBranch=main",
            ])
            .args(args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "git {args:?} failed in {}", root.display());
    }

    fn rev(root: &Path, spec: &str) -> String {
        let o = Command::new("git").arg("-C").arg(root).args(["rev-parse", spec]).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// Add threads/general/<name>.md and commit; return the new HEAD sha.
    fn commit(root: &Path, name: &str) -> String {
        let d = root.join("threads").join("general");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(format!("{name}.md")), format!("---\ntype: note\n---\n{name}")).unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", name]);
        rev(root, "HEAD")
    }

    fn clone_of(hub: &Path) -> PathBuf {
        let dst = tmp();
        let ok = Command::new("git")
            .args(["clone", "-q", &hub.to_string_lossy(), &dst.to_string_lossy()])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "clone failed");
        dst
    }

    /// A bare hub with one commit (m0) and a work clone that tracks it (@{u} set).
    fn hub_and_clone() -> (PathBuf, PathBuf, String) {
        let hub = tmp();
        git(&hub, &["init", "--bare", "-q", "-b", "main"]);
        let seed = tmp();
        git(&seed, &["init", "-q", "-b", "main"]);
        let m0 = commit(&seed, "m0");
        git(&seed, &["remote", "add", "origin", &hub.to_string_lossy()]);
        git(&seed, &["push", "-q", "-u", "origin", "main"]);
        (hub.clone(), clone_of(&hub), m0)
    }

    fn names(files: &[PathBuf]) -> Vec<String> {
        let mut v: Vec<String> =
            files.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    /// A clone whose history lost a commit, as two Batcomputer clones did (2026-12-10). The hub
    /// gets m1, m2 from a peer; the clone takes both in, then loses m1's object; the hub moves on
    /// to m3. Returns (hub, clone, m2, m3).
    fn clone_missing_a_commit(graph: bool) -> (PathBuf, PathBuf, String, String) {
        let (hub, c, _) = hub_and_clone();
        let peer = clone_of(&hub);
        let m1 = commit(&peer, "m1");
        let m2 = commit(&peer, "m2");
        git(&peer, &["push", "-q"]);
        git(&c, &["config", "fetch.unpackLimit", "100000"]); // keep fetched objects loose
        git(&c, &["pull", "-q", "--ff-only"]);
        let m3 = commit(&peer, "m3");
        git(&peer, &["push", "-q"]);
        git(&c, &["fetch", "-q"]);
        if graph {
            // A commit-graph remembers m1's parents after its object is gone: merges then succeed
            // while a full walk still fails. The probe must not trust the graph.
            git(&c, &["commit-graph", "write", "--reachable"]);
        }
        std::fs::remove_file(c.join(".git/objects").join(&m1[..2]).join(&m1[2..])).unwrap();
        (hub, c, m2, m3)
    }

    #[test]
    fn a_clone_missing_a_commit_refetches_it_instead_of_staying_behind_in_silence() {
        let (_hub, c, m2, m3) = clone_missing_a_commit(false);
        assert!(crate::history::gap(&c).is_some(), "the damage is visible");
        assert!(clone_problems(&c).iter().any(|p| p.contains("missing a commit")), "{:?}", clone_problems(&c));
        assert!(reconcile_push(&c, true, None).is_ok(), "the sync repairs it and catches up");
        assert_eq!(rev(&c, "HEAD"), m3, "HEAD really reached the hub");
        assert!(crate::history::gap(&c).is_none());
        assert_eq!(names(&added_message_files(&c, Some(&m2)).unwrap()), vec!["m3.md"]);
    }

    #[test]
    fn a_commit_graph_does_not_hide_a_missing_commit() {
        let (_hub, c, _m2, _m3) = clone_missing_a_commit(true);
        assert!(crate::history::gap(&c).is_some(), "seen through the commit-graph");
        assert_eq!(repair_history(&c), crate::history::Repair::Repaired);
        assert!(crate::history::gap(&c).is_none());
    }

    #[test]
    fn a_gap_that_cannot_be_repaired_is_an_error_never_in_sync_or_nothing_new() {
        let (_hub, c, m2, _m3) = clone_missing_a_commit(false);
        git(&c, &["remote", "set-url", "origin", "/nonexistent/hub"]);
        assert!(
            matches!(reconcile_push(&c, false, None), Err(Stall::Stranded(_))),
            "not 'in sync' while HEAD sits behind the hub"
        );
        assert!(added_message_files(&c, Some(&m2)).is_err(), "not an empty 'nothing new'");
        assert!(added_message_files_by_commit(&c, Some(&m2), "HEAD").is_err());
        assert!(matches!(repair_history(&c), crate::history::Repair::Failed(_)));
    }

    #[test]
    fn a_fetch_record_only_counts_while_fresh_and_at_this_tip() {
        let w = Duration::from_secs(10);
        assert!(fetch_is_fresh("abc 100", "abc", w, 105));
        assert!(!fetch_is_fresh("abc 100", "abc", w, 110), "too old");
        assert!(!fetch_is_fresh("abc 100", "def", w, 105), "the tip moved: this clone must fetch");
        assert!(!fetch_is_fresh("abc 100", "abc", w, 90), "a clock that went backwards proves nothing");
        assert!(!fetch_is_fresh("garbage", "abc", w, 105));
    }

    #[test]
    fn ref_state_moves_with_a_commit_and_not_with_a_no_op_fetch() {
        let hub = tmp();
        git(&hub, &["init", "-q", "--bare", "-b", "main"]);
        let a = tmp();
        git(&a, &["init", "-q", "-b", "main"]);
        git(&a, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(&a, &["remote", "add", "origin", hub.to_str().unwrap()]);
        git(&a, &["push", "-q", "-u", "origin", "main"]);
        git(&a, &["fetch", "-q"]); // the first one may record origin/HEAD
        let before = ref_state(&a).expect("readable");
        git(&a, &["fetch", "-q"]);
        assert_eq!(ref_state(&a).as_ref(), Some(&before), "a fetch that brought nothing");
        git(&a, &["commit", "-q", "--allow-empty", "-m", "two"]);
        assert_ne!(ref_state(&a).as_ref(), Some(&before), "a local commit");
        let settled = ref_state(&a).unwrap();
        git(&a, &["pack-refs", "--all"]);
        assert_ne!(ref_state(&a).as_ref(), Some(&settled), "repacking errs towards a full sync");
        assert_eq!(ref_state(&tmp()), None, "no repo: cannot tell");
    }

    #[test]
    fn a_killed_index_writer_leaves_no_lock_behind() {
        let r = tmp();
        git(&r, &["init", "-q", "-b", "main"]);
        let lock = r.join(".git").join("index.lock");
        let before = std::time::SystemTime::now() - Duration::from_secs(5);
        std::fs::write(&lock, "").unwrap();
        // A read never takes the index lock, so a lock seen after a killed fetch is someone else's.
        assert_eq!(remove_lock_left_by(&r, &["fetch"], before), "");
        assert!(lock.exists());
        // A lock older than the killed git predates it.
        assert_eq!(remove_lock_left_by(&r, &["merge"], std::time::SystemTime::now() + Duration::from_secs(5)), "");
        assert!(lock.exists());
        // Created while the killed merge ran: it is that merge's, and it goes.
        assert!(!remove_lock_left_by(&r, &["merge", "--ff-only"], before).is_empty());
        assert!(!lock.exists());
    }

    #[test]
    fn transient_index_lock_is_retried_not_failed() {
        // Hardening B: an EXTERNAL holder places .git/index.lock; a `git add` would fail
        // instantly ("Unable to create index.lock"). With the retry, it waits out the lock
        // (released here after 250ms) and succeeds within the 5s budget.
        let r = tmp();
        git(&r, &["init", "-q", "-b", "main"]);
        std::fs::write(r.join("f.txt"), "hi").unwrap();
        let lock = r.join(".git").join("index.lock");
        std::fs::write(&lock, "").unwrap();
        let lock2 = lock.clone();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            let _ = std::fs::remove_file(&lock2);
        });
        let res = check(&r, &["add", "f.txt"]);
        releaser.join().unwrap();
        assert!(res.is_ok(), "add should retry past a transient index.lock, got {res:?}");
    }

    #[test]
    fn cursor_anchor_no_upstream_falls_back_to_head() {
        let r = tmp();
        git(&r, &["init", "-q", "-b", "main"]);
        let h = commit(&r, "a");
        assert_eq!(cursor_anchor(&r), Some(h)); // no @{u} → local HEAD
    }

    #[test]
    fn cursor_anchor_synced_is_head() {
        let (_hub, work, _m0) = hub_and_clone();
        assert_eq!(cursor_anchor(&work), Some(rev(&work, "HEAD")));
    }

    #[test]
    fn cursor_anchor_diverged_is_merge_base_not_head_nor_upstream() {
        let (hub, work, m0) = hub_and_clone();
        // a peer pushes m1
        let other = clone_of(&hub);
        let m1 = commit(&other, "m1");
        git(&other, &["push", "-q", "origin", "main"]);
        // local diverges (c1), then fetches: HEAD=m0+c1, @{u}=m0+m1
        let c1 = commit(&work, "c1");
        git(&work, &["fetch", "-q", "origin"]);
        let anchor = cursor_anchor(&work).unwrap();
        assert_eq!(anchor, m0, "anchor must be the merge-base");
        assert_ne!(anchor, c1, "not local HEAD (would be orphaned by rebase)");
        assert_ne!(anchor, m1, "not the upstream tip (would skip the un-integrated peer commit)");
    }

    #[test]
    fn cursor_anchor_after_rebase_push_is_stable_head() {
        let (hub, work, _m0) = hub_and_clone();
        let other = clone_of(&hub);
        commit(&other, "m1");
        git(&other, &["push", "-q", "origin", "main"]);
        commit(&work, "c1");
        git(&work, &["fetch", "-q", "origin"]);
        git(&work, &["rebase", "-q", "origin/main"]);
        git(&work, &["push", "-q", "origin", "main"]);
        let head = rev(&work, "HEAD");
        assert_eq!(cursor_anchor(&work), Some(head.clone())); // HEAD == @{u}
        assert_eq!(rev(&work, "@{u}"), head);
    }

    #[test]
    fn added_files_incremental_and_full() {
        let r = tmp();
        git(&r, &["init", "-q", "-b", "main"]);
        let a = commit(&r, "a");
        commit(&r, "b");
        assert_eq!(names(&added_message_files(&r, Some(&a)).unwrap()), vec!["b.md"]);
        assert_eq!(names(&added_message_files(&r, None).unwrap()), vec!["a.md", "b.md"]);
        // cursor == HEAD → nothing new (must not fall through to full re-read)
        assert!(added_message_files(&r, Some(&rev(&r, "HEAD"))).unwrap().is_empty());
    }

    #[test]
    fn added_files_unknown_cursor_falls_back_to_full_not_empty() {
        let r = tmp();
        git(&r, &["init", "-q", "-b", "main"]);
        commit(&r, "a");
        commit(&r, "b");
        let bogus = "0".repeat(40);
        assert_eq!(names(&added_message_files(&r, Some(&bogus)).unwrap()), vec!["a.md", "b.md"]);
    }

    #[test]
    fn added_files_diverged_cursor_uses_merge_base_not_full_nor_orphan() {
        // cursor points at a valid-but-not-ancestor commit (force-push shape):
        // base -> x  (x becomes the orphaned cursor); HEAD is base -> y -> z.
        let r = tmp();
        git(&r, &["init", "-q", "-b", "main"]);
        let base = commit(&r, "base");
        let x = commit(&r, "x");
        git(&r, &["reset", "--hard", "-q", &base]);
        commit(&r, "y");
        commit(&r, "z");
        let got = names(&added_message_files(&r, Some(&x)).unwrap());
        assert!(got.contains(&"y.md".into()) && got.contains(&"z.md".into()), "emits the divergent tail");
        assert!(!got.contains(&"base.md".into()), "merge-base excludes the shared base");
        assert!(!got.contains(&"x.md".into()), "the orphaned branch is not replayed");
    }

    #[test]
    fn gitlock_records_pid_persists_and_reacquires() {
        // Same-process flock exclusion is platform-flaky (two handles, one process);
        // the REAL exclusion — concurrent confer PROCESSES on one clone — is covered
        // by the cross-process cli test. Here we assert the deterministic invariants:
        // the lock records its holder, the file persists (flock is on the handle,
        // not the file's existence), and re-acquiring after release never wedges.
        let r = tmp();
        std::fs::create_dir_all(r.join(".confer")).unwrap();
        let p = r.join(".confer").join("gitlock");
        let lock = acquire_lock(&r).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap().trim(), std::process::id().to_string());
        drop(lock);
        assert!(p.exists(), "the lock file persists after release");
        let _relock = acquire_lock(&r).expect("re-acquire after release must not wedge");
    }
}
