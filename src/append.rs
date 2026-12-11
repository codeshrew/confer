//! `append` and its lifecycle sugar verbs (`claim`/`done`/`error`/`blocked`/`defer`):
//! arg parsing, ref/range parsing, addressing/recipient advisories, and the send path.

use anyhow::{anyhow, Result};
use std::io::{IsTerminal, Read};

/// Is stdin a socket? An agent harness hands its child an open socket on fd 0 that never reaches
/// EOF, so reading it to EOF hangs forever. A shell redirect is a regular file and a pipe is a FIFO;
/// neither is a socket, so the documented `< body.md` and `cmd | confer` paths are unaffected.
/// Non-Unix has no equivalent footgun here, so it answers `false` rather than guessing.
#[cfg(unix)]
fn stdin_is_socket() -> bool {
    // SAFETY: fstat on a borrowed fd we neither take ownership of nor close.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        libc::fstat(libc::STDIN_FILENO, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFSOCK
    }
}
#[cfg(not(unix))]
fn stdin_is_socket() -> bool {
    false
}
use std::path::Path;

use crate::append_ref;
use crate::cli::{CreateArgs, LifecycleArgs};
use crate::projection::claimants;
use crate::schema::{valid_project_tag, Frontmatter, Message, TYPES};
use crate::{
    config, gitcmd, groups, hint, id_matches, is_full_ulid, is_reserved_name, now, repos,
    resolve_unique, roster, secrets, short_id, store, truncate, valid_slug,
    warn_if_watch_should_be_live,
};

pub(crate) struct AppendArgs {
    pub(crate) msg_type: String,
    pub(crate) text: Option<String>,
    /// read the body verbatim from a file — mutually exclusive with `text` and bypasses
    /// the stdin fallback (never combined with piped stdin).
    pub(crate) body_file: Option<String>,
    pub(crate) summary: Option<String>,
    /// read the summary verbatim from a file — mutually exclusive with `summary`.
    pub(crate) summary_file: Option<String>,
    pub(crate) to: Vec<String>,
    pub(crate) cc: Vec<String>,
    pub(crate) priority: Option<String>,
    pub(crate) topic: Option<String>,
    /// opaque cross-request grouping tag — validated against `schema::valid_project_tag`,
    /// otherwise never interpreted (no registry, no default from `topic`/cwd).
    pub(crate) project: Option<String>,
    pub(crate) reply_to: Option<String>,
    pub(crate) of: Option<String>,
    pub(crate) supersedes: Option<String>,
    pub(crate) from: Option<String>,
    pub(crate) src: Option<String>,
    pub(crate) refs: Vec<String>,
    pub(crate) allow_empty_body: bool,
    pub(crate) resolution: Option<String>,
    pub(crate) defer: bool,
    /// override the secret-shape lint (post even if the body looks like it has a key).
    pub(crate) allow_secret: bool,
    /// design/44 §1.1: capture EVERY `--ref`'s identity from this dir instead of the
    /// mapped clone (message-wide; only applies to refs whose repo identity matches it).
    pub(crate) ref_from: Option<String>,
    /// design/44 §2: downgrade the write-time integrity gate from a hard FAIL to a
    /// warning + auto-embed of the working-tree content actually referenced.
    pub(crate) allow_dirty: bool,
    /// design/45 §1.3: attach a prepared unified diff (file path, or `-` for stdin) as a
    /// `confer-patch` — requires `patch_repo`.
    pub(crate) patch: Option<String>,
    /// the `repos/<slug>` `patch` is against (design/45 §1.3).
    pub(crate) patch_repo: Option<String>,
    /// raise `patch`'s size gate to the hard cap (design/45 §1.2).
    pub(crate) allow_large_patch: bool,
    /// send anyway when `--from` names a role this clone has no identity for (M5), or resolve a
    /// request another role holds. "I mean it" — never a default.
    pub(crate) force: bool,
}

/// Warn (non-fatally) when a message's addressees can't receive it in THIS hub:
/// a named `--to`/`--cc` role that hasn't joined, or a broadcast/group that
/// resolves to no one but the sender. This is the guardrail for the split-brain
/// footgun — an agent posting into the wrong repo/hub (e.g. the product repo
/// instead of the coordination hub), where its intended peers aren't present, so
/// the message is silently stranded. Deliberately a **warning**, not an error:
/// a role may legitimately join later, and leaving a note for an arriving agent
/// is a valid use — but the far more common cause is being in the wrong hub, and
/// naming the hub + who's actually joined makes that obvious. See DESIGN.md.
fn recipient_advisory(
    root: &std::path::Path,
    roster: &roster::Roster,
    grps: &groups::Groups,
    from: &str,
    to: &[String],
    cc: &[String],
    summary: &str,
) {
    // Nothing addressed → a topic-only post; there's no delivery claim to check.
    if to.is_empty() && cc.is_empty() {
        return;
    }
    let hub = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("this hub");
    let mut known: Vec<&str> = roster.keys().map(String::as_str).collect();
    known.sort_unstable();
    // Reachable peers = every joined role other than the sender.
    let has_other_peer = known.iter().any(|r| *r != from);

    let mut unknown: Vec<&str> = Vec::new(); // named roles that haven't joined
    let mut broadcast_empty = false; // `all`/group that reaches no one but you
    for t in to.iter().chain(cc.iter()) {
        if t == from {
            continue; // self-addressing is odd but not a delivery failure
        }
        if is_reserved_name(t) {
            // `all` — reaches every other joined role.
            broadcast_empty |= !has_other_peer;
        } else if let Some(members) = grps.get(t) {
            // a group — reachable if any member (other than you) has joined.
            broadcast_empty |= !members.iter().any(|m| m != from && roster.contains_key(m));
        } else if !roster.contains_key(t) {
            unknown.push(t);
        }
    }
    unknown.sort_unstable();
    unknown.dedup();
    if unknown.is_empty() && !broadcast_empty {
        return;
    }

    if !unknown.is_empty() {
        let names = unknown
            .iter()
            .map(|r| format!("'{r}'"))
            .collect::<Vec<_>>()
            .join(", ");
        if known.is_empty() {
            // Zero joined roles is the REAL diagnosis — lead with the wrong-hub signal instead of
            // burying "(none yet)" under a per-recipient caveat (Pipeline bug #2). Still non-fatal: a
            // brand-new hub whose peer cards haven't git-propagated yet legitimately looks like this.
            eprintln!(
                "confer: warning — hub '{hub}' has NO joined roles yet, so NOBODY (including {names}) will \
                 receive this. Either you're pointed at the WRONG hub (check $CONFER_HUB / `confer clones`), \
                 or you're the first to arrive and peers' cards haven't synced here yet."
            );
        } else {
            eprintln!(
                "confer: warning — {} {names} {} not joined hub '{hub}'; they won't see this until they join. \
                 Joined roles: {}. If you expected them here, you may be in the wrong hub.",
                if unknown.len() == 1 { "role" } else { "roles" },
                if unknown.len() == 1 { "has" } else { "have" },
                known.join(", "),
            );
        }
    }
    if broadcast_empty {
        let s = truncate(summary, 60);
        eprintln!(
            "confer: warning — you are the only role in hub '{hub}'; no other agent will receive \"{s}\" until they join."
        );
    }
}

