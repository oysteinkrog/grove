use std::path::{Path, PathBuf};

use time::OffsetDateTime;
use tracing::warn;

use crate::error::{GroveError, Result};
use crate::git::WorktreeMutator;
use crate::git::shell_backend::ShellBackend;
use crate::registry::Project;
use crate::repo::RepoContext;

/// Worktrees created with `--ephemeral` live under `<work_dir>/.scratch/<tag>`
/// instead of `<work_dir>/<tag>`. The location itself declares disposability:
/// `grove gc` sweeps everything under here on TTL, including unregistered
/// directories (raw clones), via mtime — see `bd-grove-lifecycle-p0ur.10`.
pub const SCRATCH_DIR: &str = ".scratch";

pub struct NewArgs {
    pub tag: String,
    pub issue: Option<u32>,
    pub branch: Option<String>,
    pub base: Option<String>,
    pub no_fetch: bool,
    pub ephemeral: bool,
    pub ttl: Option<String>,
}

pub fn run(args: &NewArgs, cx: &RepoContext) -> Result<()> {
    validate_tag(&args.tag)?;

    if cx.registry.projects.contains_key(&args.tag) {
        let existing_path = cx.registry.projects[&args.tag].path.clone();
        return Err(GroveError::DuplicateTag {
            tag: args.tag.clone(),
            existing_path,
        });
    }

    let branch = compute_branch_name(
        &args.tag,
        args.issue,
        args.branch.as_deref(),
        cx.resolved.issue_prefix.as_deref(),
    );

    let base_ref = compute_base_ref(
        args.base.as_deref(),
        &cx.resolved.upstream_remote,
        &cx.resolved.default_base,
    );

    let target = compute_target_path(&cx.resolved.work_dir, &args.tag, args.ephemeral);
    let expires_at = resolve_expiry(
        args.ephemeral,
        args.ttl.as_deref(),
        OffsetDateTime::now_utc(),
    )?;

    let backend = ShellBackend::new();

    if !args.no_fetch {
        backend.fetch(&cx.resolved.main_repo, &cx.resolved.upstream_remote)?;
    }

    // Copy from the clean base checkout, never from the main checkout, which
    // may be far behind and carries ignored files. Stable lanes copy from
    // their own stable base.
    let target_dir = target.parent().unwrap_or(&cx.resolved.work_dir);
    let mut copied_from = None;
    let mut reflinked = false;
    crate::fallback::reset();
    let prepared = prepare_base_for(&backend, cx, &base_ref, target_dir);
    let mut how = "reflink";
    if let Some(prepared) = prepared {
        let base_dir = prepared.path.clone();
        let made = add_from_source(
            &backend,
            cx,
            &base_dir,
            &target,
            &branch,
            &base_ref,
            Some(prepared.lock),
            None,
        )?;
        reflinked = made.is_some();
        how = made.unwrap_or(how);
        copied_from = Some(base_dir);
    }
    if !reflinked {
        // A plain checkout writes every tracked file: serialize it too.
        let heavy = crate::machine_lock::MachineLock::acquire(
            "copy",
            &crate::machine_lock::tag_of(&target),
        )
        .map_err(|e| GroveError::GitCommandFailed {
            cmd: "take the grove copy lock".to_string(),
            stderr: e,
        })?;
        backend.worktree_add(&cx.resolved.main_repo, &target, &branch, Some(&base_ref))?;
        backend.lfs_dedup_or_warn(&target);
        drop(heavy);
    }

    let project = Project {
        path: target.clone(),
        branch: branch.clone(),
        base: base_ref.clone(),
        created: OffsetDateTime::now_utc(),
        issue: args.issue,
        frozen: false,
        expires_at,
        owner: crate::events::Owner::detect_non_empty(),
    };

    let mut event = crate::events::Event::for_project("new", &cx.id, &args.tag, &project);
    event.ttl = args.ttl.clone();
    let how = if reflinked { how } else { "checkout" };
    event.copy = Some(how.to_string());

    crate::registry::Registry::insert_on_disk(&cx.grove_dir(), args.tag.clone(), project)
        .map_err(|e| GroveError::Registry { msg: e.to_string() })?;
    event.fallback = crate::fallback::report(how, &args.tag);
    crate::events::record(&event);

    println!("Created project '{}'", args.tag);
    if let Some(issue) = args.issue {
        println!(
            "  Issue:  {}-{issue}",
            cx.resolved.issue_prefix.as_deref().unwrap_or("ISSUE")
        );
    }
    println!("  Branch: {branch}");
    println!("  Base:   {base_ref}");
    println!("  Path:   {}", target.display());
    if let (true, Some(source)) = (reflinked, &copied_from) {
        println!("  Copy:   {how} of {}", source.display());
    }
    if let Some(expires_at) = expires_at {
        println!(
            "  Expires: {} (ephemeral)",
            expires_at
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_else(|_| expires_at.to_string())
        );
    }

    Ok(())
}

