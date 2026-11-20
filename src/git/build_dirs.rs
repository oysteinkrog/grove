//! Build folders as nested btrfs subvolumes.
//!
//! A lane snapshot holds everything in the lane's own subvolume. Busy lanes
//! rebuild every hour, so each hourly snap pinned that hour's build output:
//! on 2026-11-19 that filled /home, and 11 old snaps of one lane held 31 GiB.
//! A nested subvolume is not part of its parent's snapshot (btrfs leaves an
//! empty placeholder), so build folders listed in the repo's
//! `build_subvolumes` config are kept as nested subvolumes in snapshot lanes.
//!
//! This module has the shared steps: what state a build folder is in, making
//! it an empty subvolume, moving an old build folder into the lane's
//! `.grove-trash` for `lane-trash-purge`, the per-lane lock, and the checks
//! that no process and no jobd job uses a lane.

use std::fs::File;
use std::path::{Path, PathBuf};

use super::btrfs;
use crate::config::repo::TRASH_DIR;

/// What is at a build folder's path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirState {
    Missing,
    /// A subvolume root: what it should be.
    Subvolume,
    /// A plain empty directory (a snapshot's placeholder looks like this).
    EmptyDir,
    /// A plain directory with something in it.
    Full,
    /// A file, a symlink, or something unreadable.
    Other,
}

pub fn state(path: &Path) -> DirState {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return DirState::Missing;
    };
    if !meta.is_dir() {
        return DirState::Other;
    }
    if btrfs::is_subvolume(path) {
        return DirState::Subvolume;
    }
    match std::fs::read_dir(path) {
        Ok(mut d) => {
            if d.next().is_none() {
                DirState::EmptyDir
            } else {
                DirState::Full
            }
        }
        Err(_) => DirState::Other,
    }
}

/// Make `lane/rel` an empty subvolume when it is missing or an empty plain
/// directory. Returns true when it made one. A full folder or anything else
/// is an error; a subvolume is left alone.
pub fn make_empty_subvolume(lane: &Path, rel: &Path) -> Result<bool, String> {
    let path = lane.join(rel);
    no_symlinked_parents(lane, rel)?;
    match state(&path) {
        DirState::Subvolume => Ok(false),
        DirState::Missing => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir -p {}: {e}", parent.display()))?;
            }
            btrfs::create_subvolume(&path).map_err(|e| e.to_string())?;
            Ok(true)
        }
        DirState::EmptyDir => {
            std::fs::remove_dir(&path).map_err(|e| format!("rmdir {}: {e}", path.display()))?;
            btrfs::create_subvolume(&path).map_err(|e| e.to_string())?;
            Ok(true)
        }
        DirState::Full => Err(format!("{} is a plain folder with files", path.display())),
        DirState::Other => Err(format!("{} is not a folder", path.display())),
    }
}

/// Refuse when a directory on the way to `lane/rel` is a symlink, which
/// could lead outside the lane.
pub fn no_symlinked_parents(lane: &Path, rel: &Path) -> Result<(), String> {
    let mut at = lane.to_path_buf();
    let parts: Vec<_> = rel.components().collect();
    for part in &parts[..parts.len().saturating_sub(1)] {
        at.push(part);
        if std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!("{} is a symlink", at.display()));
        }
    }
    Ok(())
}

/// The lane's trash folder, made when missing, with a `.gitignore` of `*`
/// so git never lists what is in it.
pub fn trash_dir(lane: &Path) -> Result<PathBuf, String> {
    let dir = lane.join(TRASH_DIR);
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(format!("{} is not a plain folder", dir.display())),
        Err(_) => {
            std::fs::create_dir(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        }
    }
    let ignore = dir.join(".gitignore");
    if std::fs::symlink_metadata(&ignore).is_err() {
        std::fs::write(&ignore, "*\n").map_err(|e| format!("write {}: {e}", ignore.display()))?;
    }
    Ok(dir)
}

/// Move the plain build folder `lane/rel` into the lane's trash folder, as
/// `<rel with / as _>.<stamp>`. A rename inside one subvolume: instant, no
/// file is touched. Returns where it went.
pub fn move_to_trash(lane: &Path, rel: &Path, stamp: &str) -> Result<PathBuf, String> {
    no_symlinked_parents(lane, rel)?;
    let trash = trash_dir(lane)?;
    let flat = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("_");
    rename_noreplace(&lane.join(rel), &trash.join(format!("{flat}.{stamp}")))
}