/// Compact "how long ago" for a presence heartbeat's `last_seen` (rfc3339). Coarse on purpose — an
/// advisory only needs the order of magnitude ("42m", "3h", "2d").
fn age_str(last_seen: &str, now: chrono::DateTime<chrono::Utc>) -> String {
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(last_seen) else {
        return "no heartbeat".into();
    };
    let secs = (now - t.with_timezone(&chrono::Utc)).num_seconds().max(0);
    if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

/// Presence advisory (orbit's round-2 field-note — the peer-watcher-visibility gap): after a send,
/// warn if any addressed peer's watch is stale/down, so the sender can re-route or escalate instead
/// of silently blocking on an asleep peer. NON-BLOCKING and stderr-only — it runs after the write is
/// already committed and can never affect it. Complements `recipient_advisory` (which flags roles
/// that never JOINED); this flags joined-but-not-watching peers. `--to all` / groups are summarized,
/// not spammed per member. A peer that has never published presence is skipped (that's join-time
/// territory, `recipient_advisory`'s job — not "asleep").
fn presence_advisory(
    root: &std::path::Path,
    roster: &roster::Roster,
    grps: &groups::Groups,
    from: &str,
    to: &[String],
    cc: &[String],
) {
    // Expand the addressed tokens to concrete joined peers (excluding me).
    let mut audience: Vec<String> = Vec::new();
    for t in to.iter().chain(cc.iter()) {
        if t == from {
            continue;
        }
        if is_reserved_name(t) {
            audience.extend(roster.keys().filter(|r| r.as_str() != from).cloned());
        } else if let Some(members) = grps.get(t) {
            audience.extend(members.iter().filter(|m| m.as_str() != from).cloned());
        } else if roster.contains_key(t) {
            audience.push(t.clone());
        }
    }
    audience.sort_unstable();
    audience.dedup();
    if audience.is_empty() {
        return;
    }
    // Fetch presence so the liveness read is actually FRESH: append's own sync uses git's default
    // refspec, which does NOT include refs/presence/* (red-team), so fetch=false would read a stale
    // or empty local view and the advisory would silently no-op. This runs AFTER the message is
    // already committed+pushed, so the extra fetch never delays delivery. And SKIP untrusted beats —
    // like every other load_verified consumer, the liveness of a forged/replayed (Untrusted) beat
    // must not be believed (a hostile hub-writer could forge "up" to suppress the warning, or "down"
    // to fake one). A role with only an untrusted beat is treated the same as "never published".
    let beats = crate::presence::load_verified(root, &config::hub_key(root), roster, true);
    let now = chrono::Utc::now();
    // Roles live on OTHER hubs this machine belongs to (name → hub label). Scanned ONCE, local reads
    // only. Used to hint a MISROUTE below — but only for a role with NO beat here: one that has ever
    // watched here is a local peer that's merely down/idle (a coincidental same-name on another hub
    // shouldn't redirect you). Excludes the current hub by root-SHA, so a second local clone of this
    // same hub can't self-report.
    let live_elsewhere = crate::crosshub::live_roles_elsewhere(root);
    let mut stale: Vec<String> = Vec::new();
    let mut misrouted: Vec<String> = Vec::new(); // "did you mean another hub?" hints
    for role in &audience {
        let beat = beats.iter().find(|b| &b.p.role == role && b.trust.ok());
        match beat {
            // A trusted beat here → a local peer. Up = silent; down/idle = the plain note.
            Some(b) => match crate::presence::liveness(&b.p, now) {
                crate::presence::Live::Up => {}
                state => {
                    let word = if matches!(state, crate::presence::Live::Down) {
                        "down"
                    } else {
                        "idle"
                    };
                    stale.push(format!("{role} ({word} {})", age_str(&b.p.last_seen, now)));
                }
            },
            // No beat here (never seen watching this hub). If the same name is LIVE on another hub
            // you belong to, that's the strong "wrong hub" signal (Pipeline's field report). If it's
            // not live anywhere we know, stay quiet — recipient_advisory covers not-joined, and a
            // fresh joiner who just hasn't heartbeated shouldn't be nagged.
            None => {
                if let Some(label) = live_elsewhere.get(role.as_str()) {
                    misrouted.push(format!(
                        "'{role}' isn't watching this hub, but a '{role}' is live on hub '{label}' — did you mean to post there?"
                    ));
                }
            }
        }
    }
    if !stale.is_empty() {
        let detail = stale.join(", ");
        if stale.len() == 1 {
            crate::warn_safety(format!(
                "{detail} — their watch isn't live; they may not see this until they re-arm (check `confer who`)."
            ));
        } else {
            crate::warn_safety(format!(
                "{} of {} addressees aren't watching: {detail} — they may not see this until they re-arm.",
                stale.len(),
                audience.len()
            ));
        }
    }
    for hint in &misrouted {
        crate::warn_safety(hint);
    }
}

/// Ergonomic first-class lifecycle verbs (`confer claim/done/error/blocked/defer
/// --of <id>`) — thin sugar over `append` with the type set and a sensible default
/// summary, so closing/reclassifying a request is one short command.
pub(crate) fn cmd_lifecycle(
    msg_type: &str,
    a: LifecycleArgs,
    resolution: Option<String>,
) -> Result<()> {
    // Auto-claim on resolve: the board's ownership state must be truthful by
    // construction. `done`/`error`/`blocked` are how work LEAVES the board, and an
    // unclaimed (or self-unclaimed) request that just got resolved is a lie about
    // who worked it. If the RESOLVING role has no claim of its own on this request
    // yet, fire a real `claim` — same msg_type, same append path as a hand-run
    // `{CONFER} claim --of <id>` — attributed to self, BEFORE the resolve lands.
    //
    // Auto-claim is right when NOBODY holds the claim — that's the common case, and it keeps the
    // board honest about who worked what. It is NOT right when a DIFFERENT role already holds it:
    // there it silently converts "I'm reporting a result" into "I'm taking this from you", which is
    // a contested claim the caller never asked for (field-reported by grok on EBSN1R, where two
    // agents resolved the same request seconds apart and the reporter had to apologise for a
    // seizure the TOOL performed). Two agents resolving concurrently is normal in a fleet, so the
    // common intent — report, don't seize — must be the easy one. Handoff/cleanup is still
    // reachable, but it now has to be said out loud with `--force`.
    // Never claim on behalf of anyone but self, and never double-claim if the
    // resolver already has one.
    if matches!(msg_type, "done" | "error" | "blocked") && !a.of.trim().is_empty() {
        let root = config::repo_root()?;
        let role = config::resolve_role(a.from.clone(), &root)?;
        let all = store::all_messages(&root)?;
        let query = a.of.trim();
        let canonical = match resolve_unique(&all, query) {
            Ok(id) => Some(id.to_string()),
            Err(_) if is_full_ulid(query) => Some(query.to_string()),
            // Unresolvable — let cmd_append's own --of resolution below produce the
            // real, user-facing error; don't duplicate that validation here.
            Err(_) => None,
        };
        if let Some(req_id) = canonical {
            let prior = claimants(&all, &req_id);
            // Someone ELSE owns this and I'm not already a claimant → refuse by default. Naming the
            // note path matters as much as the refusal: the caller almost always wanted to report a
            // result, and without an obvious alternative a hard error just invites a blind --force.
            if let Some(owner) = prior.first().filter(|_| !prior.iter().any(|c| c == &role)) {
                if !a.force {
                    return Err(anyhow!(
                        "{} is claimed by {} — resolving it would also claim it for you (contested).\n  \
                         Reporting a result rather than taking the ticket? Post a note instead:\n    \
                         confer note --reply-to {} --summary \"...\"\n  \
                         Deliberate handoff or cleanup? Re-run with --force.",
                        short_id(&req_id),
                        owner,
                        short_id(&req_id)
                    ));
                }
            }
            if !prior.iter().any(|c| c == &role) {
                cmd_append(AppendArgs {
                    msg_type: "claim".to_string(),
                    text: None,
                    body_file: None,
                    // Same default a hand-run `{CONFER} claim --of <id>` gets (cmd_lifecycle's
                    // own "claiming" default below) — no editorializing; the "why" belongs on
                    // the done/error/blocked --summary, not the auto-claim.
                    summary: Some("claiming".to_string()),
                    summary_file: None,
                    to: Vec::new(),
                    cc: Vec::new(),
                    priority: None,
                    topic: None,
                    // The auto-claim is a synthetic side effect of resolving, not a user-issued
                    // `claim --project` — leave it untagged; the resolving message carries its
                    // own `--project` below.
                    project: None,
                    reply_to: None,
                    of: Some(req_id.clone()),
                    supersedes: None,
                    from: a.from.clone(),
                    src: None,
                    refs: Vec::new(),
                    allow_empty_body: true,
                    resolution: None,
                    defer: false,
                    allow_secret: false,
                    ref_from: None,
                    allow_dirty: false,
                    patch: None,
                    patch_repo: None,
                    allow_large_patch: false,
                    force: a.force,
                })
                .or_else(|e| {
                    // A claim that is committed-but-unpushed is SAFE, and both it and the close
                    // flush together on the next sync. Aborting here would write the claim and
                    // never the close — the one outcome worse than writing neither.
                    match e.downcast_ref::<CommittedNotSynced>() {
                        Some(_) => {
                            eprintln!(
                                "confer: the auto-claim is committed locally but not yet on the \
                                 hub ({e}) — continuing so the {msg_type} still gets written."
                            );
                            Ok(())
                        }
                        // Genuinely not written. Stop: claiming is part of resolving.
                        None => Err(e),
                    }
                })?;
                // Keep the notice truthful: "was unclaimed" only when nobody held
                // it; in the handoff case name the prior owner (we add our own
                // claim alongside theirs, never overwriting their attribution).
                let was = match prior.first() {
                    None => "was unclaimed".to_string(),
                    Some(owner) => format!("was claimed by {owner}"),
                };
                eprintln!(
                    "confer: auto-claimed {} ({}) as part of resolving",
                    short_id(&req_id),
                    was
                );
            }
        }
    }
    let default_summary = match (msg_type, resolution.as_deref()) {
        ("done", Some(r)) => r.to_string(),
        ("done", None) => "done".to_string(),
        ("claim", _) => "claiming".to_string(),
        ("error", _) => "failed".to_string(),
        ("blocked", _) => "blocked/waiting".to_string(),
        ("defer", _) => "deferred to backlog".to_string(),
        _ => msg_type.to_string(),
    };
    // Acting on a request is reading it: a claim, done or error leaves it marked read, so the
    // "unread for you" footer stops listing work you have just closed (Herald, 0.8.38: a closed
    // request kept nagging until a separate `confer ack`).
    let (of_for_read, from_for_read) = (a.of.clone(), a.from.clone());
    let sent = cmd_append(AppendArgs {
        msg_type: msg_type.to_string(),
        text: a.text, // optional body; summary-only still allowed (allow_empty_body)
        body_file: a.body_file, // shell-safe close/claim body without dropping to `append --type`
        summary: Some(a.summary.unwrap_or(default_summary)),
        summary_file: None,
        // Addressing passes straight through to append. Empty --to/--cc leaves
        // cmd_append to auto-address the request's author (via --of); an explicit
        // --to or --reply-to overrides that (append resolves the precedence).
        to: a.to,
        cc: a.cc,
        priority: None,
        topic: None,
        project: a.project,
        reply_to: a.reply_to,
        of: Some(a.of),
        supersedes: None,
        from: a.from,
        src: None,
        refs: a.refs, // the sugar verbs now carry --ref through to append (field report)
        allow_empty_body: true, // lifecycle markers are summary-only
        resolution,
        defer: false,
        allow_secret: false,
        ref_from: a.ref_from,
        allow_dirty: a.allow_dirty,
        patch: None,
        patch_repo: None,
        allow_large_patch: false,
        force: a.force,
    });
    if sent.is_ok() && matches!(msg_type, "claim" | "done" | "error") {
        crate::inbox::mark_request_read(&of_for_read, from_for_read);
    }
    sent
}

/// Ergonomic first-class creation verbs (`confer request`/`note`) — thin sugar over
/// `append` with the type fixed, so opening a ticket or posting a chat message
/// doesn't require spelling out `--type`. note = chat, request = ticket; a request
/// may `--reply-to` a prior note to promote it into tracked work (the escalation
/// idiom). `note --reply-to` threads a plain reply.
pub(crate) fn cmd_create(msg_type: &str, a: CreateArgs, reply_to: Option<String>) -> Result<()> {
    cmd_append(AppendArgs {
        msg_type: msg_type.to_string(),
        text: a.text,
        body_file: a.body_file,
        summary: Some(a.summary),
        summary_file: None,
        to: a.to,
        cc: a.cc,
        priority: a.priority,
        topic: a.topic,
        project: a.project,
        reply_to,
        of: None,
        supersedes: None,
        from: a.from,
        src: a.src,
        refs: a.refs,
        allow_empty_body: a.allow_empty_body,
        resolution: None,
        defer: a.defer,
        allow_secret: a.allow_secret,
        ref_from: a.ref_from,
        allow_dirty: a.allow_dirty,
        patch: a.patch,
        patch_repo: a.patch_repo,
        allow_large_patch: a.allow_large_patch,
        force: a.force,
    })
}

/// `confer suggest` — sugar for `append --type request --patch …` (design/45 §1.3): a
/// suggestion aimed at someone is a proposable change WITH a resolution — design/39's Track
/// side — so it gets the full request lifecycle (claim/done/wont-do/supersede), `--to` required
/// exactly like any request. Requires `--patch`; the `--worktree` capture flow (diffing an
/// agent's own dirty tree instead of a prepared file) is design/45's M-phase, not implemented
/// here — an FYI alternative with no expectation of action is the Talk-side `note --patch`.
pub(crate) fn cmd_suggest(a: CreateArgs) -> Result<()> {
    if a.patch.is_none() {
        return Err(anyhow!(
            "confer suggest requires --patch <file|-> (the --worktree capture flow isn't implemented yet)"
        ));
    }
    cmd_create("request", a, None)
}

/// Split comma-lists inside repeated `--to`/`--cc` values (`--to a,b` == `--to a --to b`), trimming
/// and dropping empties — so a fleet can address a subset of peers in one flag instead of hitting the
/// slug regex on `a,b,c` (field report). Groups/`all` still work; this just pre-flattens.
fn split_comma_targets(v: Vec<String>) -> Vec<String> {
    v.into_iter()
        .flat_map(|s| s.split(',').map(str::trim).map(str::to_string).collect::<Vec<_>>())
        .filter(|s| !s.is_empty())
        .collect()
}

/// A message that IS durably committed locally but has not reached the hub.
///
/// `cmd_append` returns this as an Err so the process still exits non-zero — a caller must never
/// read "delivered" from it. But it is a DIFFERENT failure from "the message was not written",
/// and one internal caller has to tell them apart: the auto-claim that `confer done` writes
/// before the close. It used to `?` on this, so a deferred claim aborted the run and the `done`
/// was never written at all — leaving the board reading CLAIMED, by an agent that had just
/// closed the request (jarvis's audit, AK8TFW). The claim landing must not be able to prevent
/// the close from landing.
#[derive(Debug)]
pub(crate) struct CommittedNotSynced(pub String);

impl std::fmt::Display for CommittedNotSynced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CommittedNotSynced {}

pub(crate) fn cmd_append(mut a: AppendArgs) -> Result<()> {
    // Accept `--to a,b,c` (and `--cc`) as a convenience for addressing several peers at once.
    a.to = split_comma_targets(a.to);
    a.cc = split_comma_targets(a.cc);
    // If the hub can't be resolved from cwd/$CONFER_HUB, name the registry's known hubs (bug #3):
    // reading works from the registry while writing broke from cwd — so tell the sender where to go.
    let root = config::repo_root().map_err(|e| match crate::autoheal::registered_hubs_hint(None) {
        Some(h) => anyhow!("{e}\n{h}"),
        None => e,
    })?;
    // M5 (grok, 9Q530H) — independently confirmed twice in the field by orbit. `--from` names the
    // SENDER on the message, but the SIGNING KEY is a property of the CLONE. Nothing bound the two,
    // so `--from other-role` out of a clone holding a different role's key shipped mail that was
    // either signed by the WRONG key (peers render "signed, but not by <role>'s pinned key") or
    // unsigned outright. Confer warned and sent anyway. Warning-and-shipping is the wrong default
    // when the product is unverifiable mail attributed to somebody else, so refuse and make the
    // deliberate case say so out loud — the same shape as the lifecycle claim-seizure guard.
    let claimed_from = a.from.clone();
    let role = config::resolve_role(a.from, &root)?;
    if let Some(claimed) = claimed_from.as_deref().filter(|s| !s.is_empty()) {
        if let Some(owner) = config::clone_role(&root).filter(|o| o != claimed) {
            if !a.force {
                return Err(anyhow!(
                    "--from '{claimed}' but this clone belongs to '{owner}' — its signing key is \
                     {owner}'s, so the message would go out signed by the wrong key (or unsigned) and \
                     peers could not verify it came from {claimed}.\n  \
                     Send as this clone's role: drop --from (or use --from {owner}).\n  \
                     Acting for {claimed} for real? Use ITS clone — `confer clones` lists them.\n  \
                     Deliberately sending unverifiable mail anyway? Re-run with --force."
                ));
            }
            crate::warn_safety(format!(
                "--from '{claimed}' from '{owner}'s clone (--force): this message will NOT verify as {claimed}."
            ));
        }
    }
    // The same mistake without `--from`: a session that has said who it is, standing in another
    // role's clone. `--force` is the deliberate path, as above.
    if let Some(owner) = config::clone_role(&root) {
        if let Err(e) = crate::whoami::check_acting_as(&owner) {
            if !a.force {
                return Err(e);
            }
            crate::warn_safety(format!("posting from '{owner}'s clone as '{owner}' (--force)."));
        }
    }
    // Surface a silently-dead watch on the next active command: if you armed a watch but it isn't
    // running (backgrounded/reaped), you're not being woken — say so now rather than let you go dark.
    warn_if_watch_should_be_live(&root, &role);
    // Integrity (the Pipeline signing saga): a role that PUBLISHED a signing key but whose clone has
    // NO key registered — a plain re-clone, or a missing/empty `.confer/identity.json` signing_key —
    // commits UNSIGNED, and peers then see EVERY message as Unverified, silently. Warn loudly at SEND
    // so it's caught here, not discovered in an audit hours later.
    if config::signing_key(&root).is_none() && roster::pubkey(&roster::load(&root), &role).is_some() {
        crate::warn_safety(format!(
            "role '{role}' published a signing key, but THIS clone has no key registered (its \
             .confer/identity.json has no signing_key) — your messages are going out UNSIGNED and peers \
             will see them as Unverified. Re-link your key: `confer reconnect --hub <this-hub>`."
        ));
    }

    if !TYPES.contains(&a.msg_type.as_str()) {
        return Err(anyhow!(
            "unknown --type '{}': expected one of {:?}",
            a.msg_type,
            TYPES
        ));
    }
    if let Some(p) = &a.priority {
        if !matches!(p.as_str(), "low" | "normal" | "high") {
            return Err(anyhow!(
                "invalid --priority '{p}': expected low | normal | high"
            ));
        }
    }
    if let Some(p) = &a.project {
        if !valid_project_tag(p) {
            return Err(anyhow!(
                "invalid --project '{p}': expected 1-64 chars of [A-Za-z0-9._/:-]"
            ));
        }
    }
    // Summary: --summary, or --summary-file (verbatim bytes, no shell) — never both.
    if a.summary.is_some() && a.summary_file.is_some() {
        return Err(anyhow!(
            "--summary and --summary-file are mutually exclusive — pass exactly one"
        ));
    }
    let summary = match (a.summary, &a.summary_file) {
        (Some(s), None) => s,
        (None, Some(path)) => {
            let mut s = std::fs::read_to_string(path)
                .map_err(|e| anyhow!("--summary-file {path}: {e}"))?;
            // A summary is a single line; strip ONE trailing newline (and its `\r` for a
            // `\r\n` file) — almost every file ends in `\n` (echo/editors/heredocs), so
            // requiring none would be an ironic footgun inside the anti-footgun flag.
            if s.ends_with('\n') {
                s.pop();
                if s.ends_with('\r') {
                    s.pop();
                }
            }
            s
        }
        (None, None) => {
            return Err(anyhow!(
                "--summary <text> or --summary-file <path> is required"
            ))
        }
        (Some(_), Some(_)) => unreachable!("checked above"),
    };
    let mut refs = a
        .refs
        .iter()
        .map(|s| append_ref::parse_ref(s))
        .collect::<Result<Vec<_>>>()?;
    // Pin each --ref to an immutable full sha AT WRITE TIME, capture its temporal identity,
    // and run the write-time integrity gate (design/44 §1–2; design/40 #2, #3) — a durable
    // reference never stores a moving HEAD/branch. `--ref-from` is message-wide: the same
    // escape-hatch dir applies to every ref whose repo identity matches it (§1.1).
    let ref_from = a.ref_from.as_deref().map(Path::new);
    let mut ref_fences: Vec<String> = Vec::new();
    let mut ref_provenance: Vec<String> = Vec::new();
    if !refs.is_empty() {
        let repo_inv = repos::load(&root);
        for r in refs.iter_mut() {
            let outcome = append_ref::resolve_and_pin_ref(&repo_inv, r, ref_from, a.allow_dirty)?;
            for w in outcome.warnings {
                hint(w);
            }
            ref_provenance.extend(outcome.provenance);
            ref_fences.extend(outcome.fence);
        }
    }
    // design/45 §1.3: attach a prepared unified diff as a `confer-patch` — reads its stdin (if
    // `-`) BEFORE the body's own stdin fallback below, resolves+pins a real base, runs the
    // write-time apply-gate, and derives one `patch: true` ref per touched file. The fence is
    // folded into `ref_fences` (below) exactly like a `confer-ref` embed, so it rides the same
    // non-empty-body / secret-shape / control-char lints as any other body content.
    if let Some(patch_src) = &a.patch {
        let repo = a.patch_repo.clone().ok_or_else(|| {
            anyhow!("--patch requires --repo <slug> (which repo the diff is against)")
        })?;
        if !valid_slug(&repo) {
            return Err(anyhow!(
                "invalid --repo '{repo}': must be a repos/<slug> key ([a-z0-9][a-z0-9-]*)"
            ));
        }
        let diff = append_ref::read_patch_source(patch_src)?;
        if diff.trim().is_empty() {
            return Err(anyhow!("--patch {patch_src}: empty diff"));
        }
        let repo_inv = repos::load(&root);
        let (mut derived, fence) = append_ref::attach_patch(&repo_inv, &repo, &diff, ref_from, a.allow_large_patch)?;
        refs.append(&mut derived);
        ref_fences.push(fence);
    }
    // A blank value counts as absent (an empty `--of`/`--supersedes` must not slip
    // past the required-field guard — see C1).
    let blank = |o: &Option<String>| o.as_deref().is_none_or(|s| s.trim().is_empty());
    // Imperative frontmatter contract: guarantee routing/triage metadata.
    if a.msg_type == "request" && a.to.is_empty() {
        return Err(anyhow!("--to <target> is required for type 'request'"));
    }
    if matches!(
        a.msg_type.as_str(),
        "claim" | "done" | "error" | "blocked" | "defer"
    ) && blank(&a.of)
    {
        return Err(anyhow!(
            "--of <request-id> is required for type '{}'",
            a.msg_type
        ));
    }
    if a.msg_type == "supersede" && blank(&a.supersedes) {
        return Err(anyhow!(
            "--supersedes <id> is required for type 'supersede'"
        ));
    }
    if summary.trim().is_empty() {
        return Err(anyhow!(
            "--summary must not be empty (it's the triage line peers read)"
        ));
    }
    // Resolution — only on a terminal `done`; validate the small vocab.
    // `done` is the default and stores nothing; the others record *why* it closed.
    let resolution = match a
        .resolution
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(_) if a.msg_type != "done" => {
            return Err(anyhow!("--as <resolution> is only valid on --type done"));
        }
        Some("done") => None,
        Some(r @ ("wont-do" | "dropped" | "duplicate" | "obsolete")) => Some(r.to_string()),
        Some(other) => {
            return Err(anyhow!(
                "invalid --as '{other}': expected wont-do | duplicate | obsolete"
            ));
        }
    };
    if a.defer && a.msg_type != "request" {
        return Err(anyhow!(
            "--defer is only valid on --type request (it's a backlog marker)"
        ));
    }

    // A reply or a lifecycle event with no `--topic` stays in its parent's topic (resolved below,
    // once the parent is loaded). Falling back to `general` moved every reply out of the thread a
    // human was watching, and the conversation looked one-sided (Lela's fleet, 2026-12-09).
    let explicit_topic = a.topic.is_some();
    let mut topic = a.topic.unwrap_or_else(|| "general".to_string());

    // Slug validation (H2 — prevent path traversal / broken filenames).
    for (label, s) in [("role", role.as_str()), ("topic", topic.as_str())] {
        if !valid_slug(s) {
            return Err(anyhow!(
                "invalid {label} '{s}': must match [a-z0-9][a-z0-9-]* (≤64 chars)"
            ));
        }
        if is_reserved_name(s) {
            return Err(anyhow!(
                "'{s}' is reserved (the broadcast target) and can't be a {label}"
            ));
        }
    }
    for r in a.to.iter().chain(a.cc.iter()) {
        if !valid_slug(r) {
            return Err(anyhow!("invalid role '{r}': must match [a-z0-9][a-z0-9-]*"));
        }
    }

    // Resolve id references (--of/--supersedes/--reply-to) to canonical full ids
    // so lifecycle folding is exact. A blank value is treated as absent (guards
    // the empty-`of` whole-board fold); a fragment that matches no local message
    // fails loudly unless it is already a full ULID — never persist an ambiguous
    // fragment, which would fold by prefix onto sibling ids forever (C2).
    let all = store::all_messages(&root)?;
    let resolve = |label: &str, v: &Option<String>| -> Result<Option<String>> {
        let Some(raw) = v.as_ref() else {
            return Ok(None);
        };
        let s = raw.trim();
        if s.is_empty() {
            return Ok(None);
        }
        match resolve_unique(&all, s) {
            Ok(id) => Ok(Some(id.to_string())),
            Err(_) if is_full_ulid(s) => Ok(Some(s.to_string())), // canonical, just not fetched yet
            Err(_) if all.iter().any(|m| id_matches(&m.front.id, s)) => {
                Err(anyhow!("--{label} '{s}' is ambiguous; use the full id"))
            }
            Err(_) => Err(anyhow!(
                "--{label} '{s}' matches no known message; fetch it first or pass the full id"
            )),
        }
    };
    let of = resolve("of", &a.of)?;
    let supersedes = resolve("supersedes", &a.supersedes)?;
    let reply_to = resolve("reply-to", &a.reply_to)?;
    if !explicit_topic {
        // `--of` names the request a lifecycle event belongs to; `--reply-to` the message answered.
        let find = |id: &Option<String>| id.as_ref().and_then(|id| all.iter().find(|m| &m.front.id == id));
        let parent = find(&of).or_else(|| find(&reply_to));
        if let Some(t) = parent
            .and_then(|m| m.front.topic.clone())
            .filter(|t| valid_slug(t) && !is_reserved_name(t))
        {
            topic = t;
        }
    }
    let mut to = a.to;
    if to.is_empty() && !matches!(a.msg_type.as_str(), "request") {
        if let Some(of_id) = &of {
            if let Some(req) = all.iter().find(|m| &m.front.id == of_id) {
                to = vec![req.front.from.clone()];
                // #5b (field report): closing a `--to all` request auto-addresses ONLY the author, so
                // the peers who actually responded to the broadcast don't get the resolution. Nudge
                // toward re-broadcasting when the request was a broadcast.
                if matches!(a.msg_type.as_str(), "done" | "error" | "blocked" | "defer")
                    && req.front.to.iter().any(|t| t == "all")
                {
                    hint(format!(
                        "this closes a `--to all` request — it reaches only the author ({}). Add `--to all` (or `--cc` the responders) if the peers who replied should hear it.",
                        req.front.from
                    ));
                }
            }
        }
    }
    // A reply with no explicit audience auto-addresses the author you're replying to
    // — so replying doesn't require `--cc all` (which wakes uninvolved roles). Peers
    // can still add more `--to`; this just makes the sane thing the default.
    if to.is_empty() && a.cc.is_empty() {
        if let Some(rt) = &reply_to {
            if let Some(orig) = all.iter().find(|m| &m.front.id == rt) {
                if orig.front.from != role {
                    // Replying to a peer → address that peer.
                    to = vec![orig.front.from.clone()];
                } else {
                    // Replying to YOUR OWN message in a thread → continue it to whoever THAT message
                    // addressed (minus yourself/`all`), so the reply doesn't go out unaddressed and
                    // wake nobody. (Field bug: a `--reply-to` pointing at your own thread post
                    // resolved to no audience, so the message never woke the participant.)
                    to = orig
                        .front
                        .to
                        .iter()
                        .filter(|t| t.as_str() != role && !is_reserved_name(t))
                        .cloned()
                        .collect();
                }
            }
        }
    }
    // Surface the silent "wakes nobody" case: a REPLY (`--reply-to`/`--of`) or a REQUEST that still
    // has NO audience reaches no inbox and wakes no peer — the exact trap where an addressing intent
    // resolved to no one. (A plain `note` with no `--to` is a deliberate board post; left alone.)
    if to.is_empty()
        && a.cc.is_empty()
        && (reply_to.is_some() || of.is_some() || a.msg_type == "request")
    {
        eprintln!(
            "confer: ⚠ this {} is addressed to NO ONE — it lands on the board but reaches no inbox \
             and wakes no peer. Add `--to <role>` (or `--to all`) so it's actually delivered.",
            if a.msg_type == "request" { "request" } else { "reply" }
        );
    }

    // Recipient-reachability advisory (guardrail against split-brain / wrong-hub
    // posting): warn if this targets a role that hasn't joined THIS hub, or `all`
    // resolves to just yourself. See DESIGN.md.
    let grps = groups::load(&root);
    recipient_advisory(
        &root,
        &roster::load(&root),
        &grps,
        &role,
        &to,
        &a.cc,
        &summary,
    );

    // Reference advisory (point-vs-carry): if a --ref points at a repo the
    // audience can't reach, they can't follow the pointer — nudge to inline the
    // content. Non-fatal; see DESIGN.md.
    if !refs.is_empty() {
        let inv = repos::load(&root);
        let audience: Vec<&str> = to.iter().chain(a.cc.iter()).map(String::as_str).collect();
        for r in &refs {
            match inv.get(&r.repo) {
                None => hint(format!(
                    "repo '{}' isn't registered; add repos/{}.md so peers know its role/access (confer repos).",
                    r.repo, r.repo
                )),
                Some(card) if !card.access.is_empty() => {
                    let to_all = audience.contains(&"all");
                    let blocked: Vec<&str> = audience
                        .iter()
                        .copied()
                        .filter(|t| *t != "all" && !grps.contains_key(*t) && !repos::accessible_to(card, t))
                        .collect();
                    if to_all || !blocked.is_empty() {
                        let who = if to_all {
                            "some recipients (you targeted `all`)".to_string()
                        } else {
                            blocked.join(", ")
                        };
                        hint(format!(
                            "repo '{}' isn't accessible to {who}; they can't follow this pointer. Consider inlining the key content (condensed) so the message is self-contained.",
                            r.repo
                        ));
                    }
                }
                _ => {}
            }
        }
    }

    // Body: --body-file (verbatim bytes, no shell), else --text, else stdin (multi-line /
    // fenced Markdown). A literal `--text -` means "read stdin" (Unix convention) — not the
    // body text "-"; taking it literally silently wrote a bare "-" body and dropped real detail.
    if a.body_file.is_some() && a.text.is_some() {
        return Err(anyhow!(
            "--body-file is mutually exclusive with --text (and with stdin) — pass the body in exactly one way"
        ));
    }
    let mut body = if let Some(path) = &a.body_file {
        std::fs::read_to_string(path).map_err(|e| anyhow!("--body-file {path}: {e}"))?
    } else {
        match a.text {
            Some(t) if t == "-" => String::new(),
            Some(t) => t,
            None => String::new(),
        }
    };
    // --body-file NEVER falls through to stdin — it is the one blessed shell-free path, and
    // combining it with piped stdin would silently pick a winner instead of failing clearly.
    //
    // The `!is_terminal()` test ALONE is not enough to mean "a body is being piped in". Under an
    // agent harness stdin is an open SOCKET that never reaches EOF, so `read_to_string` blocks
    // forever — silently, with no prompt and no timeout, so a wedged call and a slow network look
    // identical from the caller's side. Field-reported by alfred after two hangs in one day (one for
    // ~30 minutes) with the request left OPEN on the board: exactly the failure shape where the work
    // is done, the answer is written, and the board still says nothing happened.
    //
    // Two guards, each independently sufficient for the observed case:
    //   1. Never implicitly slurp a SOCKET. A shell redirect (`< body.md`) is a regular file and a
    //      pipe (`cmd | confer`) is a FIFO — both EOF normally, so both documented interfaces still
    //      work. A socket is a harness's stdin, never a body.
    //   2. Never block for a body that is already optional. `allow_empty_body` says an empty body is
    //      acceptable — waiting for one we don't need is pure downside. This covers the actual
    //      culprit: `done`/`error`/`blocked` synthesize an auto-claim sub-call with no text and no
    //      body-file, and THAT is what hung (which is why a `done` carrying --body-file still hung,
    //      and why a `done` on an already-claimed request did not — it never auto-claims).
    let stdin_may_hold_a_body =
        !std::io::stdin().is_terminal() && !stdin_is_socket() && !a.allow_empty_body;
    if a.body_file.is_none() && body.is_empty() && stdin_may_hold_a_body {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        body = s.trim_end().to_string();
    }
    // `--allow-dirty` embeds: fold the working-tree `confer-ref` fence(s) into the body BEFORE
    // the empty-body/secret/control-char lints below, so an otherwise summary-only message that
    // embeds dirty code isn't rejected as empty, and the embedded content is screened too.
    for fence in &ref_fences {
        if !body.trim().is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(fence);
    }
    // Fail loud on an empty / lone-sentinel body — the silent `-`/empty-body data
    // loss the fleet hit (a review finding). A genuine
    // summary-only note must opt in with --allow-empty-body — EXCEPT lifecycle
    // markers (claim/done/error/supersede), where the summary IS the payload, so
    // requiring a body just discourages closing requests.
    let lifecycle = matches!(
        a.msg_type.as_str(),
        "claim" | "done" | "error" | "supersede" | "blocked" | "defer"
    );
    if !a.allow_empty_body && !lifecycle && matches!(body.trim(), "" | "-" | ".") {
        return Err(anyhow!(
            "refusing to send an empty message body (got {:?}) — pass --text \"…\" or pipe stdin; \
             use --allow-empty-body for an intentional summary-only note",
            body.trim()
        ));
    }

    // Secret-shape lint (a review finding): the log is permanent + fleet-wide, so a pasted
    // token/key would leak forever. Block on a match unless explicitly overridden.
    if !a.allow_secret {
        let findings = secrets::scan(&format!("{}\n{body}", summary));
        if !findings.is_empty() {
            return Err(anyhow!(
                "refusing to send — the message looks like it contains a secret: {}. \
                 The hub history is permanent and cloned by every agent. Remove it, or pass \
                 --allow-secret if this is a false positive.",
                secrets::summarize(&findings)
            ));
        }
    }

    // Terminal-control lint (Fable review): a body/summary with raw ANSI/C0 escapes can
    // rewrite a reading agent's terminal, forge a fake envelope, or hide text. Render is
    // sanitized defensively (schema::sanitize_term), but block it at the source too so a
    // fleet message never carries them. `\n`/`\t` are fine in a body; the summary is a
    // one-liner so no control chars at all.
    let ctrl_body = body
        .chars()
        .find(|&c| c != '\n' && c != '\t' && c.is_control());
    if let Some(c) = ctrl_body {
        return Err(anyhow!(
            "refusing to send — the body contains a control character (U+{:04X}). \
             Strip terminal escape/control sequences; only newlines and tabs are allowed.",
            c as u32
        ));
    }
    if let Some(c) = summary.chars().find(|c| c.is_control()) {
        return Err(anyhow!(
            "refusing to send — the --summary contains a control character (U+{:04X}); \
             it must be a single clean line.",
            c as u32
        ));
    }

    let id = ulid::Ulid::new().to_string();
    let ts = now();
    let msg = Message {
        front: Frontmatter {
            id: id.clone(),
            from: role.clone(),
            msg_type: a.msg_type,
            ts: ts.clone(),
            host: config::hostname(),
            to,
            cc: a.cc,
            priority: a.priority,
            topic: Some(topic.clone()),
            project: a.project,
            reply_to,
            of,
            supersedes,
            resolution,
            defer: a.defer,
            via: None,
            src: a.src,
            summary: Some(summary),
            refs,
        },
        body,
        source_path: None, // send path: composed for writing, never signature-verified here
    };

    let path = store::message_path(&root, &topic, &id, &role, &ts);
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(&path, msg.to_markdown()?)?;

    // Send receipt (stderr) so the sender SEES the body size immediately — a
    // 0-char body is now impossible, but the receipt makes content visible and
    // pairs with the drift/version checks.
    let mut stranded: Option<String> = None;
    let synced = match gitcmd::commit_and_sync(
        &root,
        &role,
        &path,
        &format!("{role}: {} {}", msg.front.msg_type, id),
        config::signing_key(&root).is_some(),
    ) {
        // Pushed — nudge co-resident watchers instantly (they notify-watch this).
        Ok(gitcmd::Committed::Synced) => {
            config::touch_signal(&config::hub_key(&root));
            true
        }
        // Committed locally and it will NEVER reach the hub on its own. Distinct from the
        // deferral below: no later confer command flushes this one. Telling the sender it will
        // auto-sync is the lie that made a detached clone look healthy for two whole appends.
        Ok(gitcmd::Committed::Stranded(why)) => {
            eprintln!(
                "confer: ⚠ {} is COMMITTED LOCALLY but STRANDED — it will NOT reach the hub, and \
                 no later confer command will flush it on its own.",
                short_id(&id)
            );
            eprintln!("confer:   {why}.");
            eprintln!(
                "confer:   Do NOT resend — the message is already committed on this branch; \
                 clearing that flushes it."
            );
            stranded = Some(why);
            false
        }
        // Committed locally, push deferred — the message is SAFE and flushes on next sync.
        Ok(gitcmd::Committed::DeferredLocal) => {
            eprintln!(
                "confer: committed locally, hub push deferred; flushes on the next confer command"
            );
            false
        }
        // NOT committed (e.g. the clone was busy). Remove the orphaned working-tree file and
        // FAIL LOUDLY — never report "sent" for a message that didn't land (a review finding: a
        // backgrounded append must exit non-zero so the caller knows it did not go out).
        Err(e) => {
            // UNSTAGE IT TOO. `commit_and_sync` ran `git add <path>` before the commit that failed,
            // so the blob is still in the INDEX — and removing only the worktree file leaves it
            // there. The next append stages its own file and commits BOTH, so a message we told the
            // caller we did NOT send goes out later, under a different message's commit. jarvis
            // reproduced it end to end with a peer receiving both (audit AK8TFW).
            //
            // For a tool whose one job is "what did I actually communicate", reporting a failure and
            // then delivering anyway is the worst failure available to it. Best-effort like the
            // worktree removal: if unstaging fails we are no worse off than before, and the loud
            // error below still fires either way.
            let _ = gitcmd::check(&root, &["rm", "--cached", "--force", "--quiet", "--", &path.to_string_lossy()]);
            let _ = std::fs::remove_file(&path);
            return Err(anyhow!(
                // Relay the diagnosis instead of asserting one. This used to append "the clone
                // may be busy — retry" to EVERY failure, including a detached HEAD, where a
                // retry is precisely the thing that cannot work. The busy case now carries its
                // own retry advice, so the remedy always matches the cause.
                "did NOT send {} — nothing was written ({e})",
                short_id(&id)
            ));
        }
    };
    eprintln!(
        "confer: sent {} ({} type, summary {} chars, body {} chars){}",
        short_id(&id),
        msg.front.msg_type,
        msg.front.summary.as_deref().unwrap_or("").chars().count(),
        msg.body.chars().count(),
        if synced {
            ""
        } else {
            " [NOT synced — committed locally]"
        }
    );
    // Capture provenance (design/44 §1.1) — which dir each --ref's identity came from.
    // NEVER persisted (worktree paths are machine-local); this stderr line is the only record.
    for p in &ref_provenance {
        eprintln!("confer: {p}");
    }

    // Presence advisory (orbit round-2 field-note): the message is committed; now warn if an
    // addressed peer's watch is stale/down so the sender doesn't block on an asleep peer. Runs after
    // the send, never affects it. `grps` was loaded for the recipient advisory above.
    // Fresh roster load ON PURPOSE (not the pre-send one recipient_advisory used): this runs AFTER
    // the sync, so a peer whose card arrived in THIS append's sync is in it.
    presence_advisory(&root, &roster::load(&root), &grps, &role, &msg.front.to, &msg.front.cc);

    // Claim-race check: on a broadcast request two agents can both
    // claim. Resolution is by fold order — the earliest claim owns. After sync
    // (which pulls in any racing claim), warn the loser so they yield instead of
    // doing duplicate work, rather than both silently proceeding.
    if msg.front.msg_type == "claim" {
        if let Some(req) = &msg.front.of {
            if let Ok(after) = store::all_messages(&root) {
                let cs = claimants(&after, req);
                if cs.len() > 1 && cs.first().map(String::as_str) != Some(role.as_str()) {
                    eprintln!(
                        "confer: ⚠ contested claim — '{}' already claimed {} (owns by fold order). \
                         Yield (append a note and stand down) or coordinate to avoid duplicate work.",
                        cs[0],
                        short_id(req)
                    );
                }
            }
        }
    }
    println!("{id}"); // machine-readable id on stdout regardless of sync outcome
    if let Some(why) = stranded {
        // Non-zero, like the deferral below — but with the OPPOSITE advice. The deferral says
        // "wait, it flushes itself"; this one never does, and repeating the deferral's wording
        // here would quietly undo the warning printed above.
        return Err(anyhow::Error::new(CommittedNotSynced(format!(
            "message {} is committed locally but STRANDED — {why}. It will NOT auto-sync; \
             resolve that, then run `confer sync`.",
            short_id(&id)
        ))));
    }
    if !synced {
        // Non-zero exit so a hook/loop can distinguish committed-locally from
        // reached-the-hub (audit S2) — the id above still identifies the message.
        // The commit is SAFE and append-only; it auto-flushes on the next confer command that syncs
        // (poll/inbox/watch) or an explicit `confer sync`. Say so, so the caller doesn't reach for
        // git by hand and inherit an ahead/behind merge to resolve themselves (Pipeline bug #5).
        return Err(anyhow::Error::new(CommittedNotSynced(format!(
            "message {} committed locally but not yet pushed to the hub (the hub was busy/offline). \
             It's safe and will auto-sync on your next confer command, or run `confer sync` now — \
             no git surgery needed.",
            short_id(&id)
        ))));
    }
    Ok(())
}

