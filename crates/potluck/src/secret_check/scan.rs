//! The check over one push, and the lines the client sees.
//!
//! Content over `MAX_CONTENT_BYTES`, blob or commit and tag message alike, is path-ruled but
//! never content-scanned: the cap bounds the hook's cost per push.

use std::cell::Cell;
use std::collections::{HashMap, HashSet, hash_map};
use std::io::Write;

use potluck_kind::{Code, Role};

use crate::kinds::{self, Blob, Change, Finding, RULES_ABI, RuleSet, generic};
use crate::role::Role as AccessRole;
use crate::secret_check::git::{Entry, Git, GitCmdError, ObjectType, RefUpdate, Sha, TipEntry};
use crate::unicode::is_format;

/// What the server told the hook through its environment.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HookEnv {
    kind: Option<String>,
    import: bool,
    override_id: Option<String>,
    role: AccessRole,
    default_branch: Option<String>,
}

impl HookEnv {
    /// Reads `POTLUCK_KIND` (non-empty), `POTLUCK_IMPORT` (`1` means import),
    /// `POTLUCK_OVERRIDE` (non-empty), `POTLUCK_ROLE` and `POTLUCK_DEFAULT_BRANCH`; an unset
    /// variable and an empty one mean the same, an unset or unknown role is `write`, and no
    /// default branch protects every branch.
    pub fn from_env() -> HookEnv {
        let text = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
        let role = text("POTLUCK_ROLE")
            .as_deref()
            .and_then(AccessRole::parse)
            .unwrap_or(AccessRole::Write);
        HookEnv::new(
            text("POTLUCK_KIND").as_deref(),
            text("POTLUCK_IMPORT").as_deref() == Some("1"),
            text("POTLUCK_OVERRIDE").as_deref(),
        )
        .with_role(role)
        .with_default_branch(text("POTLUCK_DEFAULT_BRANCH").as_deref().unwrap_or(""))
    }

    /// Builds the environment from its parts; an empty kind or override counts as none, the
    /// pusher's role is `write` until `with_role` says otherwise, and no default branch is named
    /// until `with_default_branch` names one.
    pub fn new(kind: Option<&str>, import: bool, override_id: Option<&str>) -> HookEnv {
        let non_empty = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(str::to_owned);
        HookEnv {
            kind: non_empty(kind),
            import,
            override_id: non_empty(override_id),
            role: AccessRole::Write,
            default_branch: None,
        }
    }

    /// The same environment with the pusher's role set to `role`.
    #[must_use]
    pub fn with_role(self, role: AccessRole) -> HookEnv {
        HookEnv { role, ..self }
    }

    /// The same environment with the workspace's default branch set to `branch`; an empty name
    /// means none, which protects every branch.
    #[must_use]
    pub fn with_default_branch(self, branch: &str) -> HookEnv {
        let default_branch = Some(branch).filter(|b| !b.is_empty()).map(str::to_owned);
        HookEnv {
            default_branch,
            ..self
        }
    }

    /// The workspace kind, if one was given.
    pub fn kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }

    /// Whether this push is an import.
    pub fn is_import(&self) -> bool {
        self.import
    }

    /// The admin override id, if one applies to this push.
    pub fn override_id(&self) -> Option<&str> {
        self.override_id.as_deref()
    }

    /// The pusher's role on the workspace.
    pub fn role(&self) -> AccessRole {
        self.role
    }

    /// The workspace's default branch, short name, if one was given.
    pub fn default_branch(&self) -> Option<&str> {
        self.default_branch.as_deref()
    }
}

/// One refused path under one ref.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Rejection {
    ref_name: Vec<u8>,
    path: Vec<u8>,
    finding: Finding,
}

impl Rejection {
    /// A refusal of `path` under `ref_name` for `finding`.
    pub fn new(ref_name: &[u8], path: &[u8], finding: Finding) -> Rejection {
        Rejection {
            ref_name: ref_name.to_vec(),
            path: path.to_vec(),
            finding,
        }
    }

    /// The ref the path was pushed under.
    pub fn ref_name(&self) -> &[u8] {
        &self.ref_name
    }

    /// The refused path, as git stores it; `/` for a finding that has no tree path.
    pub fn path(&self) -> &[u8] {
        &self.path
    }

    /// The rule that refused it.
    pub fn finding(&self) -> &Finding {
        &self.finding
    }
}

// A finding at the path the scan asked about keeps the entry's raw bytes, so a non-UTF-8
// path survives; a finding a rule set placed elsewhere carries its own path.
fn rejection(ref_name: &[u8], raw: &[u8], lossy: &str, finding: Finding) -> Rejection {
    let path = if finding.path() == lossy {
        raw.to_vec()
    } else {
        finding.path().as_bytes().to_vec()
    };
    Rejection {
        ref_name: ref_name.to_vec(),
        path,
        finding,
    }
}

/// The check for one push. `Ok(vec![])` accepts. An override accepts without touching git.
/// Deletions carry nothing to scan, though a non-admin's delete of a protected branch is refused
/// as `scan_with` describes. Per ref, in stdin order, the target is peeled: a commit yields its
/// new commits (`--not --all` plus every earlier ref's tip), path rules (generic, then the
/// kind) over every changed entry, and content rules over the entries whose blob is new to
/// the repository or whose path the kind `reads`, each `(blob, path)` pair once per push; in
/// import mode the tip tree replaces both lists. A tree target is scanned whole (every entry a
/// candidate); a blob target is one entry at path `/`. Blobs over `MAX_CONTENT_BYTES` are not
/// read: the generic set skips them, and a kind may refuse one at a path it reads through
/// `check` with `Blob::TooLarge`. Per ref the path-rule rejections come first, then the
/// content-rule ones, in entry order; a path refused by a path rule is not content-checked.
/// The generic content rules also run over the message of every new commit and every new
/// annotated tag behind the ref (the pushed tag's chain included), each object once per push
/// under the first ref that lists it, reported at path `/` after the ref's content hits; import
/// mode scans no message. A commit or tag object over `MAX_CONTENT_BYTES` is skipped like a
/// blob. An unset kind means generic rules only; a kind the registry does not know refuses
/// with `ScanError::UnsupportedKind` unless every update is a delete. The kind's rule set runs
/// as `scan_with` describes, and a non-admin's write outside branches and tags is refused there.
pub fn scan(env: &HookEnv, updates: &[RefUpdate], git: &Git) -> Result<Vec<Rejection>, ScanError> {
    if env.override_id().is_some() {
        return Ok(Vec::new());
    }
    let kind = match env.kind() {
        None => None,
        Some(name) => match kinds::by_name(name) {
            Some(rules) => Some(rules),
            None if updates.iter().all(RefUpdate::is_delete) => None,
            None => return Err(ScanError::UnsupportedKind),
        },
    };
    scan_with(env, kind, updates, git)
}

