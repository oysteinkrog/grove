//! The base checkout: a grove-owned worktree that `grove new` reflink-copies.
//!
//! The repo's main checkout is a poor copy source. It is often far behind
//! upstream, and it carries ignored files (local databases, settings, virtual
//! environments) that `git clean -fd` keeps, so every copy would inherit them.
//! The base checkout is a clean, detached worktree at the default upstream ref,
//! kept at `<work_dir>/.grove/base`. Nobody works in it.
//!
//! A lock file next to it (`<work_dir>/.grove/base.lock`) is held while the
//! base is moved and copied, so two `grove new` runs at once cannot see it
//! half-updated.
//!
//! Stable branches differ too much from the default branch to share its
//! blocks: a lane on stable/26.1 copied from the default base rewrote about
//! 1.4 GiB. Each stable branch therefore gets its own base,
//! `<work_dir>/.grove/base-stable-<version>`, with its own lock. It is made
//! once as a reflink copy of the default base, so it costs only the files
//! that differ. `GROVE_STABLE_BASES=0` sends stable lanes back to the
//! default base.

use crate::machine_lock::{MachineLock, tag_of};

use super::shell_backend::{ShellBackend, has_submodules, reflink_enabled};
use std::fs::File;
use std::path::{Path, PathBuf};

/// Path of the base checkout for a work_dir.
pub fn base_path(work_dir: &Path) -> PathBuf {
    work_dir.join(".grove").join("base")
}

/// Path of the base checkout for stable branch `version` (e.g. "26.1").
pub fn stable_base_path(work_dir: &Path, version: &str) -> PathBuf {
    work_dir
        .join(".grove")
        .join(format!("base-stable-{version}"))
}

/// True when `path` is a base checkout of `work_dir` (the default base or a
/// stable base), or inside one.
pub fn is_base_path(work_dir: &Path, path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(work_dir.join(".grove")) else {
        return false;
    };
    match rest.components().next() {
        Some(std::path::Component::Normal(name)) => {
            let name = name.to_string_lossy();
            name == "base" || name.starts_with("base-stable-")
        }
        _ => false,
    }
}

/// The stable version a base ref points at: "26.1" for `<upstream>/stable/26.1`
/// or `stable/26.1`. `None` for anything else, or when `GROVE_STABLE_BASES` is
/// set to 0, off, never or false.
pub fn stable_version<'a>(upstream: &str, base_ref: &'a str) -> Option<&'a str> {
    if stable_bases_disabled(std::env::var(STABLE_BASES_ENV).ok().as_deref()) {
        return None;
    }
    let rest = base_ref
        .strip_prefix(upstream)
        .and_then(|r| r.strip_prefix('/'))
        .unwrap_or(base_ref);
    let version = rest.strip_prefix("stable/")?;
    (!version.is_empty() && !version.contains('/')).then_some(version)
}

/// True when the value of `GROVE_STABLE_BASES` turns stable bases off.
fn stable_bases_disabled(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.to_ascii_lowercase().as_str(),
            "0" | "off" | "never" | "false"
        )
    })
}

/// Environment variable that turns per-stable-branch bases off.
pub const STABLE_BASES_ENV: &str = "GROVE_STABLE_BASES";

/// The base checkout, ready to copy, with its lock held. Drop the lock once
/// the copy is done.
pub struct PreparedBase {
    pub path: PathBuf,
    pub lock: File,
}

impl ShellBackend {
    /// Create the base checkout on first use, or move it to `base_ref`, and
    /// check that it is clean. Returns `None`, after printing why, when the
    /// base cannot be used; the caller then makes a plain worktree.
    ///
    /// `target_dir` is the directory the new worktree goes in. The base must
    /// be on the same filesystem, or reflinks would fail.
    pub fn prepare_base(
        &self,
        repo_path: &Path,
        work_dir: &Path,
        target_dir: &Path,
        base_ref: &str,
    ) -> Option<PreparedBase> {
        if !cfg!(target_os = "linux") || !reflink_enabled() || has_submodules(repo_path) {
            return None;
        }
        let base = base_path(work_dir);
        self.prepare_base_at(repo_path, &base, None, target_dir, base_ref)
    }

