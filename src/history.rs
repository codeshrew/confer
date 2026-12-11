//! A clone whose object store lost history: find the gap, re-fetch it from the hub.

use crate::gitcmd::{acquire_lock_until, first_line, has_upstream, head, output_env, run_to};
use std::path::Path;
use std::time::Duration;

/// A commit this clone's history needs but its object store lacks, or None when HEAD and the hub's
/// tip can both be walked to the root. `None` also when it could not tell (no git, no commits).
///
/// It happened on Batcomputer (2026-12-10): one commit vanished from two blobless clones, and git
/// got quietly worse from there. `git merge --ff-only` printed "Could not read <sha>" and exited 0
/// without moving HEAD, so every sync reported success while the clone stayed put, and the reader
/// found nothing new. Peers' messages sat unseen for days. `rev-list` never fetches a missing
/// commit on its own, so it sees exactly what the merge saw. The commit-graph is turned off for the
/// walk: it records parents, so a walk through it can succeed past a commit whose object is gone.
pub fn gap(root: &Path) -> Option<String> {
    head(root).ok()?;
    let mut args = vec!["-c", "core.commitGraph=false", "rev-list", "--count", "HEAD"];
    if has_upstream(root) {
        args.push("@{u}");
    }
    let o = run_to(root, &args, Duration::from_secs(60)).ok()?;
    (!o.status.success()).then(|| first_line(&o.stderr))
}

/// Is `sha` in this clone's object store? Never fetches it to find out.
pub(crate) fn object_present(root: &Path, sha: &str) -> Option<bool> {
    let o = output_env(root, &["cat-file", "-e", sha], &[("GIT_NO_LAZY_FETCH", "1")]).ok()?;
    Some(o.status.success())
}

/// What [`repair`] managed.
#[derive(Debug, PartialEq)]
pub enum Repair {
    /// Nothing was missing.
    Intact,
    /// Re-fetched from the hub; the history now walks cleanly.
    Repaired,
    /// Still missing: offline, a commit the hub never had, a busy clone, or a re-fetch tried too
    /// recently.
    Failed(String),
}

/// Bring back commits missing from this clone's object store by fetching everything again, as a
/// fresh clone would (`fetch --refetch`, keeping a blobless clone's filter). A hub is small, so this
/// takes a second or two. Takes the clone lock: a re-fetch rewrites the pack store, and a merge
/// running beside it could fail on an object in flight.
pub fn repair(root: &Path) -> Repair {
    if gap(root).is_none() {
        return Repair::Intact;
    }
    match acquire_lock_until(root, Some(std::time::Instant::now() + Duration::from_secs(20))) {
        Ok(_lock) => repair_locked(root, false),
        Err(e) => Repair::Failed(format!("the clone is busy ({e}); will retry")),
    }
}

/// [`repair`] for a caller that already holds the clone lock. `force` re-fetches even when
/// the walk looks whole: a merge that did not move HEAD is evidence enough.
///
/// At most once per ten minutes per clone, success or not, so an offline machine, or something
/// that keeps pruning the same object, cannot turn every poll into a full re-fetch.
pub(crate) fn repair_locked(root: &Path, force: bool) -> Repair {
    let found = gap(root);
    if found.is_none() && !force {
        return Repair::Intact;
    }
    let what = found.unwrap_or_else(|| "a fast-forward that did not move HEAD".into());
    let marker = root.join(".git").join("confer-refetch");
    let recent = std::fs::metadata(&marker)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < Duration::from_secs(600));
    if recent {
        return Repair::Failed(format!("{what} (a re-fetch already ran in the last ten minutes)"));
    }
    let _ = std::fs::write(&marker, b"");
    // No remote named: `fetch` picks the branch's own remote, the one `@{u}` tracks.
    let fetched = run_to(root, &["-c", "maintenance.auto=false", "fetch", "--refetch", "--quiet"], Duration::from_secs(60))
        .map(|o| o.status.success())
        .unwrap_or(false);
    match gap(root) {
        None if fetched => Repair::Repaired,
        None => Repair::Failed(format!("{what} (could not re-fetch from the hub)")),
        Some(still) if fetched => Repair::Failed(format!("{still} (re-fetched from the hub; it does not have it either)")),
        Some(still) => Repair::Failed(format!("{still} (could not re-fetch from the hub)")),
    }
}