/// `scan` with the rule set given rather than looked up, and no override check. Every call into
/// `rules` is panic-guarded; a panic, an `abi()` other than `RULES_ABI` (checked before any git
/// call) or a finding whose rule is empty or not `[a-z0-9_]` fails with `ScanError::Rules`.
/// After the history passes, every update whose old and new values both peel to commits gets a
/// tip pass: `check` with `Change::tip` at each path between the two tips that the kind `reads`.
/// Its findings sort after the ref's other hits, and a tip or format finding is dropped when an
/// earlier hit has the same ref, path and rule. When `env` names a kind and a rule set is given,
/// every created or format-touching update to a commit gets a format pass: its `format_file` must
/// hold a format the rule set lists, or the ref gets one `format_unsupported` finding, sorted
/// last. A created tag whose peeled commit the repository's refs already reach is not judged,
/// except in import mode. For a non-admin, `default_branch_rewrites`, `foreign_refs` and
/// `tag_rewrites` over each update add their refusals last, followed per ref by
/// `default_branch_missing` over the whole push.
/// A `safety_relaxation` finding is dropped for an admin pusher.
/// For anyone else, a tip-pass `safety_relaxation` on a ref other than the default branch is
/// dropped at each path where the tip pass from the default branch's current tip to the new tip,
/// as `Role::Write`, finds none; a missing default branch keeps them all. A created branch other
/// than the default is judged by the tip pass from the default branch's pre-push tip, keeping only
/// `safety_relaxation`; no default branch before the push judges nothing.
pub fn scan_with(
    env: &HookEnv,
    rules: Option<&dyn RuleSet>,
    updates: &[RefUpdate],
    git: &Git,
) -> Result<Vec<Rejection>, ScanError> {
    if let Some(r) = rules
        && guarded(|| r.abi())? != RULES_ABI
    {
        return Err(ScanError::Rules);
    }
    let kind = GuardedRules(rules);
    let role = kind_role(env.role());
    // A writer's relaxations are judged against the default branch, asked with the peels.
    let base = env
        .default_branch()
        .filter(|_| role != Role::Admin && rules.is_some())
        .map(|default| format!("refs/heads/{default}"));
    let peels = Peels::ask(git, updates, base.as_deref())?;
    let new_tags = if env.is_import() {
        NewTags::default()
    } else {
        NewTags::ask(git, updates, &peels)?
    };
    // Passes 0 to 5 are path rule, content, message, tip, format and ref protection, so the
    // final sort groups each ref's hits by pass in entry order, then in `check`'s order.
    let mut hits: Vec<(HitKey, Rejection)> = Vec::new();
    let mut candidates: HashMap<Sha, Vec<(usize, usize, Vec<u8>)>> = HashMap::new();
    let mut seen: Vec<Sha> = Vec::new();
    let mut seen_set: HashSet<Sha> = HashSet::new();
    // An import may point many refs at one tip; its tree is listed once, on its first ref, and
    // freed after its last.
    let mut trees: HashMap<Sha, Vec<Entry>> = HashMap::new();
    let mut tree_refs: HashMap<Sha, usize> = HashMap::new();
    // A (blob, path) pair is content-checked once, under the first ref that brings it.
    let mut queued: HashSet<(Sha, Vec<u8>)> = HashSet::new();
    // Message candidates in queue order; the map both finds a streamed object's (ref, index)
    // and keeps each object to the first ref that lists it.
    let mut messages: Vec<Sha> = Vec::new();
    let mut message_slots: HashMap<Sha, (usize, usize)> = HashMap::new();
    // Gather each ref's peel, tags and commit list in stdin order; the lists' entries come
    // from one diff over every list, which `new_commits` keeps disjoint by excluding earlier
    // targets. Each ref holds only names until the entry phase reaches it.
    let mut gathered = Vec::new();
    let mut lists: Vec<Vec<Sha>> = Vec::new();
    for (ri, update) in updates.iter().enumerate() {
        if update.is_delete() {
            continue;
        }
        let (target, object) = peels.get(update.new())?;
        let tags = new_tags.chain(update.new())?;
        let (source, commits) = match object {
            ObjectType::Commit if !env.is_import() => {
                // Commits shared with an earlier ref are listed once, under that ref. A target
                // already walked has no commits left once it is excluded.
                let commits = if seen_set.contains(&target) {
                    Vec::new()
                } else {
                    git.new_commits(&target, &seen)?
                };
                seen_set.insert(target.clone());
                seen.push(target.clone());
                (Source::History(target), commits)
            }
            ObjectType::Commit | ObjectType::Tree => {
                *tree_refs.entry(target.clone()).or_default() += 1;
                (Source::Tree(target), Vec::new())
            }
            ObjectType::Blob => (Source::Blob(target), Vec::new()),
        };
        gathered.push((ri, source, tags));
        lists.push(commits);
    }
    let diffed = git.changed_entries_each(&lists)?;
    for (((ri, source, tags), commits), diffed) in gathered.into_iter().zip(lists).zip(diffed) {
        let update = &updates[ri];
        // A blob counts as new under every ref, since the kind's content rule depends on path;
        // with no commits there are no entries for the fresh set to filter.
        let (entries, fresh) = match source {
            Source::History(target) => {
                let fresh = if commits.is_empty() {
                    HashSet::new()
                } else {
                    git.new_objects(&target, &[])?
                };
                (diffed, Some(fresh))
            }
            Source::Tree(target) => {
                let left = tree_refs.get_mut(&target).map_or(0, |n| {
                    *n -= 1;
                    *n
                });
                let listed = match trees.remove(&target) {
                    Some(listed) => listed,
                    None => git.tree_entries(&target)?,
                };
                if left > 0 {
                    trees.insert(target, listed.clone());
                }
                (listed, None)
            }
            Source::Blob(target) => (vec![Entry::new(b"/".to_vec(), target)], None),
        };
        for sha in commits.into_iter().chain(tags) {
            if let hash_map::Entry::Vacant(slot) = message_slots.entry(sha.clone()) {
                slot.insert((ri, messages.len()));
                messages.push(sha);
            }
        }
        for (ei, entry) in entries.into_iter().enumerate() {
            let path = entry.path_lossy();
            let refused = match generic::path_rule(&path) {
                Some(finding) => Some(finding),
                None => kind.path_rule(&path)?,
            };
            if let Some(finding) = refused {
                hits.push((
                    HitKey {
                        ref_index: ri,
                        pass: 0,
                        entry: ei,
                        finding: 0,
                    },
                    rejection(update.name(), entry.path(), &path, finding),
                ));
            } else if (fresh.as_ref().is_none_or(|f| f.contains(entry.sha()))
                || kind.reads(&path)?)
                && queued.insert((entry.sha().clone(), entry.path().to_vec()))
            {
                candidates.entry(entry.sha().clone()).or_default().push((
                    ri,
                    ei,
                    entry.path().to_vec(),
                ));
            }
        }
    }
    content_pass(git, kind, role, updates, candidates, &mut hits)?;
    git.for_each_message(&messages, |sha, message| {
        if let (Some(&(ri, mi)), Some(finding)) =
            (message_slots.get(sha), generic::content_rule("/", message))
        {
            hits.push((
                HitKey {
                    ref_index: ri,
                    pass: 2,
                    entry: mi,
                    finding: 0,
                },
                rejection(updates[ri].name(), b"/", "/", finding),
            ));
        }
    })?;
    // Each ref's tip diff is taken once and shared by the tip and format passes.
    let mut diffs = Vec::with_capacity(updates.len());
    for (ri, update) in updates.iter().enumerate() {
        let diff = ref_tip_diff(kind, update, git)?;
        for (at, r) in tip_pass(kind, update, diff.as_deref(), role, git)? {
            hits.push((
                HitKey {
                    ref_index: ri,
                    pass: 3,
                    entry: at.entry,
                    finding: at.finding,
                },
                r,
            ));
        }
        diffs.push(diff);
    }
    // A writer's relaxations on other branches, and every branch the push creates, are judged
    // against the default branch's pre-push tip. The tip is read only when something is judged.
    if role != Role::Admin
        && rules.is_some()
        && let Some(default) = env.default_branch()
        && judged(default, updates, &hits)
        && let Some(base) = peels.base()?
    {
        let push = PushView {
            kind,
            updates,
            peels: &peels,
            git,
        };
        against_default(&push, default, &base, &diffs, role, &mut hits)?;
    }
    // Only the server names a kind, so a rule set injected without one is never format-checked.
    if env.kind().is_some() {
        for (ri, r) in format_pass(kind, updates, &diffs, &peels, git, env.is_import())? {
            hits.push((
                HitKey {
                    ref_index: ri,
                    pass: 4,
                    entry: 0,
                    finding: 0,
                },
                r,
            ));
        }
    }
    // An admin may rewrite or omit the default branch and write any ref, so none of these
    // checks is even run for one.
    if role != Role::Admin {
        // The presence check sees the whole push, since any one update may create the branch;
        // entry 1 sorts each refusal after that ref's own protection lines.
        let missing = default_branch_missing(env.default_branch(), updates, git)?;
        let mut missing = missing.into_iter().peekable();
        for (ri, update) in updates.iter().enumerate() {
            if !update.is_delete()
                && let Some(r) = missing.next_if(|r| r.ref_name == update.name())
            {
                hits.push((
                    HitKey {
                        ref_index: ri,
                        pass: 5,
                        entry: 1,
                        finding: 0,
                    },
                    r,
                ));
            }
        }
        for (ri, update) in updates.iter().enumerate() {
            let one = std::slice::from_ref(update);
            let refused = default_branch_rewrites(env.default_branch(), one, git)?;
            for r in refused
                .into_iter()
                .chain(foreign_refs(one))
                .chain(tag_rewrites(one))
            {
                hits.push((
                    HitKey {
                        ref_index: ri,
                        pass: 5,
                        entry: 0,
                        finding: 0,
                    },
                    r,
                ));
            }
        }
    }
    if role == Role::Admin {
        hits.retain(|(_, r)| r.finding.code() != Code::SafetyRelaxation);
    }
    // Passes 0 to 2 are already once per object per push; a tip or format hit is dropped only
    // when an earlier hit names the same ref, path and rule.
    hits.sort_by_key(|(key, _)| *key);
    let mut reported: HashSet<(Vec<u8>, Vec<u8>, String)> = HashSet::new();
    hits.retain(|(key, r)| {
        let fresh = reported.insert((
            r.ref_name.clone(),
            r.path.clone(),
            r.finding.rule().to_owned(),
        ));
        fresh || key.pass < 3
    });
    Ok(hits.into_iter().map(|(_, r)| r).collect())
}