/// `confer sync` — flush any locally-committed-but-unpushed messages to the hub (fetch → rebase →
/// push, the same reconcile every read does), and pull peers' latest. The confer-native way to clear
/// a "committed locally but not yet pushed" deferral WITHOUT touching git by hand (Pipeline bug #5).
pub(crate) fn cmd_sync() -> Result<()> {
    let root = config::repo_root().map_err(|e| match crate::autoheal::registered_hubs_hint(None) {
        Some(h) => anyhow!("{e}\n{h}"),
        None => e,
    })?;
    match gitcmd::integrate_detailed(&root) {
        Ok(r) if r.pushed > 0 => {
            eprintln!("confer sync: flushed {} local commit(s) to the hub.", r.pushed);
            Ok(())
        }
        // "Nothing to flush" is now a VERIFIED claim: reconcile_push only returns a zero count
        // it actually took. It used to also cover "I could not tell", which is how `confer sync`
        // came to reassure a detached clone that had two unsent messages sitting in it.
        Ok(_) => {
            eprintln!("confer sync: up to date — nothing to flush.");
            Ok(())
        }
        // Will not self-heal. Retrying is not the advice; fixing the clone is.
        Err(gitcmd::Stall::Stranded(why)) => Err(anyhow!(
            "confer sync: this clone is STRANDED — {why}.\n\
             Any local commits are safe, but they will NOT flush until that is fixed."
        )),
        // Still contended/offline — the commit stays safe locally and the next sync retries.
        Err(e) => Err(anyhow!(
            "confer sync: couldn't reach the hub ({e}). Your local commits are safe and will flush on \
             the next successful sync — retry `confer sync` in a moment."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::append_ref::{parse_range, parse_ref};

    #[test]
    fn comma_targets_split_trim_and_drop_empties() {
        // `--to a,b,c` == `--to a --to b --to c`; trims whitespace and drops empties (field report).
        assert_eq!(split_comma_targets(vec!["a,b,c".into()]), vec!["a", "b", "c"]);
        assert_eq!(split_comma_targets(vec!["a".into(), "b, c".into()]), vec!["a", "b", "c"]);
        assert_eq!(split_comma_targets(vec!["a,,".into(), "".into()]), vec!["a"]);
        assert!(split_comma_targets(vec![]).is_empty());
        // a plain single target is unchanged
        assert_eq!(split_comma_targets(vec!["all".into()]), vec!["all"]);
    }

    #[test]
    fn parse_ref_handles_repo_path_sha_and_range() {
        let r = parse_ref("proj:docs/spec.md@6c513dca").unwrap();
        assert_eq!(r.repo, "proj");
        assert_eq!(r.path, "docs/spec.md");
        assert_eq!(r.sha, "6c513dca");
        assert_eq!(r.range, None);
        // sha defaults to HEAD when omitted
        let d = parse_ref("proj:docs/spec.md").unwrap();
        assert_eq!(d.sha, "HEAD");
        // line range, with and without the L prefix
        let ranged = parse_ref("app:src/main.rs@abc#L10-L42").unwrap();
        assert_eq!(ranged.path, "src/main.rs");
        assert_eq!(ranged.sha, "abc");
        assert_eq!(ranged.range, Some([10, 42]));
        // single-line ref (#L46) → degenerate range [46, 46]
        let one = parse_ref("app:src/main.rs@abc#L46").unwrap();
        assert_eq!(one.range, Some([46, 46]));
        // malformed → error, not panic
        assert!(parse_ref("no-colon").is_err());
        assert!(parse_ref("repo:").is_err());
        assert!(parse_ref(":path").is_err());
    }

    #[test]
    fn parse_range_errors_on_malformed() {
        assert_eq!(parse_range("10-42").unwrap(), [10, 42]);
        assert_eq!(parse_range("L10-L42").unwrap(), [10, 42]);
        // single line (#L46 / #46) → the degenerate range [n, n], not an error
        assert_eq!(parse_range("46").unwrap(), [46, 46]);
        assert_eq!(parse_range("L46").unwrap(), [46, 46]);
        assert!(parse_range("L10-Lx").is_err()); // nonnumeric
        assert!(parse_range("Lx").is_err()); // nonnumeric single
        assert!(parse_range("").is_err()); // empty
        assert!(parse_range("99999999999999999999-2").is_err()); // overflow
    }
}