/// Make `target` on a new branch from the checkout `source`: a btrfs
/// snapshot when snapshot lanes are on and `source` allows it, else a reflink
/// copy. Returns how it was made, or `None` when neither could be used and
/// nothing was changed; the caller then makes a plain worktree.
/// `source_lock` is held until the source's files and index are captured.
#[allow(clippy::too_many_arguments)]
pub(crate) fn add_from_source(
    backend: &ShellBackend,
    cx: &RepoContext,
    source: &Path,
    target: &Path,
    branch: &str,
    start: &str,
    source_lock: Option<std::fs::File>,
    warm_from: Option<&Path>,
) -> Result<Option<&'static str>> {
    use crate::git::snapshot::{Checkout, snapshot_enabled, staging_dir};
    match backend.snapshot_probe(source, target) {
        Ok(probe) => {
            let layout = crate::config::repo::lane_layout(&cx.resolved.work_dir);
            // The source's build output is taken before the lane itself, so
            // it is never newer than the sources the fork gets.
            let stash = match (&layout, warm_from) {
                (Ok((build, _)), Some(from)) => {
                    match crate::git::build_dirs::stash_warm(
                        from,
                        build,
                        &staging_dir(&cx.resolved.work_dir),
                    ) {
                        Ok(dir) => Some(dir),
                        Err(e) => {
                            eprintln!("warning: no warm build output: {e}");
                            None
                        }
                    }
                }
                _ => None,
            };
            let made = backend.worktree_add_snapshot(
                &cx.resolved.main_repo,
                source,
                target,
                Checkout::NewBranch { branch, start },
                &staging_dir(&cx.resolved.work_dir),
                probe,
                source_lock,
            );
            if let Err(e) = made {
                if let (Some(dir), Ok((build, _))) = (&stash, &layout) {
                    crate::git::build_dirs::drop_warm_stash(dir, build);
                }
                return Err(e);
            }
            // The lane is not registered yet, so nothing else uses it.
            match &layout {
                Ok((build, _)) => {
                    for note in
                        crate::git::build_dirs::prepare_new_lane(target, build, stash.as_deref())
                    {
                        println!("  {note}");
                    }
                    if let Some(dir) = &stash {
                        crate::git::build_dirs::drop_warm_stash(dir, build);
                    }
                }
                Err(e) => eprintln!("warning: build subvolumes not made: {e}"),
            }
            return Ok(Some("snapshot"));
        }
        Err(why) if snapshot_enabled() => {
            eprintln!("note: not a snapshot lane: {why}");
            crate::fallback::note(format!("not a snapshot lane: {why}"));
        }
        Err(_) => {}
    }
    let reflinked = backend.worktree_add_reflinked_locked(
        &cx.resolved.main_repo,
        source,
        target,
        branch,
        Some(start),
        source_lock,
    )?;
    Ok(reflinked.then_some("reflink"))
}

/// Prepare the clean base checkout that a lane with base `base_ref` is copied
/// from: the stable base for a stable branch, the default base otherwise.
/// Returns `None` when no base can be used; the caller then makes a plain
/// worktree.
pub(crate) fn prepare_base_for(
    backend: &ShellBackend,
    cx: &RepoContext,
    base_ref: &str,
    target_dir: &Path,
) -> Option<crate::git::base::PreparedBase> {
    match crate::git::base::stable_version(&cx.resolved.upstream_remote, base_ref) {
        Some(version) => backend.prepare_stable_base(
            &cx.resolved.main_repo,
            &cx.resolved.work_dir,
            target_dir,
            &cx.resolved.upstream_remote,
            version,
        ),
        None => {
            let default_ref = compute_base_ref(
                None,
                &cx.resolved.upstream_remote,
                &cx.resolved.default_base,
            );
            backend.prepare_base(
                &cx.resolved.main_repo,
                &cx.resolved.work_dir,
                target_dir,
                &default_ref,
            )
        }
    }
}

pub fn validate_tag(tag: &str) -> Result<()> {
    if tag.is_empty() || tag.len() > 40 {
        return Err(GroveError::InvalidTag {
            tag: tag.to_string(),
            reason: format!("length must be 1–40, got {}", tag.len()),
        });
    }
    if tag.contains('/') || tag.contains(char::is_whitespace) {
        return Err(GroveError::InvalidTag {
            tag: tag.to_string(),
            reason: "must not contain slashes or whitespace".to_string(),
        });
    }
    Ok(())
}