/// Rename `from` to `to`, never replacing an existing entry: a counter is
/// added to the name until it is free. Returns the new path.
pub fn rename_noreplace(from: &Path, to: &Path) -> Result<PathBuf, String> {
    use std::os::unix::ffi::OsStrExt;
    for n in 0..1000 {
        let candidate = if n == 0 {
            to.to_path_buf()
        } else {
            let mut name = to.as_os_str().to_os_string();
            name.push(format!(".{n}"));
            PathBuf::from(name)
        };
        let a = std::ffi::CString::new(from.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let b =
            std::ffi::CString::new(candidate.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let rc = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                a.as_ptr(),
                libc::AT_FDCWD,
                b.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(candidate);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EEXIST) {
            return Err(format!(
                "rename {} to {}: {err}",
                from.display(),
                candidate.display()
            ));
        }
    }
    Err(format!("no free name for {}", to.display()))
}

/// The command that deletes a lane's trash folder slowly.
pub fn purge_hint(lane: &Path) -> String {
    format!(
        "LANE_TRASH_DIR={} lane-trash-purge --once",
        lane.join(TRASH_DIR).display()
    )
}

/// Take the lane lock of `tag` without waiting: `None` when another grove
/// command holds it. `grove convert-build-dirs` holds it for the whole
/// conversion, and `grove snap` while it makes missing build subvolumes.
pub fn try_lane_lock(work_dir: &Path, tag: &str) -> std::io::Result<Option<File>> {
    let dir = work_dir.join(".grove").join("lane-locks");
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{tag}.lock")))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Set up the build folders of a new snapshot lane, before it is
/// registered. Returns one line per thing worth telling the user.
///
/// - With `warm_from` (a source lane), a build folder the source has as a
///   subvolume becomes a writable snapshot of it: the fork keeps the
///   source's build output at almost no cost.
/// - Otherwise each build folder becomes an empty subvolume.
/// - A plain folder with files (a `--copy-source` of a lane that was never
///   converted) is kept as it is when `warm_from` is set, so the build stays
///   warm (hourly snaps skip the lane until it is converted), and is moved to
///   the lane's trash folder otherwise.
///
/// Problems are notes, not errors: the lane works either way, and the next
/// `grove snap` says what is still wrong.
pub fn prepare_new_lane(lane: &Path, rels: &[PathBuf], warm_from: Option<&Path>) -> Vec<String> {
    let mut notes = Vec::new();
    let stamp = stamp_now();
    let mut trashed = false;
    for rel in rels {
        let path = lane.join(rel);
        if let Some(src) = warm_from {
            let from = src.join(rel);
            if btrfs::is_subvolume(&from) {
                match warm_copy(&from, lane, rel) {
                    Ok(true) => {
                        notes.push(format!(
                            "build folder {}: snapshot of {}",
                            rel.display(),
                            from.display()
                        ));
                        continue;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        notes.push(format!("build folder {}: no warm copy: {e}", rel.display()))
                    }
                }
            } else if state(&path) != DirState::Full {
                notes.push(format!(
                    "build folder {}: {} is not a subvolume, so it starts empty",
                    rel.display(),
                    from.display()
                ));
            }
        }
        let result = match state(&path) {
            DirState::Full if warm_from.is_some() => {
                notes.push(format!(
                    "build folder {} is a plain folder copied from the source; hourly snaps \
                     skip this lane until `grove convert-build-dirs` runs on it",
                    rel.display()
                ));
                continue;
            }
            DirState::Full => move_to_trash(lane, rel, &stamp).and_then(|to| {
                trashed = true;
                notes.push(format!(
                    "build folder {}: the copied build output moved to {}",
                    rel.display(),
                    to.display()
                ));
                make_empty_subvolume(lane, rel)
            }),
            DirState::Other => {
                notes.push(format!(
                    "build folder {} is not a folder; left alone",
                    rel.display()
                ));
                continue;
            }
            _ => make_empty_subvolume(lane, rel),
        };
        if let Err(e) = result {
            notes.push(format!("build folder {}: {e}", rel.display()));
        }
    }
    if trashed {
        notes.push(format!(
            "delete the old build output slowly with: {}",
            purge_hint(lane)
        ));
    }
    notes
}

/// Snapshot the source lane's build subvolumes into a private folder under
/// `staging`, before the lane itself is snapshotted. Taking the build output
/// first means it is never newer than the source files the fork gets: a
/// build that runs in the source between the two snapshots can only make
/// the fork's output look stale (a rebuild), never fresh for old sources.
/// Returns the folder, laid out like a lane (`<dir>/<rel>`), for
/// [`prepare_new_lane`]'s `warm_from`; remove it with [`drop_warm_stash`].
pub fn stash_warm(source: &Path, rels: &[PathBuf], staging: &Path) -> Result<PathBuf, String> {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    sweep_warm_stashes(staging, rels);
    std::fs::create_dir_all(staging).map_err(|e| format!("mkdir {}: {e}", staging.display()))?;
    // create_dir, not create_dir_all: never share a folder. A name left by
    // a dead run whose pid came back is skipped.
    let mut tries = 0;
    let dir = loop {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = staging.join(format!("warm-{}-{n}", std::process::id()));
        tries += 1;
        match std::fs::create_dir(&dir) {
            Ok(()) => break dir,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < 1000 => continue,
            Err(e) => return Err(format!("mkdir {}: {e}", dir.display())),
        }
    };
    // A build running in the source can leave its output half written or
    // newer than the sources the fork gets. Builds here run through jobd, so
    // the queue is read before and after the snapshots: a job queued or
    // running in the source lane at either read, or a queue grove cannot
    // read, means the fork starts cold.
    if let Err(e) = no_jobs_in(source) {
        drop_warm_stash(&dir, rels);
        return Err(e);
    }
    for rel in rels {
        let from = source.join(rel);
        if !btrfs::is_subvolume(&from) {
            continue;
        }
        let to = dir.join(rel);
        let made = to
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .map_err(|e| e.to_string())
            .and_then(|_| btrfs::snapshot(&from, &to, false).map_err(|e| e.to_string()));
        if let Err(e) = made {
            drop_warm_stash(&dir, rels);
            return Err(format!("snapshot {}: {e}", from.display()));
        }
    }
    if let Err(e) = no_jobs_in(source) {
        drop_warm_stash(&dir, rels);
        return Err(e);
    }
    Ok(dir)
}

/// `Ok` when jobd has no job queued or running in `lane`; an error that
/// says why the fork starts cold otherwise, or when the queue is unreadable.
fn no_jobs_in(lane: &Path) -> Result<(), String> {
    let jobs = read_job_queue()
        .and_then(|q| jobs_in_lane(&q, lane))
        .map_err(|e| format!("could not check the job queue ({e}); the fork starts cold"))?;
    if jobs.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "a build job is queued or running in the source ({}); the fork starts cold",
            jobs.into_iter().take(3).collect::<Vec<_>>().join(", ")
        ))
    }
}