/// The safety relaxations a push the server has already accepted would carry for a non-admin:
/// the tip pass alone over `updates`, as `Role::Write`, keeping only `safety_relaxation`
/// findings, each once per (ref, path, rule), in update order then tip-pass order. With a
/// `default_branch`, those are judged against it as `scan_with` judges a writer's, from the old
/// value of its update in `updates` (zero: no judgment), else its current tip; `None` judges
/// nothing. Fails like `scan_with` on a git error or a failing rule set.
pub fn accepted_relaxations(
    rules: &dyn RuleSet,
    default_branch: Option<&str>,
    updates: &[RefUpdate],
    git: &Git,
) -> Result<Vec<Rejection>, ScanError> {
    if guarded(|| rules.abi())? != RULES_ABI {
        return Err(ScanError::Rules);
    }
    let kind = GuardedRules(Some(rules));
    let mut hits: Vec<(HitKey, Rejection)> = Vec::new();
    let mut diffs = Vec::with_capacity(updates.len());
    for (ri, update) in updates.iter().enumerate() {
        let diff = ref_tip_diff(kind, update, git)?;
        for (at, r) in tip_pass(kind, update, diff.as_deref(), Role::Write, git)? {
            hits.push((
                HitKey {
                    ref_index: ri,
                    pass: 3,
                    entry: at.entry,
                    finding: at.finding,
                },
                r,
            ));
        }
        diffs.push(diff);
    }
    if let Some(default) = default_branch
        && judged(default, updates, &hits)
    {
        // The push has landed, so the default branch's pre-push tip is its update's old value.
        let default_ref = format!("refs/heads/{default}");
        let rev = match updates.iter().find(|u| u.name() == default_ref.as_bytes()) {
            Some(update) if update.old().is_zero() => None,
            Some(update) => Some(update.old().to_string()),
            None => Some(default_ref),
        };
        if let Some(rev) = rev {
            let peels = Peels::ask(git, updates, Some(&rev))?;
            if let Some(base) = peels.base()? {
                let push = PushView {
                    kind,
                    updates,
                    peels: &peels,
                    git,
                };
                against_default(&push, default, &base, &diffs, Role::Write, &mut hits)?;
            }
        }
    }
    hits.sort_by_key(|(key, _)| *key);
    // Two tip entries may yield a finding at the same path, so the key guards against a repeat.
    let mut logged: HashSet<(Vec<u8>, Vec<u8>, String)> = HashSet::new();
    Ok(hits
        .into_iter()
        .map(|(_, r)| r)
        .filter(|r| {
            r.finding.code() == Code::SafetyRelaxation
                && logged.insert((
                    r.ref_name.clone(),
                    r.path.clone(),
                    r.finding.rule().to_owned(),
                ))
        })
        .collect())
}

