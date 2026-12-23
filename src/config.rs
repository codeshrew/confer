//! Hub/role resolution and path helpers.

use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The coordination hub clone root. `$CONFER_HUB` (if set) points hub-operating
/// commands at the hub from anywhere — so an agent living in its own code repo
/// doesn't have to `cd` into the hub first; otherwise use the enclosing repo
/// (`git rev-parse --show-toplevel`).
pub fn repo_root() -> Result<PathBuf> {
    if let Ok(h) = std::env::var("CONFER_HUB") {
        if !h.is_empty() {
            let p = PathBuf::from(&h).canonicalize().map_err(|_| {
                anyhow!("$CONFER_HUB points at '{h}', which does not exist")
            })?;
            // Validate the SAME way the cwd branch does — a stale $CONFER_HUB pointing at a
            // directory whose `.git` is gone (a clone that was moved/deleted) must fail HERE, on the
            // first syscall, NOT after a command has written a message file into it and then can't
            // commit — which orphans that file in a non-repo dir (Pipeline bug #1).
            ensure_git_repo(&p).map_err(|e| anyhow!("$CONFER_HUB '{}' {e}", p.display()))?;
            ensure_confer_hub(&p)?;
            return Ok(p);
        }
    }
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "not inside a git repository — cd into the hub clone or set $CONFER_HUB to its path"
        ));
    }
    let root = PathBuf::from(String::from_utf8(out.stdout)?.trim());
    ensure_confer_hub(&root)?;
    Ok(root)
}

/// Is `p` inside a git work tree? A hub clone whose `.git` was removed (moved/deleted clone) fails
/// this — the check that stops a write from landing in a non-repo dir (Pipeline bug #1).
fn ensure_git_repo(p: &Path) -> Result<()> {
    let inside = Command::new("git")
        .args(["-C", &p.to_string_lossy(), "rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !inside {
        return Err(anyhow!(
            "is not a git repository — a hub clone's .git is missing (the clone was moved or deleted). \
             Re-clone with `confer reconnect --hub <hub>`, or point $CONFER_HUB at a valid clone."
        ));
    }
    Ok(())
}

/// The git repo at `root` must actually be a confer hub. Without this, running confer from a NON-hub
/// repo (a product repo you happen to be in) silently treats THAT repo as the hub — the split-brain
/// footgun. A real hub (scaffolded by `clone`/`init`) always has threads/ or roles/.
fn ensure_confer_hub(root: &Path) -> Result<()> {
    if !root.join("threads").is_dir() && !root.join("roles").is_dir() {
        return Err(anyhow!(
            "the git repo ({}) is not a confer hub (no threads/ or roles/). \
             cd into your hub clone, set $CONFER_HUB=<hub-path>, or run `confer reconnect --hub <hub>`.",
            root.display()
        ));
    }
    Ok(())
}

/// Resolve the role: explicit flag → .confer/identity.json → $CONFER_ROLE.
pub fn resolve_role(explicit: Option<String>, root: &Path) -> Result<String> {
    if let Some(r) = explicit {
        if !r.is_empty() {
            return Ok(r);
        }
    }
    let id = root.join(".confer").join("identity.json");
    if let Ok(txt) = std::fs::read_to_string(&id) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
            if let Some(r) = v.get("role").and_then(|x| x.as_str()) {
                return Ok(r.to_string());
            }
        }
    }
    if let Ok(r) = std::env::var("CONFER_ROLE") {
        if !r.is_empty() {
            return Ok(r);
        }
    }
    Err(anyhow!(
        "no role resolved: pass --role/--from, run `confer join --role <role>`, or set CONFER_ROLE"
    ))
}