/// Delete a folder made by [`stash_warm`]: its snapshots, then the folder.
pub fn drop_warm_stash(dir: &Path, rels: &[PathBuf]) {
    for rel in rels {
        let p = dir.join(rel);
        if btrfs::is_subvolume(&p)
            && let Err(e) = btrfs::delete_subvolume(&p, &[])
        {
            eprintln!("warning: could not delete {}: {e}", p.display());
        }
    }
    if let Err(e) = std::fs::remove_dir_all(dir) {
        eprintln!("warning: could not remove {}: {e}", dir.display());
    }
}

/// Stashes left by grove runs that died.
fn sweep_warm_stashes(staging: &Path, rels: &[PathBuf]) {
    let Ok(entries) = std::fs::read_dir(staging) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(pid) = name
            .strip_prefix("warm-")
            .and_then(|p| p.split('-').next())
            .and_then(|p| p.parse::<u32>().ok())
        else {
            continue;
        };
        if !Path::new(&format!("/proc/{pid}")).exists() {
            drop_warm_stash(&entry.path(), rels);
        }
    }
}

/// Replace a missing or empty `lane/rel` with a writable snapshot of the
/// subvolume `from`. `Ok(false)` when `lane/rel` holds something.
fn warm_copy(from: &Path, lane: &Path, rel: &Path) -> Result<bool, String> {
    let path = lane.join(rel);
    no_symlinked_parents(lane, rel)?;
    match state(&path) {
        DirState::Missing => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        DirState::EmptyDir => {
            std::fs::remove_dir(&path).map_err(|e| format!("rmdir {}: {e}", path.display()))?;
        }
        _ => return Ok(false),
    }
    btrfs::snapshot(from, &path, false).map_err(|e| e.to_string())?;
    Ok(true)
}