    /// Same as [`Self::prepare_base`] for the base of stable branch `version`.
    /// On first use the stable base is made as a reflink copy of the default
    /// base when that exists, so it costs only the files that differ.
    pub fn prepare_stable_base(
        &self,
        repo_path: &Path,
        work_dir: &Path,
        target_dir: &Path,
        upstream: &str,
        version: &str,
    ) -> Option<PreparedBase> {
        if !cfg!(target_os = "linux") || !reflink_enabled() || has_submodules(repo_path) {
            return None;
        }
        let base = stable_base_path(work_dir, version);
        let seed = base_path(work_dir);
        let base_ref = format!("{upstream}/stable/{version}");
        self.prepare_base_at(repo_path, &base, Some(&seed), target_dir, &base_ref)
    }

    fn prepare_base_at(
        &self,
        repo_path: &Path,
        base: &Path,
        seed: Option<&Path>,
        target_dir: &Path,
        base_ref: &str,
    ) -> Option<PreparedBase> {
        let grove_dir = base.parent()?.to_path_buf();
        match self.prepare_base_inner(repo_path, &grove_dir, base, seed, target_dir, base_ref) {
            Ok(prepared) => prepared,
            Err(msg) => {
                eprintln!(
                    "warning: not using the base checkout {}: {msg}",
                    base.display()
                );
                crate::fallback::note(format!(
                    "not using the base checkout {}: {msg}",
                    base.display()
                ));
                None
            }
        }
    }