/// A stable, topology-proof key identifying this hub: the root-commit SHA
/// (survives remote-URL changes and URL-form differences). Falls back to a
/// sanitized origin URL / repo path if there's no commit yet.
/// The hub's DECLARED identity, read from `.confer-hub-id` in the working tree.
///
/// `hub_key` derived this from `git rev-list --max-parents=0 HEAD`, and that derivation can fail
/// permanently: on a `blob:none` promisor clone an ancestor commit object can be absent outright
/// (`Not a valid object name`), so traversal to the root cannot complete no matter how it is asked —
/// bypassing the commit-graph does not help, because the graph was reporting the failure, not causing
/// it. When that happens the old code silently answered with a URL-derived key instead, which forks
/// the whole per-hub identity namespace: watch lock, delivery cursor, read frontier, watch
/// preferences, presence and trust state. Two watchers that cannot see each other, an `inbox` that
/// clears one namespace while the watcher counts the other.
///
/// A DECLARED id needs no traversal, so nothing about the local object database can break it. It is
/// a plain checked-out file: present or absent, and absent is unambiguous.
///
/// MIGRATION SAFETY: the declared value for an existing hub MUST be its root-commit sha — the same
/// string the derivation already produces. Declaring anything else would silently repoint every
/// cursor, frontier and preference on the fleet, which is the same damage as the bug. `confer hub
/// declare-id` computes it from a healthy clone for exactly that reason.
///
/// This is only what the hub CLAIMS. Anyone who can write to a hub can put another hub's id here, so
/// `hub_key` never uses it without [`check_declared_id`].
pub fn declared_hub_id(root: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(root.join(".confer-hub-id")).ok()?;
    let id = raw.split_whitespace().next()?.to_string();
    // Only accept what this function is for: a git object id. Anything else is a corrupted or
    // hand-edited file, and guessing at it would reintroduce the silent-fork failure by another door.
    (id.len() == 40 && id.chars().all(|c| c.is_ascii_hexdigit())).then_some(id)
}

/// Where a clone remembers its own resolved root-commit id: `.git/confer-hub-key`, local to the
/// clone and never committed. Once a clone has resolved its id, it never needs git to know it again.
fn cached_key_path(root: &Path) -> Option<std::path::PathBuf> {
    let git = root.join(".git");
    git.is_dir().then(|| git.join("confer-hub-key"))
}

fn cached_hub_key(root: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(cached_key_path(root)?).ok()?;
    let id = raw.trim().to_string();
    (id.len() == 40 && id.chars().all(|c| c.is_ascii_hexdigit())).then_some(id)
}

/// How much of a declared hub id this machine can vouch for.
#[derive(Debug, PartialEq, Eq)]
pub enum DeclaredId {
    /// It is this clone's own root commit.
    Proven,
    /// The root is out of reach, but this machine resolved the same root for this hub's address
    /// before (`known_hubs`, written on join). This is the case declaring an id exists for.
    Recorded,
    /// The clone's root commit is a different one (`real`): the file names another hub.
    Refuted { real: String },
    /// The root is out of reach and nothing recorded backs the claim.
    Unproven { why: String },
}