/// The `safety_relaxation` refusals for `updates` that delete or rewrite a protected branch:
/// `refs/heads/<default_branch>` exactly, or every `refs/heads/*` when `default_branch` is
/// `None`. A delete is `branch_delete` with no git call; a move whose old or new value does not
/// peel to a commit, or whose new commit does not descend from the old one, is `force_push`.
/// Each is at path `/`, in update order. A git error fails the whole check.
pub fn default_branch_rewrites(
    default_branch: Option<&str>,
    updates: &[RefUpdate],
    git: &Git,
) -> Result<Vec<Rejection>, ScanError> {
    let protected = |name: &[u8]| match default_branch {
        Some(branch) => name.strip_prefix(b"refs/heads/") == Some(branch.as_bytes()),
        None => name.starts_with(b"refs/heads/"),
    };
    let mut found = Vec::new();
    for update in updates.iter().filter(|u| protected(u.name())) {
        let rule = if update.is_delete() {
            "branch_delete"
        } else if update.old().is_zero() || update.old() == update.new() {
            continue;
        } else {
            let (old, old_type) = git.peel(update.old())?;
            let (new, new_type) = git.peel(update.new())?;
            // A side that is not a commit has no history to descend from, so it is a rewrite.
            let both_commits = old_type == ObjectType::Commit && new_type == ObjectType::Commit;
            if both_commits && git.is_ancestor(&old, &new)? {
                continue;
            }
            "force_push"
        };
        let finding = Finding::new(Code::SafetyRelaxation, rule, "/");
        found.push(rejection(update.name(), b"/", "/", finding));
    }
    Ok(found)
}

/// The `safety_relaxation` refusals `default_branch_missing` for a push that would leave
/// `refs/heads/<default_branch>` absent: one at path `/` per non-delete update, in update order,
/// when the branch is named and non-empty, does not exist before the push, and no update in it
/// creates or moves the branch. A deletes-only push, or one naming the branch, makes no git call;
/// a git error fails the whole check.
pub fn default_branch_missing(
    default_branch: Option<&str>,
    updates: &[RefUpdate],
    git: &Git,
) -> Result<Vec<Rejection>, ScanError> {
    let Some(branch) = default_branch.filter(|b| !b.is_empty()) else {
        return Ok(Vec::new());
    };
    let full = [b"refs/heads/".as_slice(), branch.as_bytes()].concat();
    let writes = || updates.iter().filter(|u| !u.is_delete());
    if writes().next().is_none()
        || writes().any(|u| u.name() == full.as_slice())
        || git.ref_exists(&full)?
    {
        return Ok(Vec::new());
    }
    Ok(writes()
        .map(|u| {
            let finding = Finding::new(Code::SafetyRelaxation, "default_branch_missing", "/");
            rejection(u.name(), b"/", "/", finding)
        })
        .collect())
}

/// The `safety_relaxation` refusals `ref_namespace` at path `/`, in update order, for every
/// update (create, move or delete) whose raw name starts with neither `refs/heads/` nor
/// `refs/tags/`. Names alone decide, so no git call is made.
pub fn foreign_refs(updates: &[RefUpdate]) -> Vec<Rejection> {
    updates
        .iter()
        .filter(|u| !u.name().starts_with(b"refs/heads/") && !u.name().starts_with(b"refs/tags/"))
        .map(|u| {
            let finding = Finding::new(Code::SafetyRelaxation, "ref_namespace", "/");
            rejection(u.name(), b"/", "/", finding)
        })
        .collect()
}

/// The `safety_relaxation` refusals for `updates` that delete or move a tag, at path `/`, in
/// update order: `tag_delete` when the new value is zero, `tag_move` when the old value is
/// non-zero and differs from the new one. Raw values decide, never peeled, so no git call is made.
pub fn tag_rewrites(updates: &[RefUpdate]) -> Vec<Rejection> {
    updates
        .iter()
        .filter(|u| u.name().starts_with(b"refs/tags/"))
        .filter_map(|u| {
            let rule = if u.is_delete() {
                "tag_delete"
            } else if !u.old().is_zero() && u.old() != u.new() {
                "tag_move"
            } else {
                return None;
            };
            let finding = Finding::new(Code::SafetyRelaxation, rule, "/");
            Some(rejection(u.name(), b"/", "/", finding))
        })
        .collect()
}

/// What every judgment of one push reads: its rule set, updates, peels and git.
#[derive(Clone, Copy)]
struct PushView<'a> {
    kind: GuardedRules<'a>,
    updates: &'a [RefUpdate],
    peels: &'a Peels,
    git: &'a Git,
}

/// Whether `update` creates a branch: a `refs/heads/*` name whose old value is zero.
fn created_branch(update: &RefUpdate) -> bool {
    !update.is_delete() && update.old().is_zero() && update.name().starts_with(b"refs/heads/")
}

/// Whether `against_default` has anything to judge: a ref other than the default branch that
/// the push creates as a branch or that holds a pass-3 relaxation hit.
fn judged(default: &str, updates: &[RefUpdate], hits: &[(HitKey, Rejection)]) -> bool {
    let default_ref = format!("refs/heads/{default}");
    updates.iter().enumerate().any(|(ri, update)| {
        update.name() != default_ref.as_bytes()
            && (created_branch(update)
                || hits.iter().any(|(k, r)| {
                    k.ref_index == ri && k.pass == 3 && r.finding.code() == Code::SafetyRelaxation
                }))
    })
}

/// Judges `updates` against the default branch at `base` (its commit). For each ref other than
/// `refs/heads/<default>` with a tip diff in `diffs`, it drops that ref's pass-3 relaxation hits
/// at every path where the tip pass from `base` to the new tip, as `Role::Write`, finds none.
/// For each created `refs/heads/*` other than the default whose new value peels to a commit, it
/// adds the `safety_relaxation` findings of the tip pass from `base` to that commit, as `role`,
/// as pass-3 hits. Git and rule errors propagate.
fn against_default(
    push: &PushView<'_>,
    default: &str,
    base: &Sha,
    diffs: &[Option<Vec<TipEntry>>],
    role: Role,
    hits: &mut Vec<(HitKey, Rejection)>,
) -> Result<(), ScanError> {
    let PushView {
        kind,
        updates,
        peels,
        git,
    } = *push;
    let default_ref = format!("refs/heads/{default}");
    // Drop first: a created ref has no tip diff, so its added hits are never judged twice.
    for (ri, update) in updates.iter().enumerate() {
        let Some(diff) = diffs[ri].as_deref() else {
            continue;
        };
        if update.name() == default_ref.as_bytes() {
            continue;
        }
        let relaxed: HashSet<&[u8]> = hits
            .iter()
            .filter(|(k, r)| {
                k.ref_index == ri && k.pass == 3 && r.finding.code() == Code::SafetyRelaxation
            })
            .map(|(k, _)| diff[k.entry].path())
            .collect();
        if relaxed.is_empty() {
            continue;
        }
        let (new, _) = peels.get(update.new())?;
        let against: Vec<TipEntry> = git
            .tip_diff(base, &new)?
            .into_iter()
            .filter(|e| relaxed.contains(e.path()))
            .collect();
        let still: HashSet<Vec<u8>> = tip_pass(kind, update, Some(&against), Role::Write, git)?
            .into_iter()
            .filter(|(_, r)| r.finding.code() == Code::SafetyRelaxation)
            .map(|(_, r)| r.path)
            .collect();
        hits.retain(|(k, r)| {
            k.ref_index != ri
                || k.pass != 3
                || r.finding.code() != Code::SafetyRelaxation
                || still.contains(&r.path)
        });
    }
    // Then add: every created branch's diff from base comes from one call over the push's
    // created tips, kept apart from `diffs` so the format pass still reads them as created.
    let mut created: Vec<usize> = Vec::new();
    let mut tips: Vec<Sha> = Vec::new();
    for (ri, update) in updates.iter().enumerate() {
        if !created_branch(update) || update.name() == default_ref.as_bytes() {
            continue;
        }
        let (new, object) = peels.get(update.new())?;
        if object == ObjectType::Commit {
            created.push(ri);
            tips.push(new);
        }
    }
    let tip_diffs = git.tip_diffs(base, &tips)?;
    let refs: Vec<(usize, &RefUpdate, &[TipEntry])> = created
        .iter()
        .zip(&tip_diffs)
        .map(|(&ri, diff)| (ri, &updates[ri], diff.as_slice()))
        .collect();
    for (ri, at, r) in tip_pass_each(kind, &refs, role, git)? {
        if r.finding.code() == Code::SafetyRelaxation {
            hits.push((
                HitKey {
                    ref_index: ri,
                    pass: 3,
                    entry: at.entry,
                    finding: at.finding,
                },
                r,
            ));
        }
    }
    Ok(())
}