    fn prepare_base_inner(
        &self,
        repo_path: &Path,
        grove_dir: &Path,
        base: &Path,
        seed: Option<&Path>,
        target_dir: &Path,
        base_ref: &str,
    ) -> Result<Option<PreparedBase>, String> {
        std::fs::create_dir_all(grove_dir).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(target_dir).map_err(|e| e.to_string())?;
        if !super::btrfs::same_filesystem(grove_dir, target_dir) {
            // Not an error: reflinks just cannot cross filesystems. Compared by
            // filesystem id, not st_dev: each btrfs subvolume has its own.
            return Ok(None);
        }

        let lock = lock_base(base)?;

        // With snapshot lanes on, the base is a subvolume so lanes can be
        // snapshots of it. An existing plain base is converted once.
        let snapshots = super::snapshot::snapshot_enabled()
            && super::btrfs::is_btrfs(grove_dir)
            && super::btrfs::btrfs_available();
        if snapshots && base.exists() && !super::btrfs::is_subvolume(base) {
            self.convert_base_to_subvolume(repo_path, base)?;
        }

        if base.exists() {
            if !base.join(".git").is_file() {
                return Err("it exists but is not a git worktree; remove it to recreate".into());
            }
            // Moving an old base to a new upstream commit can rewrite many
            // files: the same load the machine lock serializes. A base that
            // is already there (the common case) needs neither.
            let at = |rev: &str| {
                self.run_stdout(base, &["rev-parse", "--verify", "-q", rev])
                    .ok()
            };
            let wanted = format!("{base_ref}^{{commit}}");
            if at("HEAD").is_none() || at("HEAD") != at(&wanted) {
                let heavy = MachineLock::acquire("copy", &tag_of(base))?;
                self.run(base, &["checkout", "-q", "--detach", base_ref])
                    .map_err(|e| e.to_string())?;
                drop(heavy);
            }
        } else if snapshots {
            self.create_base_subvolume(repo_path, grove_dir, base, seed, base_ref)?;
        } else {
            eprintln!(
                "Creating the base checkout {} at {base_ref} (first use, takes a while)",
                base.display()
            );
            let base_str = base.to_str().ok_or("path is not UTF-8")?;
            let seed = seed.filter(|s| s.join(".git").is_file());
            let created = match seed {
                // Copy the seed base, then let `reset --hard` rewrite only the
                // files that differ. Hold the seed's lock so it does not move
                // while it is copied.
                Some(seed) => lock_base(seed).and_then(|seed_lock| {
                    // Taken before `worktree add`, as for a lane, so no empty
                    // registered worktree waits for it.
                    let heavy = MachineLock::acquire("copy", &tag_of(base))?;
                    self.run(
                        repo_path,
                        &[
                            "worktree",
                            "add",
                            "--detach",
                            "--no-checkout",
                            base_str,
                            base_ref,
                        ],
                    )
                    .map_err(|e| e.to_string())?;
                    let filled = self
                        .fill_from_source_held(seed, base, Some(seed_lock))
                        .map_err(|e| e.to_string());
                    drop(heavy);
                    filled
                }),
                // A full checkout of every tracked file.
                None => MachineLock::acquire("copy", &tag_of(base)).and_then(|_heavy| {
                    self.run(
                        repo_path,
                        &["worktree", "add", "--detach", base_str, base_ref],
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string())
                }),
            };
            if let Err(e) = created {
                let delete_lock = crate::machine_lock::MachineLock::acquire_for_cleanup(
                    &crate::machine_lock::tag_of(base),
                );
                let _ = self.run(repo_path, &["worktree", "remove", "--force", base_str]);
                drop(delete_lock);
                return Err(e);
            }
            // LFS files are full copies after a checkout; share their blocks
            // with the LFS store.
            let heavy = MachineLock::acquire("copy", &tag_of(base))?;
            self.lfs_dedup_or_warn(base);
            drop(heavy);
        }

        let mut dirty = self
            .run_stdout(base, &["status", "--porcelain", "--ignored"])
            .map_err(|e| e.to_string())?;
        // Known disposable ignored files (a Python cache, a beads database
        // that no process has open): grove owns the base, so it removes them,
        // one named path at a time. Falling back to a full checkout for them
        // costs every new lane its snapshot and its warm build. Anything else
        // (unknown ignored files, changed or untracked files) still stops it.
        let matching = if !dirty.is_empty() && dirty.lines().all(|l| l.starts_with("!! ")) {
            // Each ignored path as its pattern matched it, so a cache folder
            // in an untracked folder is named itself, not as its parent.
            self.run_stdout(base, &["status", "--porcelain", "--ignored=matching"])
                .unwrap_or_default()
        } else {
            String::new()
        };
        if let Some(paths) = disposable_only(base, &matching) {
            eprintln!(
                "note: removing disposable ignored files from the base checkout {}: {}",
                base.display(),
                paths
                    .iter()
                    .take(5)
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            for rel in &paths {
                let p = base.join(rel);
                let removed = if p.is_dir() && !p.is_symlink() {
                    std::fs::remove_dir_all(&p)
                } else {
                    std::fs::remove_file(&p)
                };
                if let Err(e) = removed
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(format!("remove {}: {e}", p.display()));
                }
            }
            dirty = self
                .run_stdout(base, &["status", "--porcelain", "--ignored"])
                .map_err(|e| e.to_string())?;
        }
        if !dirty.is_empty() {
            let first: Vec<&str> = dirty.lines().take(5).collect();
            return Err(format!(
                "it has changed, untracked or ignored files ({}); remove it with \
                 `git worktree remove --force {}` and grove recreates it",
                first.join(", "),
                base.display()
            ));
        }
        Ok(Some(PreparedBase {
            path: base.to_path_buf(),
            lock,
        }))
    }
}

/// Folder names that only ever hold caches a tool rebuilds.
const CACHE_DIRS: [&str; 4] = ["__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache"];