/// Every root commit of a COMPLETE history, or why this clone cannot say. A shallow clone reports its
/// boundary commit as a root, so it counts as "cannot say". Lazy fetching is off: a partial clone with
/// a missing commit must answer now, not go to the network on every confer command.
pub fn root_commits(root: &Path) -> std::result::Result<Vec<String>, String> {
    let git = |args: &[&str]| -> std::result::Result<String, String> {
        let o = crate::gitcmd::output_env(root, args, &[("GIT_NO_LAZY_FETCH", "1")])
            .map_err(|e| format!("could not run git ({e})"))?;
        if !o.status.success() {
            let err = String::from_utf8_lossy(&o.stderr);
            return Err(format!("git failed: {}", err.lines().next().unwrap_or("(no stderr)").trim()));
        }
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    if git(&["rev-parse", "--is-shallow-repository"])? != "false" {
        return Err("this is a shallow clone, so its first commit is not here".into());
    }
    let roots: Vec<String> =
        git(&["rev-list", "--max-parents=0", "HEAD"])?.split_whitespace().map(String::from).collect();
    if roots.is_empty() {
        return Err("git reported no root commit".into());
    }
    Ok(roots)
}

/// Check a declared id against this clone's history, then against what this machine recorded for the
/// hub's address. The file is written by the hub, so neither its presence nor its being a known id
/// says anything: a second hub declaring the first one's id used to inherit its trust tier and pins.
pub fn check_declared_id(root: &Path, declared: &str) -> DeclaredId {
    match root_commits(root) {
        Ok(roots) if roots.iter().any(|r| r == declared) => DeclaredId::Proven,
        Ok(roots) => DeclaredId::Refuted { real: roots[0].clone() },
        Err(why) => {
            let recorded = crate::config_hub::current_hub_name(root)
                .ok()
                .and_then(|name| crate::knownhubs::get(&name))
                .is_some_and(|rec| rec.root == declared);
            if recorded {
                DeclaredId::Recorded
            } else {
                DeclaredId::Unproven { why }
            }
        }
    }
}

/// The key for a hub whose declared id did not hold up. Never the declared id: this hub gets a
/// namespace of its own, at the lowest tier unless its real id already has one, and the refusal is
/// said out loud. Nothing filed under the declared id is touched.
fn key_without_declared(root: &Path, declared: &str, verdict: DeclaredId) -> String {
    let short = |id: &str| id[..id.len().min(12)].to_string();
    let key = match verdict {
        DeclaredId::Refuted { real } => {
            crate::warn_trust(format!(
                "the hub at {} claims the id {}, but its first commit is {}. Ignoring the claim: \
                 trust and pinned keys saved for {} do NOT apply here. If you did not expect this, \
                 treat this hub as someone else's. If you rewrote its history yourself, run \
                 `confer hub declare-id` here and push.",
                root.display(), short(declared), short(&real), short(declared)
            ));
            real
        }
        DeclaredId::Unproven { why } => {
            // What this clone resolved for itself earlier still stands; only the claim is refused.
            let key = cached_hub_key(root).unwrap_or_else(|| url_derived_key(root));
            crate::warn_trust(format!(
                "cannot check the id {} that the hub at {} claims ({why}), and this machine has no \
                 record of it for this address. Using a separate, low-trust identity until it can be \
                 checked: saved trust, pinned keys, cursor and inbox for {} do NOT apply here. Run \
                 `git fetch --unshallow` in it (shallow clone) or `confer sync` (missing history), or re-clone.",
                short(declared), root.display(), short(declared)
            ));
            key
        }
        DeclaredId::Proven | DeclaredId::Recorded => return declared.to_string(),
    };
    if crate::tiers::get(&key).is_none() {
        let _ = crate::tiers::set_default(&key, crate::tiers::Tier::Foreign);
    }
    key
}

fn cache_hub_key(root: &Path, id: &str) {
    if let Some(p) = cached_key_path(root) {
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, id).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

pub fn hub_key(root: &Path) -> String {
    // A declared id counts once it is proven, and the proof is cached, so a later git failure cannot
    // take it away (the cache lives in `.git`, where the hub cannot write).
    if let Some(id) = declared_hub_id(root) {
        if cached_hub_key(root).as_deref() == Some(id.as_str()) {
            return id;
        }
        return match check_declared_id(root, &id) {
            DeclaredId::Proven => {
                cache_hub_key(root, &id);
                id
            }
            DeclaredId::Recorded => id,
            verdict => key_without_declared(root, &id, verdict),
        };
    }
    // Then what this clone resolved before. Deriving it again on every call is what let a TRANSIENT
    // git failure fork the namespace: on Athena (argus, 0.8.38) git hit EAGAIN under load, the key
    // fell back to the URL form, the watch lock moved with it, every plugin reader saw "no watcher"
    // there and spawned another, and the extra git load made more calls fail. A root commit never
    // changes, so once known it is cached, and a later git failure cannot change the answer.
    if let Some(id) = cached_hub_key(root) {
        return id;
    }
    if let Ok(o) = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-list", "--max-parents=0", "HEAD"])
        .output()
    {
        if o.status.success() {
            if let Some(sha) = String::from_utf8_lossy(&o.stdout).split_whitespace().next() {
                cache_hub_key(root, sha);
                return sha.to_string();
            }
        }
    }
    // A path that is GONE is not an identity fork. `hub_key` gets called on stale watch-registry
    // targets whose directory was deleted, and the resolver treated "directory absent" exactly like
    // "root sha unreadable" — so a healthy machine with dead registry siblings emitted the fork
    // warning repeatedly, for phantoms, in wording that claims THIS run's cursor and lock are
    // affected. Reported independently by studio and binnacle-macos within minutes of each other:
    // "the warning is true of the phantom and false of me, and a reader cannot tell which from the
    // text." Nothing is using a namespace for a clone that does not exist, so there is nothing to
    // warn about; the stale entries already have their own nudge (`autoheal prune`, human-verified).
    // Staying quiet here is what keeps the fork warning meaning something when it does fire.
    if !root.exists() {
        return url_derived_key(root);
    }

    // FALLING BACK IS THE BUG SURFACE, SO SAY SO. This key namespaces the watch lock, the delivery
    // cursor, the read frontier, watch preferences, presence and trust state. Silently answering with
    // a DIFFERENT key splits all of it: two watchers that cannot see each other, an `inbox` that
    // clears one namespace while the watcher counts the other, and a backlog whose count can never go
    // down — every command reporting success about the namespace it happened to touch.
    //
    // jarvis measured the same build on one box writing BOTH forms on the same day, so the choice
    // varies per invocation and nothing in the output ever said which was chosen. We do not yet know
    // what decides it (a promisor boundary where the root is unreachable is one confirmed cause; it is
    // not the only one, and concurrent git load reproduces nothing here). Until the key is declared
    // rather than derived, the least confer can do is refuse to fork identity in silence.
    let why = match Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-list", "--max-parents=0", "HEAD"])
        .output()
    {
        Err(e) => format!("could not run git ({e})"),
        Ok(o) if !o.status.success() => {
            let err = String::from_utf8_lossy(&o.stderr);
            format!("git failed: {}", err.lines().next().unwrap_or("(no stderr)").trim())
        }
        Ok(_) => "git succeeded but reported no root commit (a promisor boundary can hide it)".to_string(),
    };
    eprintln!(
        "confer: ⚠ cannot determine this hub's root-commit id ({why}) — falling back to a          URL-derived key for {}. That is a DIFFERENT identity namespace: this run's cursor, inbox,          watch lock and preferences will not be the ones a run that resolved the root sha uses.          Report this (it is a known split, cause under investigation).",
        root.display()
    );
    url_derived_key(root)
}

/// The last-resort key: the origin URL (or the path) with every non-alphanumeric byte flattened.
/// Shared by the silent missing-directory path and the loud fallback, so the two cannot drift.
fn url_derived_key(root: &Path) -> String {
    let raw = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["config", "--get", "remote.origin.url"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| root.to_string_lossy().to_string());
    slug_for_url(&raw)
}

/// Slugify a remote URL into a namespace key, CANONICALISING it first.
///
/// This used to slug `remote.origin.url` verbatim, so the same hub reached over two transports
/// produced two keys — codex found `git_github_com_..._herald_grok_git` sitting beside
/// `https___github_com_..._herald_grok_git` on pop-os, one hub with two complete state namespaces.
/// Merely changing a clone's remote URL form therefore forked its watch lock, cursor, read frontier
/// and preferences: two watchers on one hub could each hold "the" lock without seeing each other,
/// a duplicate-watcher route nobody would connect to a URL.
///
/// `canonical_hub_id` already collapses scp-form, `scheme://`, `user@`, ports, trailing `/` and
/// `.git` — it is what `known_hubs` keys by — so this reuses it rather than growing a second
/// notion of "same hub". Anything it does not recognise falls back to the old raw slug, which is
/// no worse than before.
///
/// This is a DEGRADED path either way: it is only reached when a hub has no declared id AND its
/// root commit cannot be resolved, and it announces itself loudly when it fires.
fn slug_for_url(raw: &str) -> String {
    let basis = crate::reconnect::canonical_hub_id(raw).unwrap_or_else(|| raw.to_string());
    basis
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// The strict, PIN-GRADE hub root identity for the `known_hubs` trust store (design/35). Unlike
/// [`hub_key`] — which is lenient (first-line of `rev-list`, with a URL-string fallback) because it's
/// only KEYING clones/keyrings — this refuses to guess: a multi-root history is ambiguous (which root
/// is "the" identity depends on traversal order, not on any stable rule) → hard error; an empty repo
/// is a DISTINCT state, never a URL string masquerading as a SHA (pinning that fallback before the
/// first commit lands would permanently mismatch the real root — a self-inflicted DoS). Only a single
/// unambiguous root commit is pinnable.
pub enum HubRoot {
    /// The single root-commit SHA — the pinnable identity.
    Commit(String),
    /// The repo has no commits yet — NOT pinnable (pin only after the first commit exists).
    NoCommits,
}

pub fn hub_root_strict(root: &Path) -> Result<HubRoot> {
    // A shallow clone reports its boundary commit as the root. Pinning that would file a wrong
    // identity for this address, and `check_declared_id` relies on what is recorded there.
    if crate::crosshub::is_shallow(root) {
        return Err(anyhow!(
            "{} is a shallow clone, so its root commit is not here — run `git fetch --unshallow`",
            root.display()
        ));
    }
    let o = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-list", "--max-parents=0", "HEAD"])
        .output()?;
    if !o.status.success() {
        // Distinguish a genuinely empty repo (no HEAD / no commits) from a REAL git failure (poisoned
        // PATH, wedged worktree, disk pressure). Coalescing the latter into NoCommits masks the cause
        // and can later pin a fallback that permanently mismatches the real root (red-team). Only the
        // recognized no-HEAD signatures are NoCommits; anything else is a hard error.
        let err = String::from_utf8_lossy(&o.stderr);
        if err.contains("does not have any commits yet")
            || err.contains("unknown revision")
            || err.contains("ambiguous argument 'HEAD'")
        {
            return Ok(HubRoot::NoCommits);
        }
        return Err(anyhow!(
            "could not resolve the root commit of {} (git rev-list failed): {}",
            root.display(),
            err.trim()
        ));
    }
    let out = String::from_utf8_lossy(&o.stdout);
    let roots: Vec<&str> = out.split_whitespace().collect();
    match roots.as_slice() {
        [] => Ok(HubRoot::NoCommits),
        [sha] => Ok(HubRoot::Commit((*sha).to_string())),
        many => Err(anyhow!(
            "hub at {} has {} root commits — an ambiguous/multi-root history is not a stable identity \
             and cannot be pinned; investigate before trusting it (a legitimate hub has exactly one root)",
            root.display(),
            many.len()
        )),
    }
}

/// The agent's SSH signing key path recorded at join (`.confer/identity.json`),
/// if this clone is configured to sign commits. See DESIGN.md.
pub fn signing_key(root: &Path) -> Option<PathBuf> {
    let txt = std::fs::read_to_string(root.join(".confer").join("identity.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&txt).ok()?;
    let p = v.get("signing_key")?.as_str()?;
    (!p.is_empty()).then(|| PathBuf::from(p))
}

/// The role this clone was JOINED as, read straight from its own `.confer/identity.json`.
///
/// Deliberately NOT `resolve_role`, which falls back to `$CONFER_ROLE`. Callers here are asking
/// "who owns this clone?", not "who does the caller want to act as" — and that question must never
/// be answered by an environment variable, or a stray `CONFER_ROLE` re-roles someone else's clone.
pub fn clone_role(root: &Path) -> Option<String> {
    let txt = std::fs::read_to_string(root.join(".confer").join("identity.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&txt).ok()?;
    let r = v.get("role")?.as_str()?;
    (!r.is_empty()).then(|| r.to_string())
}

pub fn home() -> Result<PathBuf> {
    std::env::var("HOME")
        .map(PathBuf::from)
        .map_err(|_| anyhow!("$HOME not set"))
}

/// An exclusive advisory flock guard for serializing a read-modify-write of shared `~/.confer`
/// state (keyring pins, presence HWM) across concurrent confer processes — otherwise a lost
/// update can silently DROP a pin, and the next read TOFU-re-pins whatever the card presents, no
/// mismatch ever surfaced (a review finding). Best-effort: on a wedged holder it gives up after a
/// bounded wait and returns `None`, so a read path degrades rather than hangs. Dropping the guard
/// (the returned file handle) releases the lock.
pub fn state_lock(lock_path: &Path) -> Option<std::fs::File> {
    use fs2::FileExt;
    if let Some(parent) = lock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(lock_path).ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Some(file),
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(_) => return None,
        }
    }
}

/// A NON-BLOCKING exclusive flock over the machine-local `~/.confer/update.lock`. Co-resident agents
/// (many roles/sessions on one host) share ONE installed `confer` binary, so a concurrent
/// self-replace would have several processes swapping the same file at once. Unlike `state_lock`,
/// this does NOT wait: if another agent already holds it, we return `None` so the caller skips
/// cleanly ("someone else on this box is updating") instead of piling on. Dropping the returned
/// handle releases the lock; a crashed holder's flock is released by the OS on exit.
pub fn try_update_lock() -> Option<std::fs::File> {
    use fs2::FileExt;
    let path = home().ok()?.join(".confer").join("update.lock");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(&path).ok()?;
    match file.try_lock_exclusive() {
        Ok(()) => Some(file),
        Err(_) => None,
    }
}

/// Machine-local "tip" signal dir — a same-machine `append` touches a file here
/// so co-resident `watch`ers wake instantly (their `notify` watches this dir),
/// bounding local latency by push+fetch instead of the poll interval. Purely
/// local; remote agents never see it and fall back to the fetch-loop.
pub fn signal_dir() -> Result<PathBuf> {
    Ok(home()?.join(".confer").join("tips"))
}

/// Touch the signal for `hub_key` (fires a filesystem event for local watchers).
pub fn touch_signal(hub_key: &str) {
    if let Ok(dir) = signal_dir() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join(hub_key), b"1");
    }
}

/// A NORMALISED key for "which machine is this", for comparing one recording against another.
///
/// A hostname is a label, not an identity, and one machine answers to several. On this fleet a
/// single Mac reports `Batman.local` from `hostname`, `Batman` from `hostname -s` and
/// `scutil --get LocalHostName`, and had a watch lock recorded under a fourth spelling,
/// `Batman.localdomain`, that none of those reproduce. Comparing the raw strings then concluded
/// two spellings of one machine were two machines — which broke `watch-status` (a live local
/// watcher reported as `other-host`) and, worse, `--replace`, which skipped killing its
/// predecessor because it believed the predecessor was on another box. Two watchers ran while
/// the registry showed one. Reported by studio and studio-markup, twice each.
///
/// Normalising at COMPARISON time rather than at storage is deliberate: records already written
/// under an old spelling start matching immediately, with no migration and no window in which
/// existing locks are orphaned. That is the lesson from the hub-id fork — a stored identity that
/// changes meaning silently repoints everything keyed by it.
pub fn host_key(host: &str) -> String {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    // Strip the local-network suffixes that the same machine is spelled with interchangeably.
    for suffix in [".local", ".localdomain", ".lan", ".home", ".internal"] {
        if let Some(stem) = h.strip_suffix(suffix) {
            if !stem.is_empty() {
                return stem.to_string();
            }
        }
    }
    h
}

/// `host_key` for THIS machine.
pub fn this_host_key() -> String {
    host_key(&hostname().unwrap_or_default())
}

/// True when `recorded` names this machine, whatever spelling it was written with.
pub fn is_this_host(recorded: &str) -> bool {
    !recorded.is_empty() && host_key(recorded) == this_host_key()
}

/// Best-effort hostname for provenance.
pub fn hostname() -> Option<String> {
    std::env::var("HOSTNAME").ok().or_else(|| {
        Command::new("hostname")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    })
}

#[cfg(test)]
mod host_key_tests {
    use super::host_key;

    #[test]
    fn one_machine_spelled_several_ways_is_one_key() {
        // The four spellings this fleet actually produced for a single Mac. `hostname` gives the
        // first, `scutil --get LocalHostName` the second, and a watch lock was found recorded
        // under the third — a form neither command reproduces.
        for h in ["Batman.local", "Batman", "Batman.localdomain", "batman.LOCAL."] {
            assert_eq!(host_key(h), "batman", "{h} should key to the same machine");
        }
    }

    #[test]
    fn genuinely_different_machines_stay_different() {
        assert_ne!(host_key("batman.local"), host_key("pop-os"));
        assert_ne!(host_key("mini.local"), host_key("batman.local"));
    }

    #[test]
    fn a_bare_suffix_is_not_stripped_to_nothing() {
        // ".local" alone has no stem; stripping it would collapse every such record together.
        assert_eq!(host_key(".local"), ".local");
        assert_eq!(host_key(""), "");
    }
}

#[cfg(test)]
mod url_key_tests {
    use super::slug_for_url;

    #[test]
    fn one_hub_reached_two_ways_gets_one_key() {
        // The exact pair codex found side by side under ~/.confer/watch/ on pop-os.
        let ssh = slug_for_url("git@github.com:codeshrew/confer-herald-grok.git");
        let https = slug_for_url("https://github.com/codeshrew/confer-herald-grok.git");
        assert_eq!(ssh, https, "same hub, two transports, must be one namespace");
    }

    #[test]
    fn ports_users_and_trailing_git_do_not_split_a_hub() {
        let a = slug_for_url("ssh://git@github.com/codeshrew/confer-lab.git");
        for form in [
            "https://github.com/codeshrew/confer-lab",
            "https://github.com/codeshrew/confer-lab/",
            "git@github.com:codeshrew/confer-lab.git",
        ] {
            assert_eq!(a, slug_for_url(form), "{form} should key the same as the ssh form");
        }
    }

    #[test]
    fn different_hubs_still_get_different_keys() {
        assert_ne!(
            slug_for_url("https://github.com/codeshrew/confer-lab.git"),
            slug_for_url("https://github.com/codeshrew/agent-coord.git")
        );
        // Same repo name under a different owner is NOT the same hub.
        assert_ne!(
            slug_for_url("https://github.com/codeshrew/confer-lab.git"),
            slug_for_url("https://github.com/someone-else/confer-lab.git")
        );
    }

    #[test]
    fn an_unrecognisable_value_still_produces_a_key() {
        // Degrading to the old raw slug is no worse than before; returning nothing would be.
        let k = slug_for_url("not a url at all");
        assert!(!k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'), "{k}");
    }
}