/// Where a hit sorts: by ref, then pass, then entry, then its place among one `check`'s findings.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct HitKey {
    ref_index: usize,
    pass: u8,
    entry: usize,
    finding: usize,
}

/// A tip-pass hit's place within its ref: the tip entry, then the finding of that entry's `check`.
#[derive(Clone, Copy)]
struct TipHit {
    entry: usize,
    finding: usize,
}

/// Where a ref's entries come from in `scan_with`'s entry phase: its new commits' diff, its
/// target's whole tree, or its target blob alone.
enum Source {
    History(Sha),
    Tree(Sha),
    Blob(Sha),
}

/// The kind's view of the pusher's role.
fn kind_role(role: AccessRole) -> Role {
    match role {
        AccessRole::Read => Role::Read,
        AccessRole::Write => Role::Write,
        AccessRole::Admin => Role::Admin,
    }
}

/// One update's `tip_diff` of old tip against new tip, or `None` for a delete, a created ref,
/// an old or new value that is not a commit, and a push without a rule set; a peel failure is
/// a git error.
fn ref_tip_diff(
    kind: GuardedRules<'_>,
    update: &RefUpdate,
    git: &Git,
) -> Result<Option<Vec<TipEntry>>, ScanError> {
    if kind.0.is_none() || update.is_delete() || update.old().is_zero() {
        return Ok(None);
    }
    let (old, old_type) = git.peel(update.old())?;
    let (new, new_type) = git.peel(update.new())?;
    if old_type != ObjectType::Commit || new_type != ObjectType::Commit {
        return Ok(None);
    }
    Ok(Some(git.tip_diff(&old, &new)?))
}

/// Most blob bytes the tip pass holds at once; one batch's blobs are read and dropped before
/// the next batch is read. 32 caps keeps the extra spawns a few percent of the read time.
pub const TIP_BLOB_BUDGET: u64 = 32 * generic::MAX_CONTENT_BYTES;

const _: () = assert!(
    TIP_BLOB_BUDGET >= 2 * generic::MAX_CONTENT_BYTES,
    "an entry holds at most two sides, each at most the cap, so every entry fits one batch"
);

/// Judges one update old tip against new tip: `check` with `Change::tip` at every path the
/// kind `reads` among those `diff` (from `ref_tip_diff`) lists, as `(TipHit, rejection)` in
/// entry order, then `check` order; no diff yields nothing. Every finding is kept, whatever `role`.
fn tip_pass(
    kind: GuardedRules<'_>,
    update: &RefUpdate,
    diff: Option<&[TipEntry]>,
    role: Role,
    git: &Git,
) -> Result<Vec<(TipHit, Rejection)>, ScanError> {
    let Some(diff) = diff else {
        return Ok(Vec::new());
    };
    let found = tip_pass_each(kind, &[(0, update, diff)], role, git)?;
    Ok(found.into_iter().map(|(_, at, r)| (at, r)).collect())
}

/// One tip-pass entry to judge: its update index and update, its entry index and entry in that
/// update's diff, and the entry's lossy path.
type TipItem<'a> = (usize, &'a RefUpdate, usize, &'a TipEntry, String);

/// The tip pass over several refs at once: `refs` holds (update index, update, diff) in update
/// order. One `blob_sizes` over every read side of every ref, then batches up to
/// TIP_BLOB_BUDGET across refs, one `for_each_blob` each. Hits come in refs order, then entry
/// order, then `check` order.
fn tip_pass_each(
    kind: GuardedRules<'_>,
    refs: &[(usize, &RefUpdate, &[TipEntry])],
    role: Role,
    git: &Git,
) -> Result<Vec<(usize, TipHit, Rejection)>, ScanError> {
    let mut entries: Vec<TipItem<'_>> = Vec::new();
    for &(ri, update, diff) in refs {
        for (ei, entry) in diff.iter().enumerate() {
            let lossy = entry.path_lossy();
            if (entry.old().is_some() || entry.new().is_some()) && kind.reads(&lossy)? {
                entries.push((ri, update, ei, entry, lossy));
            }
        }
    }
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let names: HashSet<Sha> = entries
        .iter()
        .flat_map(|(_, _, _, e, _)| e.old().into_iter().chain(e.new()))
        .cloned()
        .collect();
    let names: Vec<Sha> = names.into_iter().collect();
    let sizes = git.blob_sizes(&names)?;
    if names.iter().any(|sha| !sizes.contains_key(sha)) {
        return Err(no_size());
    }
    // Every name has a size from here on, so a lookup that misses cannot happen.
    let size = |sha: &Sha| sizes.get(sha).copied().unwrap_or_default();
    // Both sides of a change are needed at once, so entries are judged in batches whose blobs
    // at or under the cap are held together, up to TIP_BLOB_BUDGET bytes. A batch closes
    // before the entry that would take it past the budget; every entry fits an empty one.
    let mut found = Vec::new();
    let mut batch: Vec<&TipItem<'_>> = Vec::new();
    let mut blobs: HashSet<Sha> = HashSet::new();
    let mut held = 0;
    for item in &entries {
        let (_, _, _, entry, _) = item;
        let mut own: Vec<&Sha> = entry.old().into_iter().chain(entry.new()).collect();
        own.retain(|sha| size(sha) <= generic::MAX_CONTENT_BYTES);
        own.dedup();
        let cost: u64 = own
            .iter()
            .filter(|sha| !blobs.contains(**sha))
            .map(|sha| size(sha))
            .sum();
        if !batch.is_empty() && held + cost > TIP_BLOB_BUDGET {
            judge_tip_batch(kind, role, git, &batch, &blobs, &mut found)?;
            batch.clear();
            blobs.clear();
            held = 0;
        }
        for sha in own {
            if blobs.insert(sha.clone()) {
                held += size(sha);
            }
        }
        batch.push(item);
    }
    judge_tip_batch(kind, role, git, &batch, &blobs, &mut found)?;
    Ok(found)
}