/// When every entry of `status` (`git status --porcelain --ignored` output)
/// is an ignored file grove may delete from the base, the relative paths;
/// else `None`. Deletable: a cache folder or `.pyc` file, and files under
/// `.beads/` that no process has open (a `br` run in the base leaves its
/// database there; deleting it under a running `br` would split its data).
fn disposable_only(base: &Path, status: &str) -> Option<Vec<PathBuf>> {
    if status.is_empty() {
        return None;
    }
    let mut paths = Vec::new();
    let mut beads = Vec::new();
    for line in status.lines() {
        let rel = PathBuf::from(line.strip_prefix("!! ")?.trim_end_matches('/'));
        if rel.as_os_str().is_empty() || rel.is_absolute() {
            return None;
        }
        let cache = rel
            .components()
            .any(|c| CACHE_DIRS.iter().any(|d| c.as_os_str() == *d))
            || rel.extension().is_some_and(|e| e == "pyc");
        if cache {
            paths.push(rel);
        } else if rel.starts_with(".beads") && rel.components().count() > 1 {
            beads.push(base.join(&rel));
            paths.push(rel);
        } else {
            return None;
        }
    }
    if !beads.is_empty() {
        match crate::git::build_dirs::processes_using(Path::new("/proc"), &beads) {
            Ok(users) if users.is_empty() => {}
            _ => return None,
        }
    }
    Some(paths)
}

impl ShellBackend {
    /// Create a missing base as a subvolume: a snapshot of the seed base when
    /// that is a subvolume (only the files that differ are rewritten), else a
    /// full checkout into a new, empty subvolume.
    fn create_base_subvolume(
        &self,
        repo_path: &Path,
        grove_dir: &Path,
        base: &Path,
        seed: Option<&Path>,
        base_ref: &str,
    ) -> Result<(), String> {
        use super::btrfs;
        use super::snapshot::{Checkout, staging_dir};
        eprintln!(
            "Creating the base checkout {} at {base_ref} as a btrfs subvolume (first use)",
            base.display()
        );
        let work_dir = grove_dir.parent().ok_or("grove dir has no parent")?;
        let seed = seed.filter(|s| btrfs::is_subvolume(s) && s.join(".git").is_file());
        if let Some(seed) = seed {
            let seed_lock = lock_base(seed)?;
            let probe = self.snapshot_probe(seed, base)?;
            self.worktree_add_snapshot(
                repo_path,
                seed,
                base,
                Checkout::Detach(base_ref),
                &staging_dir(work_dir),
                probe,
                Some(seed_lock),
            )
            .map_err(|e| e.to_string())?;
        } else {
            let base_str = base.to_str().ok_or("path is not UTF-8")?;
            let heavy = MachineLock::acquire("copy", &tag_of(base))?;
            btrfs::create_subvolume(base).map_err(|e| e.to_string())?;
            // git accepts an empty existing directory as the new worktree.
            if let Err(e) = self.run(
                repo_path,
                &["worktree", "add", "--detach", base_str, base_ref],
            ) {
                let _ = btrfs::delete_subvolume(base, &[]);
                let _ = self.run(repo_path, &["worktree", "remove", "--force", base_str]);
                return Err(e.to_string());
            }
            drop(heavy);
        }
        let heavy = MachineLock::acquire("copy", &tag_of(base))?;
        self.lfs_dedup_or_warn(base);
        drop(heavy);
        Ok(())
    }