pub fn compute_branch_name(
    tag: &str,
    issue: Option<u32>,
    branch_override: Option<&str>,
    issue_prefix: Option<&str>,
) -> String {
    if let Some(b) = branch_override {
        if issue.is_some() {
            warn!("Both --branch and --issue supplied; --branch takes precedence");
        }
        return b.to_string();
    }
    if let Some(n) = issue {
        let prefix = issue_prefix.unwrap_or("ISSUE");
        return format!("{prefix}-{n}-{tag}");
    }
    tag.to_string()
}

/// Expand a user-supplied base ref into a fully-qualified remote ref.
///
/// Rules (mirroring the Python `cmd_new`):
/// - No `/` in base → check if it looks like a version (digits.digits prefix) → prepend
///   `<upstream>/stable/`; otherwise prepend `<upstream>/`.
/// - Already contains `/` → use as-is.
/// - No `--base` supplied → `<upstream>/<default_base>`.
pub fn compute_base_ref(base: Option<&str>, upstream: &str, default_base: &str) -> String {
    match base {
        None => format!("{upstream}/{default_base}"),
        Some(b) if b.contains('/') => b.to_string(),
        Some(b) => {
            if looks_like_version(b) {
                format!("{upstream}/stable/{b}")
            } else {
                format!("{upstream}/{b}")
            }
        }
    }
}

fn looks_like_version(s: &str) -> bool {
    // e.g. "25.3", "1.0", "2024.10"
    let mut parts = s.splitn(2, '.');
    let major = parts.next().unwrap_or("");
    let minor = parts.next().unwrap_or("");
    !major.is_empty()
        && major.chars().all(|c| c.is_ascii_digit())
        && !minor.is_empty()
        && minor.chars().all(|c| c.is_ascii_digit())
}

/// Compute the worktree path for a tag: `<work_dir>/<tag>` normally, or
/// `<work_dir>/.scratch/<tag>` when `--ephemeral` is set.
pub fn compute_target_path(work_dir: &Path, tag: &str, ephemeral: bool) -> PathBuf {
    if ephemeral {
        work_dir.join(SCRATCH_DIR).join(tag)
    } else {
        work_dir.join(tag)
    }
}