/// Reads one tip-pass batch's `blobs` in a single stream and runs `check` on each of its
/// entries in order, pushing findings named by each entry's own ref onto `found`; the bytes
/// are dropped on return.
fn judge_tip_batch(
    kind: GuardedRules<'_>,
    role: Role,
    git: &Git,
    batch: &[&TipItem<'_>],
    blobs: &HashSet<Sha>,
    found: &mut Vec<(usize, TipHit, Rejection)>,
) -> Result<(), ScanError> {
    let names: Vec<Sha> = blobs.iter().cloned().collect();
    let mut read: HashMap<Sha, Vec<u8>> = HashMap::with_capacity(names.len());
    git.for_each_blob(&names, |sha, bytes| {
        read.insert(sha.clone(), bytes.to_vec());
    })?;
    // Every side at or under the cap is in `blobs`, so a side not there is over the cap, and
    // one there that git did not stream fails closed, like a missing size.
    let side = |sha: Option<&Sha>| -> Result<Option<Blob<'_>>, ScanError> {
        let Some(sha) = sha else { return Ok(None) };
        match read.get(sha) {
            Some(bytes) => Ok(Some(Blob::Bytes(bytes))),
            None if !blobs.contains(sha) => Ok(Some(Blob::TooLarge)),
            None => Err(no_size()),
        }
    };
    for (ri, update, ei, entry, lossy) in batch {
        let change = Change::tip(lossy, side(entry.old())?, side(entry.new())?, role);
        for (fi, finding) in kind.check(&change)?.into_iter().enumerate() {
            let at = TipHit {
                entry: *ei,
                finding: fi,
            };
            found.push((
                *ri,
                at,
                rejection(update.name(), entry.path(), lossy, finding),
            ));
        }
    }
    Ok(())
}