    /// Replace a clean plain-directory base with a subvolume at the same
    /// commit: a checkout into `<base>.new`, then the old base is removed
    /// (one unlink per tracked file) and the new one moved into place. The
    /// caller holds the base lock.
    fn convert_base_to_subvolume(&self, repo_path: &Path, base: &Path) -> Result<(), String> {
        use super::btrfs;
        if !base.join(".git").is_file() {
            return Err("it exists but is not a git worktree; remove it to recreate".into());
        }
        let mut dirty = self
            .run_stdout(base, &["status", "--porcelain", "--ignored"])
            .map_err(|e| e.to_string())?;
        // Ignored files only (a Python cache, a beads database): grove owns
        // the base, so it removes them. Falling back to a full checkout for
        // them costs every new lane its snapshot and its warm build.
        // Changed or untracked files may be someone's work: those still stop.
        if !dirty.is_empty() && dirty.lines().all(|l| l.starts_with("!! ")) {
            let names: Vec<&str> = dirty.lines().map(|l| &l[3..]).take(5).collect();
            eprintln!(
                "note: removing ignored files from the base checkout {}: {}",
                base.display(),
                names.join(", ")
            );
            self.run(base, &["clean", "-fdqX"])
                .map_err(|e| e.to_string())?;
            dirty = self
                .run_stdout(base, &["status", "--porcelain", "--ignored"])
                .map_err(|e| e.to_string())?;
        }
        if !dirty.is_empty() {
            return Err(format!(
                "it is not clean, so it was not converted to a subvolume; remove it with \
                 `git worktree remove --force {}` and grove recreates it",
                base.display()
            ));
        }
        let head = self
            .run_stdout(base, &["rev-parse", "--verify", "HEAD^{commit}"])
            .map_err(|e| e.to_string())?;
        let name = base.file_name().ok_or("base path has no name")?;
        let new = base.with_file_name(format!("{}.new", name.to_string_lossy()));
        let (base_str, new_str) = (
            base.to_str().ok_or("path is not UTF-8")?,
            new.to_str().ok_or("path is not UTF-8")?,
        );
        eprintln!(
            "Converting the base checkout {} to a btrfs subvolume (once, takes a while)",
            base.display()
        );
        let heavy = MachineLock::acquire("copy", &tag_of(base))?;
        // A leftover from a run that died: its registration, then its tree.
        if new.exists() {
            let _ = self.run(
                repo_path,
                &["worktree", "remove", "--force", "--force", new_str],
            );
            if btrfs::is_subvolume(&new) {
                btrfs::delete_subvolume(&new, &[]).map_err(|e| e.to_string())?;
            }
        }
        btrfs::create_subvolume(&new).map_err(|e| e.to_string())?;
        let filled = self
            .run(repo_path, &["worktree", "add", "--detach", new_str, &head])
            .map_err(|e| e.to_string());
        if let Err(e) = filled {
            let _ = btrfs::delete_subvolume(&new, &[]);
            let _ = self.run(repo_path, &["worktree", "remove", "--force", new_str]);
            return Err(e);
        }
        self.lfs_dedup_or_warn(&new);
        self.run(repo_path, &["worktree", "remove", "--force", base_str])
            .map_err(|e| e.to_string())?;
        self.run(repo_path, &["worktree", "move", new_str, base_str])
            .map_err(|e| format!("{e}; the new base is at {}", new.display()))?;
        drop(heavy);
        Ok(())
    }
}