/// Resolve the registry entry's `expires_at`: `None` for durable projects,
/// `Some(now + ttl)` for `--ephemeral` ones. `ttl` is parsed via
/// [`crate::ttl::parse_ttl`]; when omitted, [`crate::ttl::default_ttl`]
/// (14 days) applies. A `--ttl` passed without `--ephemeral` is a no-op,
/// flagged via a warning rather than an error — it's a likely mistake, not a
/// contract violation.
pub fn resolve_expiry(
    ephemeral: bool,
    ttl: Option<&str>,
    now: OffsetDateTime,
) -> Result<Option<OffsetDateTime>> {
    if !ephemeral {
        if ttl.is_some() {
            warn!("--ttl has no effect without --ephemeral");
        }
        return Ok(None);
    }

    let duration = match ttl {
        Some(raw) => crate::ttl::parse_ttl(raw).map_err(|e| GroveError::InvalidTtl {
            value: raw.to_string(),
            reason: e.to_string(),
        })?,
        None => crate::ttl::default_ttl(),
    };

    Ok(Some(now + duration))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── branch name computation ─────────────────────────────────────────────

    #[test]
    fn branch_no_issue_no_override() {
        let b = compute_branch_name("lazy-vm", None, None, None);
        assert_eq!(b, "lazy-vm");
    }

    #[test]
    fn branch_with_issue_and_prefix() {
        let b = compute_branch_name("lazy-vm", Some(9947), None, Some("DESKTOP"));
        assert_eq!(b, "DESKTOP-9947-lazy-vm");
    }

    #[test]
    fn branch_with_issue_no_prefix_falls_back() {
        let b = compute_branch_name("foo", Some(42), None, None);
        assert_eq!(b, "ISSUE-42-foo");
    }

    #[test]
    fn branch_override_wins_over_issue() {
        let b = compute_branch_name("foo", Some(42), Some("my-custom-branch"), Some("DESK"));
        assert_eq!(b, "my-custom-branch");
    }

    #[test]
    fn branch_override_no_issue() {
        let b = compute_branch_name("foo", None, Some("explicit"), None);
        assert_eq!(b, "explicit");
    }

    // ── base ref computation ────────────────────────────────────────────────

    #[test]
    fn stable_base_ref_picks_stable_base() {
        use crate::git::base::{stable_base_path, stable_version};
        let r = compute_base_ref(Some("26.1"), "if", "master");
        let version = stable_version("if", &r);
        assert_eq!(version, Some("26.1"));
        assert_eq!(
            stable_base_path(std::path::Path::new("/w"), version.unwrap()),
            std::path::PathBuf::from("/w/.grove/base-stable-26.1")
        );
        assert_eq!(
            stable_version("if", &compute_base_ref(None, "if", "master")),
            None
        );
        assert_eq!(
            stable_version("if", &compute_base_ref(Some("main"), "if", "master")),
            None
        );
    }

    #[test]
    fn base_none_uses_default() {
        let r = compute_base_ref(None, "if", "master");
        assert_eq!(r, "if/master");
    }

    #[test]
    fn base_version_gets_stable_prefix() {
        let r = compute_base_ref(Some("25.3"), "if", "master");
        assert_eq!(r, "if/stable/25.3");
    }

    #[test]
    fn base_version_single_digit_segments() {
        let r = compute_base_ref(Some("1.0"), "if", "master");
        assert_eq!(r, "if/stable/1.0");
    }

    #[test]
    fn base_plain_name_no_stable_prefix() {
        let r = compute_base_ref(Some("develop"), "if", "master");
        assert_eq!(r, "if/develop");
    }

    #[test]
    fn base_already_fully_qualified() {
        let r = compute_base_ref(Some("if/some/branch"), "if", "master");
        assert_eq!(r, "if/some/branch");
    }

    // ── tag validation ──────────────────────────────────────────────────────

    #[test]
    fn tag_with_slash_invalid() {
        assert!(validate_tag("foo/bar").is_err());
    }

    #[test]
    fn tag_with_space_invalid() {
        assert!(validate_tag("foo bar").is_err());
    }

    #[test]
    fn tag_empty_invalid() {
        assert!(validate_tag("").is_err());
    }

    #[test]
    fn tag_valid() {
        assert!(validate_tag("lazy-vm").is_ok());
        assert!(validate_tag("feature_x").is_ok());
    }

    // ── looks_like_version ──────────────────────────────────────────────────

    #[test]
    fn version_detection() {
        assert!(looks_like_version("25.3"));
        assert!(looks_like_version("1.0"));
        assert!(!looks_like_version("develop"));
        assert!(!looks_like_version("master"));
        assert!(!looks_like_version("25"));
        assert!(!looks_like_version(".3"));
    }

    // ── ephemeral path placement ─────────────────────────────────────────────

    #[test]
    fn target_path_non_ephemeral_is_direct_child() {
        let work_dir = Path::new("/c/work/desktop");
        let target = compute_target_path(work_dir, "myfeature", false);
        assert_eq!(target, PathBuf::from("/c/work/desktop/myfeature"));
    }

    #[test]
    fn target_path_ephemeral_lands_under_scratch() {
        let work_dir = Path::new("/c/work/desktop");
        let target = compute_target_path(work_dir, "probe-1", true);
        assert_eq!(target, PathBuf::from("/c/work/desktop/.scratch/probe-1"));
    }

    // ── expiry resolution / TTL default application ─────────────────────────

    #[test]
    fn non_ephemeral_never_gets_an_expiry() {
        let now = OffsetDateTime::now_utc();
        let expires_at = resolve_expiry(false, None, now).unwrap();
        assert!(expires_at.is_none());
    }

    #[test]
    fn non_ephemeral_with_ttl_is_still_none() {
        // --ttl without --ephemeral is a no-op (warned, not an error).
        let now = OffsetDateTime::now_utc();
        let expires_at = resolve_expiry(false, Some("7d"), now).unwrap();
        assert!(expires_at.is_none());
    }

    #[test]
    fn ephemeral_without_ttl_defaults_to_14_days() {
        let now = OffsetDateTime::now_utc();
        let expires_at = resolve_expiry(true, None, now).unwrap().unwrap();
        assert_eq!((expires_at - now).whole_days(), 14);
    }

    #[test]
    fn ephemeral_with_explicit_ttl_uses_it() {
        let now = OffsetDateTime::now_utc();
        let expires_at = resolve_expiry(true, Some("48h"), now).unwrap().unwrap();
        assert_eq!((expires_at - now).whole_hours(), 48);
    }

    #[test]
    fn ephemeral_with_invalid_ttl_errors() {
        let now = OffsetDateTime::now_utc();
        let err = resolve_expiry(true, Some("not-a-duration"), now).unwrap_err();
        assert!(matches!(err, GroveError::InvalidTtl { .. }));
    }
}