/// Judges the workspace format at each update's new tip, in update order: a ref whose format
/// file holds a version the rule set lists passes, any other gets a `format_unsupported`
/// rejection at the format file. Only a created ref (or one whose old value is not a commit) and
/// an update whose tip diff lists the format file are judged; a delete, a tree or blob target, a
/// push without a rule set, and outside an import a created tag whose peeled commit the refs
/// already reach are not. `diffs` holds each update's `ref_tip_diff`. Reachability is one
/// `new_commit_set` question over the created tags' peeled commits, whose git failure is
/// `ScanError::Git`.
fn format_pass(
    kind: GuardedRules<'_>,
    updates: &[RefUpdate],
    diffs: &[Option<Vec<TipEntry>>],
    peels: &Peels,
    git: &Git,
    import: bool,
) -> Result<Vec<(usize, Rejection)>, ScanError> {
    let Some(rules) = kind.0 else {
        return Ok(Vec::new());
    };
    // Decide which refs are judged, asking the rule set for the file once per such ref.
    let mut deciding: Vec<(usize, Sha, &'static str)> = Vec::new();
    // Created tags' commits, in update order without repeats, for one reachability question;
    // `created_tag` marks the judged refs whose verdict waits on its answer.
    let mut tag_commits: Vec<Sha> = Vec::new();
    let mut tag_commit_set: HashSet<Sha> = HashSet::new();
    let mut created_tag: HashSet<usize> = HashSet::new();
    for (ri, update) in updates.iter().enumerate() {
        if update.is_delete() {
            continue;
        }
        let (new, new_type) = peels.get(update.new())?;
        if new_type != ObjectType::Commit {
            continue;
        }
        if update.name().starts_with(b"refs/tags/") && update.old().is_zero() {
            created_tag.insert(ri);
            if tag_commit_set.insert(new.clone()) {
                tag_commits.push(new.clone());
            }
        }
        let file = guarded(|| rules.format_file())?;
        // An update that leaves the file alone keeps the format it was accepted with before.
        if diffs[ri]
            .as_deref()
            .is_some_and(|d| !d.iter().any(|e| e.path() == file.as_bytes()))
        {
            continue;
        }
        deciding.push((ri, new, file));
    }
    // A created tag on a commit the refs already reach brings no new content and opens no
    // workspace, so it is not judged; branches always are. An import has no refs, so never asks.
    if !import {
        let unreached = git.new_commit_set(&tag_commits)?;
        deciding.retain(|(ri, new, _)| !created_tag.contains(ri) || unreached.contains(new));
    }
    // Look every judged tip's file up in one batch per distinct path, then read each distinct
    // blob at or under the cap once.
    let mut found: Vec<Option<(Sha, u64)>> = vec![None; deciding.len()];
    let mut paths: Vec<&'static str> = Vec::new();
    for &(_, _, file) in &deciding {
        if !paths.contains(&file) {
            paths.push(file);
        }
    }
    for path in paths {
        let at: Vec<usize> = (0..deciding.len())
            .filter(|&i| deciding[i].2 == path)
            .collect();
        let revs: Vec<Sha> = at.iter().map(|&i| deciding[i].1.clone()).collect();
        for (i, answer) in at.into_iter().zip(git.blobs_at(&revs, path)?) {
            found[i] = answer;
        }
    }
    let mut wanted: Vec<Sha> = Vec::new();
    let mut distinct: HashSet<&Sha> = HashSet::new();
    for (sha, size) in found.iter().flatten() {
        if *size <= generic::MAX_CONTENT_BYTES && distinct.insert(sha) {
            wanted.push(sha.clone());
        }
    }
    // Each blob is judged as it streams, so one body is held at a time; the first rule-set
    // failure stops judging and fails the pass once the stream ends.
    let mut versions: HashMap<Sha, Option<String>> = HashMap::with_capacity(wanted.len());
    let mut failed = None;
    git.for_each_blob(&wanted, |sha, bytes| {
        if failed.is_some() {
            return;
        }
        match guarded(|| rules.detect_format(bytes)) {
            Ok(version) => {
                versions.insert(sha.clone(), version);
            }
            Err(e) => failed = Some(e),
        }
    })?;
    if let Some(e) = failed {
        return Err(e);
    }
    // A missing file, a directory in its place and a file over the cap all read as no format.
    let mut refused = Vec::new();
    for ((ri, _, file), answer) in deciding.into_iter().zip(found) {
        let mut version = None;
        if let Some((sha, size)) = answer
            && size <= generic::MAX_CONTENT_BYTES
        {
            version = versions.get(&sha).ok_or_else(no_size)?.clone();
        }
        let formats = guarded(|| rules.formats())?;
        if version.is_some_and(|v| formats.contains(&v.as_str())) {
            continue;
        }
        let finding = Finding::new(Code::FormatUnsupported, "format_unsupported", file);
        refused.push((
            ri,
            Rejection::new(updates[ri].name(), file.as_bytes(), finding),
        ));
    }
    Ok(refused)
}

/// The peel of every non-delete update's new value, and the default branch's commit when asked,
/// asked of git once per push. A name's own failure is kept and raised at the first read of it,
/// where a per-ref peel would fail.
struct Peels {
    map: HashMap<Sha, KeptPeel>,
    base: Result<Option<Sha>, (&'static str, String)>,
}

/// A peel, or the subcommand and detail of its failure, rebuilt on each read.
type KeptPeel = Result<(Sha, ObjectType), (&'static str, String)>;

impl Peels {
    /// Asks for `base` too when given and the push has a non-delete update; else it stays `None`.
    fn ask(git: &Git, updates: &[RefUpdate], base: Option<&str>) -> Result<Peels, ScanError> {
        let mut names: Vec<Sha> = Vec::new();
        let mut distinct: HashSet<&Sha> = HashSet::new();
        for update in updates.iter().filter(|u| !u.is_delete()) {
            if distinct.insert(update.new()) {
                names.push(update.new().clone());
            }
        }
        let (answers, base) = match base.filter(|_| !names.is_empty()) {
            Some(rev) => {
                let (answers, commit) = git.peel_each_and_commit(&names, rev)?;
                let kept = match commit {
                    Ok(tip) => Ok(tip),
                    Err(GitCmdError::Output { subcommand, detail }) => Err((subcommand, detail)),
                    Err(other) => return Err(ScanError::Git(other)),
                };
                (answers, kept)
            }
            None => (git.peel_each(&names)?, Ok(None)),
        };
        let mut map = HashMap::with_capacity(names.len());
        for (name, answer) in names.into_iter().zip(answers) {
            // A per-name failure is only ever an unreadable reply line; anything else fails now.
            let kept = match answer {
                Ok(peeled) => Ok(peeled),
                Err(GitCmdError::Output { subcommand, detail }) => Err((subcommand, detail)),
                Err(other) => return Err(ScanError::Git(other)),
            };
            map.insert(name, kept);
        }
        Ok(Peels { map, base })
    }

    /// The default branch's commit, `None` when not asked or missing; a kept failure fails here.
    fn base(&self) -> Result<Option<Sha>, ScanError> {
        match &self.base {
            Ok(tip) => Ok(tip.clone()),
            Err((subcommand, detail)) => Err(ScanError::Git(GitCmdError::Output {
                subcommand,
                detail: detail.clone(),
            })),
        }
    }

    /// The peel of `sha`, which must be one of the asked names; any other fails closed.
    fn get(&self, sha: &Sha) -> Result<(Sha, ObjectType), ScanError> {
        match self.map.get(sha) {
            Some(Ok(peeled)) => Ok(peeled.clone()),
            Some(Err((subcommand, detail))) => Err(ScanError::Git(GitCmdError::Output {
                subcommand,
                detail: detail.clone(),
            })),
            None => Err(ScanError::Git(GitCmdError::Output {
                subcommand: "cat-file",
                detail: "no peel for a pushed tip".to_owned(),
            })),
        }
    }
}

/// Every annotated tag new to the repository behind the push's annotated tips, and each one's
/// target, asked of git once per push. A ref's new tags are the prefix of its tag chain that
/// lies in the set, which is what a per-ref `new_tags` lists, in the same order.
#[derive(Default)]
struct NewTags {
    set: HashSet<Sha>,
    targets: HashMap<Sha, Sha>,
}

impl NewTags {
    /// Asks only for tips that peel to another object; a tip that is not a tag has no new tags.
    fn ask(git: &Git, updates: &[RefUpdate], peels: &Peels) -> Result<NewTags, ScanError> {
        let mut tips: Vec<Sha> = Vec::new();
        let mut distinct: HashSet<&Sha> = HashSet::new();
        for update in updates.iter().filter(|u| !u.is_delete()) {
            if let Some(Ok((target, _))) = peels.map.get(update.new())
                && target != update.new()
                && distinct.insert(update.new())
            {
                tips.push(update.new().clone());
            }
        }
        let set = git.new_tag_set(&tips)?;
        let names: Vec<Sha> = set.iter().cloned().collect();
        let targets = git.tag_targets(&names)?;
        Ok(NewTags { set, targets })
    }

    /// The new tags from `tip` down its chain, tip first. The walk is bounded by the set's size,
    /// so a broken answer fails closed instead of looping.
    fn chain(&self, tip: &Sha) -> Result<Vec<Sha>, ScanError> {
        let broken = |detail: &str| {
            ScanError::Git(GitCmdError::Output {
                subcommand: "cat-file",
                detail: detail.to_owned(),
            })
        };
        let mut chain = Vec::new();
        let mut at = tip;
        while self.set.contains(at) {
            if chain.len() == self.set.len() {
                return Err(broken("tag chain loops"));
            }
            chain.push(at.clone());
            at = self
                .targets
                .get(at)
                .ok_or_else(|| broken("no target for a new tag"))?;
        }
        Ok(chain)
    }
}

/// Every blob a pass reads is one git has just named, so a missing size or body fails closed.
fn no_size() -> ScanError {
    ScanError::Git(GitCmdError::Output {
        subcommand: "cat-file",
        detail: "no blob size for a candidate".to_owned(),
    })
}

/// Streams every candidate blob at or under the cap once and runs the content rules for each
/// path it sits at: the generic set on the bytes, then, when it finds nothing, every distinct
/// `check` finding of the kind. A blob over the cap is never read; only the kind's `check` with
/// `Blob::TooLarge` may refuse it.
fn content_pass(
    git: &Git,
    kind: GuardedRules<'_>,
    role: Role,
    updates: &[RefUpdate],
    candidates: HashMap<Sha, Vec<(usize, usize, Vec<u8>)>>,
    hits: &mut Vec<(HitKey, Rejection)>,
) -> Result<(), ScanError> {
    let names: Vec<Sha> = candidates.keys().cloned().collect();
    let sizes = git.blob_sizes(&names)?;
    // Every candidate is a blob git has just named, so a missing size fails closed.
    let mut kept = Vec::with_capacity(names.len());
    for sha in names {
        match sizes.get(&sha) {
            Some(&n) if n <= generic::MAX_CONTENT_BYTES => kept.push(sha),
            Some(_) => {
                for (ri, ei, path) in candidates.get(&sha).into_iter().flatten() {
                    let lossy = String::from_utf8_lossy(path);
                    let findings = if kind.reads(&lossy)? {
                        kind.check(&Change::history(&lossy, Blob::TooLarge, role))?
                    } else {
                        Vec::new()
                    };
                    for (fi, finding) in findings.into_iter().enumerate() {
                        hits.push((
                            HitKey {
                                ref_index: *ri,
                                pass: 1,
                                entry: *ei,
                                finding: fi,
                            },
                            rejection(updates[*ri].name(), path, &lossy, finding),
                        ));
                    }
                }
            }
            None => return Err(no_size()),
        }
    }
    // The blob stream cannot stop early, so the first rule-set failure is kept and every later
    // blob is skipped.
    let mut failed = None;
    git.for_each_blob(&kept, |sha, bytes| {
        if failed.is_some() {
            return;
        }
        // The generic patterns depend on the bytes alone, so they run once per blob and the
        // hit is re-placed at each path the blob sits at.
        let generic_hit = generic::content_rule("", bytes);
        for (ri, ei, path) in candidates.get(sha).into_iter().flatten() {
            let lossy = String::from_utf8_lossy(path);
            let findings = match &generic_hit {
                Some(f) => vec![Finding::new(f.code(), f.rule(), &lossy)],
                None => match kind.check(&Change::history(&lossy, Blob::Bytes(bytes), role)) {
                    Ok(findings) => findings,
                    Err(e) => {
                        failed = Some(e);
                        return;
                    }
                },
            };
            for (fi, finding) in findings.into_iter().enumerate() {
                hits.push((
                    HitKey {
                        ref_index: *ri,
                        pass: 1,
                        entry: *ei,
                        finding: fi,
                    },
                    rejection(updates[*ri].name(), path, &lossy, finding),
                ));
            }
        }
    })?;
    failed.map_or(Ok(()), Err)
}

thread_local! {
    /// Set while this thread is inside a guarded rule-set call, for the quiet panic hook.
    static IN_RULE_CALL: Cell<bool> = const { Cell::new(false) };
}

/// Whether the current thread is inside a guarded rule-set call.
pub(crate) fn in_rule_call() -> bool {
    IN_RULE_CALL.try_with(Cell::get).unwrap_or(false)
}

/// Runs one call into a rule set, turning a panic into `ScanError::Rules`. The thread is
/// marked as in a rule call meanwhile; catch_unwind returns on unwind too, so the mark is
/// always restored.
fn guarded<T>(f: impl FnOnce() -> T) -> Result<T, ScanError> {
    let outer = IN_RULE_CALL.replace(true);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    IN_RULE_CALL.set(outer);
    result.map_err(|_| ScanError::Rules)
}

/// The push's rule set, if any, reached only through guarded calls whose findings are checked.
#[derive(Clone, Copy)]
struct GuardedRules<'a>(Option<&'a dyn RuleSet>);

impl GuardedRules<'_> {
    fn path_rule(self, path: &str) -> Result<Option<Finding>, ScanError> {
        let Some(r) = self.0 else { return Ok(None) };
        guarded(|| r.path_rule(path))?.map(valid).transpose()
    }

    fn reads(self, path: &str) -> Result<bool, ScanError> {
        self.0.map_or(Ok(false), |r| guarded(|| r.reads(path)))
    }

    /// Every distinct finding of `check` in its order, the first of each (path, rule) kept, once
    /// every finding it returned has passed `valid`.
    fn check(self, change: &Change<'_>) -> Result<Vec<Finding>, ScanError> {
        let Some(r) = self.0 else {
            return Ok(Vec::new());
        };
        let findings = guarded(|| r.check(change))?
            .into_iter()
            .map(valid)
            .collect::<Result<Vec<_>, _>>()?;
        let mut kept: HashSet<(String, String)> = HashSet::new();
        Ok(findings
            .into_iter()
            .filter(|f| kept.insert((f.path().to_owned(), f.rule().to_owned())))
            .collect())
    }
}

/// A rule name goes on the wire as one field, so it must be non-empty `[a-z0-9_]`.
fn valid(finding: Finding) -> Result<Finding, ScanError> {
    let rule = finding.rule();
    let ok = !rule.is_empty()
        && rule
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if ok {
        Ok(finding)
    } else {
        Err(ScanError::Rules)
    }
}

/// Why the check could not run.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ScanError {
    /// A plumbing call failed.
    #[error(transparent)]
    Git(#[from] GitCmdError),
    /// The kind's rule set panicked, has another ABI or returned a malformed finding.
    #[error("kind rules failed")]
    Rules,
    /// The workspace kind has no rule set on this server.
    #[error("unsupported kind")]
    UnsupportedKind,
}

/// How many `potluck-reject` lines are printed at most.
pub const MAX_LINES: usize = 20;

/// How many bytes of a finding's detail `report` prints at most.
pub const MAX_DETAIL_BYTES: usize = 200;

/// `potluck-reject <code> <ref> <path> <rule>\n` for the first `MAX_LINES` rejections, then
/// `potluck-reject-more <n>\n` when `n` remain. The path and the ref are percent-encoded:
/// `%`, space, every byte of a control character (C0, DEL, C1), of a format character
/// (category Cf), of U+2028 and U+2029, and of an invalid UTF-8 sequence become `%XX`
/// (upper-case hex); every other byte is written as is. The line splits on spaces into
/// exactly five fields. A finding without a tree path (a commit or tag message, or a tag whose
/// target is a blob) carries the path `/`, which the encoding leaves as is and which no git
/// tree path can start with. A finding with a non-empty detail is followed by
/// `potluck-reject-detail <detail>\n`, the detail cut to at most `MAX_DETAIL_BYTES` on a
/// character boundary and then encoded the same way; detail lines do not count toward the cap.
pub fn report(rejections: &[Rejection], out: &mut impl Write) -> std::io::Result<()> {
    for r in rejections.iter().take(MAX_LINES) {
        writeln!(
            out,
            "potluck-reject {} {} {} {}",
            r.finding.code().as_str(),
            percent_encode(&r.ref_name),
            percent_encode(&r.path),
            r.finding.rule(),
        )?;
        if let Some(detail) = r.finding.detail().filter(|d| !d.is_empty()) {
            // Cut before encoding, so the cap bounds the rule set's text, not its escapes.
            let cut = &detail[..detail.floor_char_boundary(MAX_DETAIL_BYTES)];
            writeln!(
                out,
                "potluck-reject-detail {}",
                percent_encode(cut.as_bytes())
            )?;
        }
    }
    let rest = rejections.len().saturating_sub(MAX_LINES);
    if rest > 0 {
        writeln!(out, "potluck-reject-more {rest}")?;
    }
    Ok(())
}

/// The encoding `report` applies to one field.
pub fn percent_encode(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    // Valid UTF-8 stays readable except for characters that would break the line's fields or
    // hide or reorder text in a terminal; each byte of an invalid sequence is escaped so the
    // client can restore the exact path.
    for chunk in raw.utf8_chunks() {
        for c in chunk.valid().chars() {
            let separator = matches!(c, '\u{2028}' | '\u{2029}');
            if c == '%' || c == ' ' || c.is_control() || is_format(c) || separator {
                for &b in c.encode_utf8(&mut [0; 4]).as_bytes() {
                    push_escape(&mut out, b);
                }
            } else {
                out.push(c);
            }
        }
        for &b in chunk.invalid() {
            push_escape(&mut out, b);
        }
    }
    out
}

fn push_escape(out: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push('%');
    out.push(char::from(HEX[usize::from(byte >> 4)]));
    out.push(char::from(HEX[usize::from(byte & 0x0f)]));
}