/// Take the lock file of a base checkout, `<base>.lock` next to it, waiting
/// when another grove command holds it.
fn lock_base(base: &Path) -> Result<File, String> {
    let name = base.file_name().ok_or("base path has no name")?;
    let lock_path = base.with_file_name(format!("{}.lock", name.to_string_lossy()));
    let lock = File::create(lock_path).map_err(|e| e.to_string())?;
    if lock.try_lock().is_err() {
        eprintln!(
            "Waiting for another grove command to finish with the base checkout {}...",
            base.display()
        );
        lock.lock().map_err(|e| e.to_string())?;
    }
    Ok(lock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disposable_only_accepts_caches_and_closed_beads_files() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        assert_eq!(disposable_only(base, ""), None);
        assert_eq!(
            disposable_only(base, "!! a/__pycache__/\n!! b/x.pyc"),
            Some(vec![
                PathBuf::from("a/__pycache__"),
                PathBuf::from("b/x.pyc")
            ])
        );
        std::fs::create_dir_all(base.join(".beads")).unwrap();
        std::fs::write(base.join(".beads/beads.db"), "x").unwrap();
        assert_eq!(
            disposable_only(base, "!! .beads/beads.db"),
            Some(vec![PathBuf::from(".beads/beads.db")])
        );
        // An open database is left alone.
        let _open = std::fs::File::open(base.join(".beads/beads.db")).unwrap();
        assert_eq!(disposable_only(base, "!! .beads/beads.db"), None);
        // Unknown ignored files, untracked or changed files: never.
        assert_eq!(disposable_only(base, "!! local.env"), None);
        assert_eq!(
            disposable_only(base, "!! a/__pycache__/\n?? notes.txt"),
            None
        );
        assert_eq!(disposable_only(base, "M a.txt"), None);
    }
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A work_dir with a main checkout at `master/`, two commits on `main`,
    /// placed under target/ so reflinks work where the build dir supports them.
    fn fixture() -> Option<(tempfile::TempDir, PathBuf, PathBuf)> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("base-tests");
        std::fs::create_dir_all(&root).ok()?;
        let tmp = tempfile::tempdir_in(&root).ok()?;
        let work_dir = tmp.path().to_path_buf();
        let main = work_dir.join("master");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        git(&main, &["config", "user.email", "t@example.com"]);
        git(&main, &["config", "user.name", "t"]);
        std::fs::write(main.join(".gitignore"), "*.db\n__pycache__/\n").unwrap();
        std::fs::write(main.join("a.txt"), "one\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "one"]);
        // Ignored and untracked files in the main checkout must never reach
        // a new worktree.
        std::fs::write(main.join("local.db"), "secret\n").unwrap();
        std::fs::write(main.join("scratch.txt"), "x\n").unwrap();
        Some((tmp, work_dir, main))
    }

    #[test]
    fn base_is_created_moved_and_kept_clean() {
        let Some((_tmp, work_dir, main)) = fixture() else {
            return;
        };
        let backend = ShellBackend::new();
        let scratch = work_dir.join(".scratch");
        let Some(prepared) = backend.prepare_base(&main, &work_dir, &scratch, "main") else {
            eprintln!("skipping: base not usable here (no reflink support?)");
            return;
        };
        assert_eq!(prepared.path, base_path(&work_dir));
        assert!(!prepared.path.join("local.db").exists());
        assert!(!prepared.path.join("scratch.txt").exists());
        drop(prepared);

        // A new upstream commit moves the base on the next use.
        std::fs::write(main.join("a.txt"), "two\n").unwrap();
        git(&main, &["commit", "-q", "-am", "two"]);
        let prepared = backend
            .prepare_base(&main, &work_dir, &scratch, "main")
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(prepared.path.join("a.txt")).unwrap(),
            "two\n"
        );
        assert_eq!(
            git(&prepared.path, &["rev-parse", "HEAD"]),
            git(&main, &["rev-parse", "main"])
        );

        // A copy from the base is clean and has none of master's local files.
        let target = scratch.join("lane");
        let base = prepared.path.clone();
        let used = backend
            .worktree_add_reflinked_locked(
                &main,
                &base,
                &target,
                "lane",
                Some("main"),
                Some(prepared.lock),
            )
            .unwrap();
        assert!(used);
        assert_eq!(git(&target, &["status", "--porcelain", "--ignored"]), "");
        assert!(!target.join("local.db").exists());

        // A Python cache in the base is removed and the base is used.
        std::fs::create_dir_all(base.join("tools/__pycache__")).unwrap();
        std::fs::write(base.join("tools/__pycache__/t.pyc"), "x").unwrap();
        let prepared = backend
            .prepare_base(&main, &work_dir, &scratch, "main")
            .expect("a Python cache must not stop the base");
        assert!(!base.join("tools/__pycache__").exists());
        drop(prepared);

        // Any other ignored file stops it, and is kept.
        std::fs::write(base.join("junk.db"), "x\n").unwrap();
        assert!(
            backend
                .prepare_base(&main, &work_dir, &scratch, "main")
                .is_none()
        );
        assert!(base.join("junk.db").exists());
        std::fs::remove_file(base.join("junk.db")).unwrap();

        // An untracked file makes it unusable until removed, and is kept.
        std::fs::write(base.join("notes.txt"), "x\n").unwrap();
        assert!(
            backend
                .prepare_base(&main, &work_dir, &scratch, "main")
                .is_none()
        );
        assert!(base.join("notes.txt").exists());
    }

    #[test]
    fn concurrent_prepares_serialize_on_the_lock() {
        let Some((_tmp, work_dir, main)) = fixture() else {
            return;
        };
        let scratch = work_dir.join(".scratch");
        if ShellBackend::new()
            .prepare_base(&main, &work_dir, &scratch, "main")
            .is_none()
        {
            return;
        }
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let (work_dir, main, scratch) = (work_dir.clone(), main.clone(), scratch.clone());
                std::thread::spawn(move || {
                    let backend = ShellBackend::new();
                    let prepared = backend
                        .prepare_base(&main, &work_dir, &scratch, "main")
                        .expect("base usable");
                    let target = scratch.join(format!("lane-{i}"));
                    backend
                        .worktree_add_reflinked_locked(
                            &main,
                            &prepared.path.clone(),
                            &target,
                            &format!("lane-{i}"),
                            Some("main"),
                            Some(prepared.lock),
                        )
                        .unwrap();
                    git(&target, &["status", "--porcelain"])
                })
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), "");
        }
    }

    /// The copy lock is taken before `git worktree add`, so a lane waiting
    /// for it is not yet a registered, empty worktree that gc could see.
    #[test]
    fn lane_is_not_registered_while_waiting_for_the_copy_lock() {
        let Some((_tmp, work_dir, main)) = fixture() else {
            return;
        };
        let scratch = work_dir.join(".scratch");
        let Some(prepared) = ShellBackend::new().prepare_base(&main, &work_dir, &scratch, "main")
        else {
            return;
        };
        let base = prepared.path.clone();
        drop(prepared);

        let held = MachineLock::acquire("copy", "other").unwrap();
        let target = scratch.join("waiting");
        let worker = {
            let (main, base, target) = (main.clone(), base.clone(), target.clone());
            std::thread::spawn(move || {
                ShellBackend::new()
                    .worktree_add_reflinked(&main, &base, &target, "waiting", Some("main"))
                    .unwrap()
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        let listed = git(&main, &["worktree", "list", "--porcelain"]);
        assert!(
            !listed.contains(target.to_str().unwrap()),
            "the lane must not be registered before the copy lock is held: {listed}"
        );
        drop(held);
        assert!(worker.join().unwrap(), "the reflink copy should run");
        assert_eq!(git(&target, &["status", "--porcelain", "--ignored"]), "");
    }

    /// A target directory that is its own btrfs subvolume has another
    /// st_dev but the same filesystem, so the base is still used.
    #[test]
    fn base_is_used_for_a_target_dir_on_another_subvolume() {
        let Some(tmp) = crate::git::btrfs::tests::btrfs_scratch() else {
            return;
        };
        let work_dir = tmp.path().to_path_buf();
        let main = work_dir.join("master");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        git(
            &main,
            &[
                "-c",
                "user.email=t@e",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "one",
            ],
        );
        let scratch = work_dir.join(".scratch");
        crate::git::btrfs::create_subvolume(&scratch).unwrap();
        use std::os::unix::fs::MetadataExt;
        assert_ne!(
            std::fs::metadata(&scratch).unwrap().dev(),
            std::fs::metadata(&work_dir).unwrap().dev()
        );
        let prepared = ShellBackend::new().prepare_base(&main, &work_dir, &scratch, "main");
        assert!(
            prepared.is_some(),
            "the base must be usable across subvolumes"
        );
        drop(prepared);
        git(
            &main,
            &[
                "worktree",
                "remove",
                "--force",
                base_path(&work_dir).to_str().unwrap(),
            ],
        );
        crate::git::btrfs::delete_subvolume(&scratch, &[]).unwrap();
    }

    /// With snapshots on, a plain base is converted to a subvolume, a new
    /// stable base is a snapshot of it, and both stay clean.
    #[test]
    fn bases_become_subvolumes_when_snapshots_are_on() {
        use crate::git::btrfs;
        use crate::git::snapshot::FORCE_ENABLED;
        let Some(tmp) = btrfs::tests::btrfs_scratch() else {
            return;
        };
        let work_dir = tmp.path().to_path_buf();
        let main = work_dir.join("master");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        std::fs::write(main.join("a.txt"), "one\n").unwrap();
        git(&main, &["add", "."]);
        git(
            &main,
            &[
                "-c",
                "user.email=t@e",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "-m",
                "one",
            ],
        );
        git(&main, &["branch", "up/stable/1.0"]);
        let scratch = work_dir.join(".scratch");
        let backend = ShellBackend::new();

        FORCE_ENABLED.with(|f| f.set(Some(false)));
        drop(
            backend
                .prepare_base(&main, &work_dir, &scratch, "main")
                .unwrap(),
        );
        let base = base_path(&work_dir);
        assert!(!btrfs::is_subvolume(&base));

        FORCE_ENABLED.with(|f| f.set(Some(true)));
        drop(
            backend
                .prepare_base(&main, &work_dir, &scratch, "main")
                .unwrap(),
        );
        assert!(btrfs::is_subvolume(&base), "converted");
        assert_eq!(git(&base, &["status", "--porcelain", "--ignored"]), "");
        assert!(!work_dir.join(".grove/base.new").exists());

        let stable = backend
            .prepare_stable_base(&main, &work_dir, &scratch, "up", "1.0")
            .unwrap();
        assert!(btrfs::is_subvolume(&stable.path));
        assert_eq!(
            btrfs::subvol_info(&stable.path).unwrap().parent_uuid,
            btrfs::subvol_info(&base).unwrap().uuid,
            "the stable base is a snapshot of the default base"
        );
        assert_eq!(
            git(&stable.path, &["status", "--porcelain", "--ignored"]),
            ""
        );
        drop(stable);

        // A base made fresh with snapshots on is a subvolume too.
        git(
            &main,
            &["worktree", "remove", "--force", base.to_str().unwrap()],
        );
        drop(
            backend
                .prepare_base(&main, &work_dir, &scratch, "main")
                .unwrap(),
        );
        assert!(btrfs::is_subvolume(&base));
        FORCE_ENABLED.with(|f| f.set(None));
    }

    #[test]
    fn base_path_check() {
        let wd = Path::new("/w");
        assert!(is_base_path(wd, Path::new("/w/.grove/base")));
        assert!(!is_base_path(wd, Path::new("/w/base")));
        assert!(!is_base_path(wd, Path::new("/w/.grove/basement")));
        assert!(is_base_path(wd, Path::new("/w/.grove/base-stable-26.1")));
        assert!(is_base_path(
            wd,
            Path::new("/w/.grove/base-stable-26.1/src")
        ));
        assert!(!is_base_path(wd, Path::new("/w/.scratch/base-stable-26.1")));
    }

    #[test]
    fn stable_version_parses_refs() {
        assert_eq!(stable_version("if", "if/stable/26.1"), Some("26.1"));
        assert_eq!(stable_version("if", "stable/26.2"), Some("26.2"));
        assert_eq!(stable_version("if", "if/master"), None);
        assert_eq!(stable_version("if", "my/stable/26.1-fix"), None);
        assert_eq!(stable_version("if", "if/stable/"), None);
    }

    #[test]
    fn stable_bases_env_values() {
        assert!(!stable_bases_disabled(None));
        assert!(!stable_bases_disabled(Some("1")));
        assert!(!stable_bases_disabled(Some("")));
        for off in ["0", "off", "OFF", "never", "false", "False"] {
            assert!(stable_bases_disabled(Some(off)), "{off}");
        }
    }

    #[test]
    fn stable_base_path_is_per_version() {
        let wd = Path::new("/w");
        assert_eq!(
            stable_base_path(wd, "26.1"),
            PathBuf::from("/w/.grove/base-stable-26.1")
        );
        assert_ne!(stable_base_path(wd, "26.1"), base_path(wd));
    }
}