/// The current UTC time as grove names snaps: `20261119T181500Z`.
pub fn stamp_now() -> String {
    use time::macros::format_description;
    time::OffsetDateTime::now_utc()
        .format(format_description!(
            "[year][month][day]T[hour][minute][second]Z"
        ))
        .unwrap_or_else(|_| "now".into())
}

/// Processes that use something under one of `paths`: their working
/// directory, root, executable, an open file or a mapped file. Each entry is
/// `pid (name): what`. `proc` is `/proc` except in tests. An error when
/// `proc` cannot be read: no answer is not a "nobody".
pub fn processes_using(proc: &Path, paths: &[PathBuf]) -> Result<Vec<String>, String> {
    let inside = |p: &Path| paths.iter().any(|root| p.starts_with(root));
    let mut found = Vec::new();
    let entries =
        std::fs::read_dir(proc).map_err(|e| format!("could not read {}: {e}", proc.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let dir = entry.path();
        let comm = std::fs::read_to_string(dir.join("comm"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let mut hit = |what: String| found.push(format!("{pid} ({comm}): {what}"));
        for link in ["cwd", "root", "exe"] {
            if let Ok(target) = std::fs::read_link(dir.join(link))
                && inside(&target)
            {
                hit(format!("{link} {}", target.display()));
            }
        }
        if let Ok(fds) = std::fs::read_dir(dir.join("fd")) {
            for fd in fds.flatten() {
                if let Ok(target) = std::fs::read_link(fd.path())
                    && inside(&target)
                {
                    hit(format!("open {}", target.display()));
                    break;
                }
            }
        }
        if let Ok(maps) = std::fs::read_to_string(dir.join("maps"))
            && let Some(file) = maps
                .lines()
                .filter_map(maps_path)
                .find(|f| f.starts_with('/') && inside(Path::new(f)))
        {
            hit(format!("mapped {file}"));
        }
    }
    Ok(found)
}

/// The path field of a `/proc/<pid>/maps` line: everything after the fifth
/// field, so a path with spaces stays whole. `None` for anonymous maps.
fn maps_path(line: &str) -> Option<&str> {
    let mut rest = line;
    for _ in 0..5 {
        rest = rest.trim_start().split_once(char::is_whitespace)?.1;
    }
    let path = rest.trim();
    (!path.is_empty()).then_some(path)
}

/// The jobd jobs, waiting or running, whose working directory is inside
/// `lane`, from the JSON `job queue` prints. Each entry is `id (state)`.
pub fn jobs_in_lane(queue_json: &str, lane: &Path) -> Result<Vec<String>, String> {
    let value: serde_json::Value = serde_json::from_str(queue_json)
        .map_err(|e| format!("could not parse the job queue: {e}"))?;
    let jobs = value
        .get("jobs")
        .and_then(|j| j.as_array())
        .ok_or("the job queue has no jobs list")?;
    Ok(jobs
        .iter()
        .filter(|j| {
            j.get("cwd")
                .and_then(|c| c.as_str())
                .is_some_and(|c| Path::new(c).starts_with(lane))
        })
        .map(|j| {
            format!(
                "{} ({})",
                j.get("id").and_then(|v| v.as_str()).unwrap_or("?"),
                j.get("state").and_then(|v| v.as_str()).unwrap_or("?")
            )
        })
        .collect())
}

/// Run `job queue` (or `GROVE_JOB_QUEUE_CMD`, split on spaces) and return
/// what it prints.
pub fn read_job_queue() -> Result<String, String> {
    let cmd = std::env::var("GROVE_JOB_QUEUE_CMD").unwrap_or_else(|_| "job queue".into());
    let mut parts = cmd.split_whitespace();
    let prog = parts.next().ok_or("GROVE_JOB_QUEUE_CMD is empty")?;
    let out = std::process::Command::new(prog)
        .args(parts)
        .output()
        .map_err(|e| format!("could not run `{cmd}`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`{cmd}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests;
