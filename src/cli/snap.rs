//! `grove snap`: hourly read-only snapshots of lanes that are subvolumes.
//!
//! Snapper's hourly snapshots of `@home` do not include nested subvolumes,
//! so a lane that is a subvolume drops out of the only undo net for
//! uncommitted work. `grove snap`, run from a timer, puts it back:
//!
//! - a read-only snapshot of each registered lane that is a subvolume and
//!   changed since its last snap (the subvolume's `ctransid` moved; a git
//!   status would miss ignored files and nested trees),
//! - kept at `<work_dir>/.grove/snaps/<tag>/<UTC time>`,
//! - pruned to the newest snap per hour for 6 hours and per day for 3 days
//!   (`snap.keep_hourly` and `snap.keep_daily` in `.grove/config.json`), and
//!   always the newest one of a lane that is still registered.
//!
//! Build output stays out of the snaps: the folders named in the repo's
//! `build_subvolumes` config are nested subvolumes (see
//! [`crate::git::build_dirs`]). A run makes a missing or empty one a
//! subvolume, under the lane lock. A lane where one is still a plain folder
//! with files is snapped the old way, build output included, with a warning
//! that it needs `grove convert-build-dirs`.
//!
//! Free data space ("Free (estimated)" in `btrfs filesystem usage`) guards
//! the disk. Below `snap.pause_below_gib` (120) lanes whose snap would hold
//! build output are not snapped; converted lanes still are. Below
//! `snap.stop_below_gib` (20) nothing is snapped.
//! Below `snap.thin_below_gib` (80) old snaps are deleted in small batches,
//! snaps that hold build output first, then the oldest, never the newest of
//! a registered lane; free space is read again after each batch, and the
//! thinning stops once it is back above the line. Snaps past the hourly and
//! daily schedule are deleted on the same pace, at most
//! `snap.thin_batch` times `snap.thin_max_batches` per run.
//!
//! When a lane is no longer in the registry, its snaps are kept on that
//! schedule (newest included) for a grace period, so a `grove done` by
//! mistake can still be undone with `grove snap restore`. The first run that
//! finds the lane gone writes the time to `<tag>/.gone-since`; once the grace
//! period (`GROVE_SNAP_ORPHAN_GRACE_HOURS`, default 24) has passed since then,
//! all of the lane's snaps are deleted. A run that cannot read the registry
//! deletes nothing.
//!
//! A snap does not hold nested subvolumes (a lane's own `.scratch`): btrfs
//! leaves an empty placeholder for them.
//!
//! `grove done` leaves a lane's snaps alone; they go after the grace period.
//! The index, HEAD and config of a lane live in the main repo's `.git`,
//! which snapper still covers.

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;

use crate::config::repo::SnapConfig;
use crate::git::btrfs;
use crate::git::build_dirs::{self, DirState};
use crate::repo::RepoContext;

const NAME_FORMAT: &[FormatItem<'static>] =
    format_description!("[year][month][day]T[hour][minute][second]Z");

/// How many hourly and daily snaps to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    pub hourly: u32,
    pub daily: u32,
}

impl From<&SnapConfig> for Retention {
    fn from(cfg: &SnapConfig) -> Self {
        Self {
            hourly: cfg.keep_hourly(),
            daily: cfg.keep_daily(),
        }
    }
}

/// Environment variable with the grace period, in hours, before the snaps
/// of a lane that left the registry are deleted.
pub const ORPHAN_GRACE_ENV: &str = "GROVE_SNAP_ORPHAN_GRACE_HOURS";
const DEFAULT_ORPHAN_GRACE_HOURS: i64 = 24;

/// File in a lane's snaps dir with the time a run first found the lane gone.
use crate::registry::SNAP_GONE_MARKER as GONE_MARKER;

fn orphan_grace() -> time::Duration {
    parse_grace(std::env::var(ORPHAN_GRACE_ENV).ok().as_deref())
}

fn parse_grace(value: Option<&str>) -> time::Duration {
    let hours = value
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|h| *h >= 0)
        .unwrap_or(DEFAULT_ORPHAN_GRACE_HOURS);
    time::Duration::hours(hours)
}

/// Where the snaps of `tag` live.
pub fn snaps_dir(work_dir: &Path, tag: &str) -> PathBuf {
    work_dir.join(".grove").join("snaps").join(tag)
}

/// One snap on disk.
#[derive(Debug, Clone)]
pub struct Snap {
    pub path: PathBuf,
    pub time: OffsetDateTime,
}

/// The snaps of `tag`, oldest first. Entries whose name is not a snap time
/// are skipped.
pub fn list_snaps(work_dir: &Path, tag: &str) -> Vec<Snap> {
    let mut snaps: Vec<Snap> = std::fs::read_dir(snaps_dir(work_dir, tag))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let time = time::PrimitiveDateTime::parse(&name, NAME_FORMAT)
                .ok()?
                .assume_utc();
            Some(Snap {
                path: e.path(),
                time,
            })
        })
        .collect();
    snaps.sort_by_key(|s| s.time);
    snaps
}

/// Which of `times` (oldest first) to keep at `now`: the newest per hour for
/// the last `ret.hourly` hours, the newest per day for the last `ret.daily`
/// days, and the newest overall when `keep_newest`.
pub fn retained(
    times: &[OffsetDateTime],
    now: OffsetDateTime,
    keep_newest: bool,
    ret: Retention,
) -> Vec<bool> {
    let mut keep = vec![false; times.len()];
    let mut seen_hours = std::collections::HashSet::new();
    let mut seen_days = std::collections::HashSet::new();
    for (i, t) in times.iter().enumerate().rev() {
        let age = now - *t;
        let hour = t.unix_timestamp().div_euclid(3600);
        let day = t.unix_timestamp().div_euclid(86_400);
        if age < time::Duration::hours(ret.hourly.into()) && seen_hours.insert(hour) {
            keep[i] = true;
        }
        if age < time::Duration::days(ret.daily.into()) && seen_days.insert(day) {
            keep[i] = true;
        }
    }
    if keep_newest && let Some(last) = keep.last_mut() {
        *last = true;
    }
    keep
}

/// Spreads deletes out: `batch` at a time, a pause between batches (after
/// waiting for quiet I/O), and at most `max_batches` batches in one run.
/// What is left waits for the next hourly run. Without it, the first run
/// after the hourly count went from 24 to 6 would delete 18 snaps per lane
/// at once, and the btrfs cleaner frees them in the background where
/// nothing can slow it down.
pub struct Pacer<'a> {
    batch: usize,
    max_batches: usize,
    pause: std::time::Duration,
    in_batch: usize,
    batches: usize,
    /// Deletes refused because the run's budget was used up.
    pub deferred: usize,
    sleep: &'a mut dyn FnMut(std::time::Duration),
}

impl<'a> Pacer<'a> {
    pub fn new(cfg: &SnapConfig, sleep: &'a mut dyn FnMut(std::time::Duration)) -> Self {
        Self {
            batch: cfg.thin_batch(),
            max_batches: cfg.thin_max_batches().max(1),
            pause: std::time::Duration::from_secs(cfg.thin_pause_secs()),
            in_batch: 0,
            batches: 0,
            deferred: 0,
            sleep,
        }
    }

    /// May one more delete run now? Pauses between batches; `false` once
    /// this run's budget is used up.
    pub fn allow(&mut self) -> bool {
        if self.in_batch == self.batch {
            if self.batches + 1 >= self.max_batches {
                self.deferred += 1;
                return false;
            }
            crate::machine_lock::wait_for_quiet_io(
                crate::machine_lock::io_pressure,
                &mut *self.sleep,
                std::time::Duration::from_secs(5),
                std::time::Duration::from_secs(600),
                |_, _| {},
            );
            (self.sleep)(self.pause);
            self.batches += 1;
            self.in_batch = 0;
        }
        self.in_batch += 1;
        true
    }
}

pub struct SnapArgs {
    pub dry_run: bool,
}

/// Snap every changed subvolume lane of the repo, then prune old snaps.
pub fn run(args: &SnapArgs, cx: &RepoContext) -> Result<()> {
    run_at(args, cx, OffsetDateTime::now_utc())
}

pub fn run_at(args: &SnapArgs, cx: &RepoContext, now: OffsetDateTime) -> Result<()> {
    run_with_grace(args, cx, now, orphan_grace())
}

/// The registry, or an error when it is missing or cannot be parsed. A
/// missing file reads as an empty registry elsewhere in grove; here that
/// would make every lane look gone, so it is an error.
fn load_registry(grove_dir: &Path) -> Result<crate::registry::Registry> {
    crate::registry::Registry::load_strict(grove_dir).map_err(|e| {
        anyhow!(
            "registry {}: {e}; nothing snapped or deleted",
            grove_dir.join("registry.json").display()
        )
    })
}

fn run_with_grace(
    args: &SnapArgs,
    cx: &RepoContext,
    now: OffsetDateTime,
    grace: time::Duration,
) -> Result<()> {
    let work_dir = &cx.resolved.work_dir;
    let grove_dir = cx.grove_dir();
    let registry = load_registry(&grove_dir)?;
    let (build, cfg) = crate::config::repo::lane_layout(work_dir).map_err(|e| anyhow!("{e}"))?;
    let ret = Retention::from(&cfg);
    let mut failures = 0;
    // Two free-space lines. Below snap.stop_below_gib (or the metadata
    // floor `grove new` uses), no snaps at all. Below snap.pause_below_gib,
    // no snaps of lanes whose snap would hold build output (a build folder
    // still plain, or no build_subvolumes configured): each pins the build
    // output written since the last one. Lanes whose build folders are
    // subvolumes cost only their source changes and keep their snaps down to
    // the stop line. Pruning below still runs, which frees space.
    let free = btrfs::headroom(work_dir).and_then(|h| h.free_estimated);
    let any_ok = btrfs::check_headroom(work_dir)
        .and_then(|()| free_space_ok(free, cfg.stop_below_gib(), "snap.stop_below_gib"));
    let heavy_ok = any_ok
        .clone()
        .and_then(|()| free_space_ok(free, cfg.pause_below_gib(), "snap.pause_below_gib"));
    if let Err(e) = &any_ok {
        eprintln!("warning: no snaps this run: {e}");
    }
    let mut paused = Vec::new();
    for (tag, project) in &registry.projects {
        if any_ok.is_err() || !btrfs::is_subvolume(&project.path) {
            continue;
        }
        let heavy = match ready_build_dirs(work_dir, tag, &project.path, &build, args.dry_run) {
            Ok(heavy) => heavy,
            Err(e) => {
                failures += 1;
                eprintln!("snap {tag}: {e}");
                continue;
            }
        };
        if heavy && heavy_ok.is_err() {
            paused.push(tag.as_str());
            continue;
        }
        if let Some(since) = pending_trash(&project.path) {
            let waited = std::time::SystemTime::now()
                .duration_since(since)
                .unwrap_or_default();
            let limit = std::time::Duration::from_secs(cfg.trash_wait_hours() * 3600);
            if waited < limit {
                println!(
                    "snap {tag} waits: its .grove-trash holds old build output not yet purged \
                     ({} min); run {}",
                    waited.as_secs() / 60,
                    build_dirs::purge_hint(&project.path)
                );
                continue;
            }
            eprintln!(
                "warning: {tag}'s .grove-trash has not been purged for {} h; snapped anyway, \
                 and the snap holds it; run {}",
                waited.as_secs() / 3600,
                build_dirs::purge_hint(&project.path)
            );
        }
        match snap_lane(work_dir, tag, &project.path, now, args.dry_run) {
            Ok(Some(path)) => println!("snap {tag}: {}", path.display()),
            Ok(None) => {}
            Err(e) => {
                failures += 1;
                eprintln!("snap {tag}: {e}");
            }
        }
    }
    if let (false, Err(e)) = (paused.is_empty(), &heavy_ok) {
        eprintln!(
            "warning: {e}; not snapped, as their snaps would hold build output: {}",
            paused.join(", ")
        );
    }
    // A dry run deletes nothing, so it has nothing to pace: no pauses.
    let dry_run = args.dry_run;
    let mut sleep = move |d: std::time::Duration| {
        if !dry_run {
            std::thread::sleep(d);
        }
    };
    let mut pacer = Pacer::new(&cfg, &mut sleep);
    let root = work_dir.join(".grove").join("snaps");
    for entry in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        // Only real directories: a symlink could lead out of the snaps dir.
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let tag = entry.file_name().to_string_lossy().into_owned();
        let result = if registry.projects.contains_key(&tag) {
            clear_gone_marker(work_dir, &tag, args.dry_run);
            prune(work_dir, &tag, now, true, ret, &mut pacer, args.dry_run)
        } else {
            prune_gone(
                &grove_dir,
                work_dir,
                &tag,
                now,
                grace,
                ret,
                &mut pacer,
                args.dry_run,
            )
        };
        if let Err(e) = result {
            failures += 1;
            eprintln!("prune {tag}: {e}");
        }
    }
    if pacer.deferred > 0 {
        println!(
            "{} snap(s) past the schedule are left for the next runs (at most {} per run)",
            pacer.deferred,
            cfg.thin_batch() * cfg.thin_max_batches().max(1)
        );
    }
    let thinned = thin(
        work_dir,
        &grove_dir,
        &build,
        &cfg,
        || btrfs::headroom(work_dir).and_then(|h| h.free_estimated),
        std::thread::sleep,
        args.dry_run,
    );
    if let Err(e) = thinned {
        failures += 1;
        eprintln!("thin: {e}");
    }
    if failures > 0 {
        bail!("{failures} lane(s) failed");
    }
    Ok(())
}

fn gone_marker(work_dir: &Path, tag: &str) -> PathBuf {
    snaps_dir(work_dir, tag).join(GONE_MARKER)
}

/// A lane that is registered again (its tag reused, or the registry put
/// back) starts a fresh grace period the next time it goes.
fn clear_gone_marker(work_dir: &Path, tag: &str, dry_run: bool) {
    let marker = gone_marker(work_dir, tag);
    if !dry_run && marker.is_file() {
        let _ = std::fs::remove_file(&marker);
    }
}

/// When a run first found `tag` gone, or `None` when no run has yet (or the
/// marker is not a regular file or cannot be read, which restarts the grace
/// period).
fn gone_since(work_dir: &Path, tag: &str) -> Option<OffsetDateTime> {
    let marker = gone_marker(work_dir, tag);
    if !std::fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let text = std::fs::read_to_string(marker).ok()?;
    OffsetDateTime::parse(text.trim(), &time::format_description::well_known::Rfc3339).ok()
}

/// Write the marker as a new file and rename it into place, so whatever is
/// at the marker's path (a symlink, say) is replaced, never written through.
fn write_gone_marker(work_dir: &Path, tag: &str, now: OffsetDateTime) -> Result<()> {
    use std::io::Write;
    let marker = gone_marker(work_dir, tag);
    let tmp = snaps_dir(work_dir, tag).join(format!("{GONE_MARKER}.{}", std::process::id()));
    let stamp = now.format(&time::format_description::well_known::Rfc3339)?;
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    file.write_all(format!("{stamp}\n").as_bytes())?;
    drop(file);
    std::fs::rename(&tmp, &marker)?;
    Ok(())
}

/// Prune the snaps of a lane that is not in the registry. Within the grace
/// period they follow the normal schedule with the newest kept; after it,
/// all of them go.
#[allow(clippy::too_many_arguments)]
fn prune_gone(
    grove_dir: &Path,
    work_dir: &Path,
    tag: &str,
    now: OffsetDateTime,
    grace: time::Duration,
    ret: Retention,
    pacer: &mut Pacer,
    dry_run: bool,
) -> Result<()> {
    let since = match gone_since(work_dir, tag) {
        Some(t) if t <= now => t,
        _ => {
            if dry_run {
                println!("would mark {tag} gone since {}", fmt_time(now));
            } else {
                write_gone_marker(work_dir, tag, now)?;
                println!(
                    "lane {tag} is gone; its snaps are kept until {}",
                    fmt_time(now + grace)
                );
            }
            now
        }
    };
    if now - since < grace {
        return prune(work_dir, tag, now, true, ret, pacer, dry_run);
    }
    let reason = format!(
        "lane {tag} gone since {}, grace {} h passed",
        fmt_time(since),
        grace.whole_hours()
    );
    for snap in list_snaps(work_dir, tag) {
        if !pacer.allow() {
            // The rest, and the marker, wait for the next run.
            return Ok(());
        }
        if dry_run {
            println!("would delete {} ({reason})", snap.path.display());
            continue;
        }
        // The slow path's pacing lock first, then the registry lock that
        // `grove new` takes to register a tag: the tag is checked again and
        // the snap deleted while no one can register it. A registry that
        // cannot be read now deletes nothing.
        let paced = (!btrfs::rm_allowed(&snap.path))
            .then(|| crate::machine_lock::acquire_paced("delete", tag))
            .transpose()
            .map_err(|e| anyhow!(e))?;
        let lock = std::fs::File::create(grove_dir.join("registry.lock"))?;
        lock.lock()?;
        if load_registry(grove_dir)?.projects.contains_key(tag) {
            clear_gone_marker(work_dir, tag, false);
            return Ok(());
        }
        btrfs::delete_subvolume(&snap.path, &[]).map_err(|e| anyhow!("{e}"))?;
        drop(lock);
        drop(paced);
        println!("deleted {} ({reason})", snap.path.display());
    }
    if !dry_run {
        let _ = std::fs::remove_file(gone_marker(work_dir, tag));
        remove_if_empty(&snaps_dir(work_dir, tag));
    }
    Ok(())
}

fn fmt_time(t: OffsetDateTime) -> String {
    t.format(NAME_FORMAT).unwrap_or_else(|_| t.to_string())
}

fn remove_if_empty(dir: &Path) {
    if std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none()) {
        let _ = std::fs::remove_dir(dir);
    }
}

/// Snap one lane when it changed since its newest snap. Returns the new
/// snap's path, or `None` when it was unchanged.
fn snap_lane(
    work_dir: &Path,
    tag: &str,
    lane: &Path,
    now: OffsetDateTime,
    dry_run: bool,
) -> Result<Option<PathBuf>> {
    let info = btrfs::subvol_info(lane)?;
    let snaps = list_snaps(work_dir, tag);
    if let Some(last) = snaps.last()
        && let Ok(prev) = btrfs::subvol_info(&last.path)
        && prev.parent_uuid == info.uuid
        && prev.ctransid == info.ctransid
    {
        return Ok(None);
    }
    let name = now.format(NAME_FORMAT)?;
    let dest = snaps_dir(work_dir, tag).join(&name);
    if dest.exists() {
        return Ok(None);
    }
    if dry_run {
        println!("would snap {tag} to {}", dest.display());
        return Ok(None);
    }
    std::fs::create_dir_all(dest.parent().unwrap())?;
    btrfs::snapshot(lane, &dest, true).map_err(|e| anyhow!("{e}"))?;
    Ok(Some(dest))
}

fn prune(
    work_dir: &Path,
    tag: &str,
    now: OffsetDateTime,
    live: bool,
    ret: Retention,
    pacer: &mut Pacer,
    dry_run: bool,
) -> Result<()> {
    let snaps = list_snaps(work_dir, tag);
    let times: Vec<_> = snaps.iter().map(|s| s.time).collect();
    let keep = retained(&times, now, live, ret);
    for (snap, keep) in snaps.iter().zip(keep) {
        if !keep {
            if !pacer.allow() {
                continue;
            }
            delete_snap(snap, tag, "past the hourly and daily schedule", dry_run)?;
        }
    }
    if !dry_run && !gone_marker(work_dir, tag).exists() {
        remove_if_empty(&snaps_dir(work_dir, tag));
    }
    Ok(())
}

/// Delete one snap through the fast path when the mount allows it (the
/// read-only flag is cleared first), and log it with `reason`.
fn delete_snap(snap: &Snap, tag: &str, reason: &str, dry_run: bool) -> Result<()> {
    if dry_run {
        println!("would delete {} ({reason})", snap.path.display());
        return Ok(());
    }
    // Without user_subvol_rm_allowed this unlinks every file: as heavy
    // as a lane delete, so one at a time and not under I/O pressure.
    let lock = (!btrfs::rm_allowed(&snap.path))
        .then(|| crate::machine_lock::acquire_paced("delete", tag))
        .transpose()
        .map_err(|e| anyhow!(e))?;
    btrfs::delete_subvolume(&snap.path, &[]).map_err(|e| anyhow!("{e}"))?;
    drop(lock);
    println!("deleted {} ({reason})", snap.path.display());
    Ok(())
}

const GIB: u64 = 1 << 30;

fn gib(bytes: u64) -> f64 {
    bytes as f64 / GIB as f64
}

/// `Ok` when free data space is known and at or above `line` GiB (the
/// setting named `key`). Unknown free space is never `Ok`.
pub fn free_space_ok(free: Option<u64>, line: u64, key: &str) -> Result<(), String> {
    match free {
        None => {
            Err("could not read \"Free (estimated)\" from `btrfs filesystem usage -b`".to_string())
        }
        Some(f) if f < line.saturating_mul(GIB) => Err(format!(
            "only {:.1} GiB free data space, below the {line} GiB line ({key})",
            gib(f)
        )),
        Some(_) => Ok(()),
    }
}

/// Keep the build folders of a lane out of its snap where that can be done
/// safely: a missing or empty one is made an empty subvolume (under the lane
/// lock; when another grove command holds it, that waits for the next run).
///
/// Returns whether the lane's snap will still hold build output ("heavy"):
/// no `build_subvolumes` are configured, or one is a plain folder with
/// files. Such a lane is still snapped, build output and all, so it keeps
/// its undo net; a warning says it needs `grove convert-build-dirs`. `Err`
/// only when the lane cannot be checked.
fn ready_build_dirs(
    work_dir: &Path,
    tag: &str,
    lane: &Path,
    build: &[PathBuf],
    dry_run: bool,
) -> Result<bool, String> {
    if build.is_empty() {
        return Ok(true);
    }
    let mut fix = Vec::new();
    let mut full = Vec::new();
    for rel in build {
        match build_dirs::state(&lane.join(rel)) {
            DirState::Full => full.push(rel.display().to_string()),
            DirState::Missing | DirState::EmptyDir => fix.push(rel),
            DirState::Subvolume | DirState::Other => {}
        }
    }
    if !full.is_empty() {
        eprintln!(
            "warning: {tag} has build output in plain folders ({}), and its snap holds it; \
             run `grove convert-build-dirs {tag}`",
            full.join(", ")
        );
    }
    if fix.is_empty() || dry_run {
        for rel in fix {
            println!("would make {} an empty subvolume", lane.join(rel).display());
        }
        return Ok(!full.is_empty());
    }
    let Some(_lock) = build_dirs::try_lane_lock(work_dir, tag).map_err(|e| e.to_string())? else {
        eprintln!("note: lane lock of {tag} is held; its build subvolumes wait for the next run");
        return Ok(has_full(lane, build));
    };
    for rel in fix {
        let path = lane.join(rel);
        if build_dirs::state(&path) == DirState::EmptyDir {
            let users =
                build_dirs::processes_using(Path::new("/proc"), std::slice::from_ref(&path))?;
            if !users.is_empty() {
                eprintln!(
                    "note: {} is in use ({}); left for the next run",
                    path.display(),
                    users.join("; ")
                );
                continue;
            }
        }
        match build_dirs::make_empty_subvolume(lane, rel) {
            Ok(true) => println!("made {} an empty subvolume", path.display()),
            Ok(false) => {}
            Err(e) => eprintln!("warning: {e}"),
        }
    }
    Ok(has_full(lane, build))
}

/// Read again, just before the snap, whether a build folder is a plain
/// folder with files (a build may have started in an empty one meanwhile):
/// then the snap holds build output.
fn has_full(lane: &Path, build: &[PathBuf]) -> bool {
    build
        .iter()
        .any(|rel| build_dirs::state(&lane.join(rel)) == DirState::Full)
}

/// When the oldest entry in the lane's `.grove-trash` (other than its
/// `.gitignore`) was put there, or `None` when the trash folder is empty or
/// missing. A rename sets the moved entry's ctime, so ctime is the time it
/// was trashed.
pub fn pending_trash(lane: &Path) -> Option<std::time::SystemTime> {
    use std::os::unix::fs::MetadataExt;
    let dir = lane.join(crate::config::repo::TRASH_DIR);
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_name() != ".gitignore")
        .filter_map(|e| e.metadata().ok())
        .map(|m| {
            std::time::UNIX_EPOCH
                + std::time::Duration::new(m.ctime().max(0) as u64, m.ctime_nsec() as u32)
        })
        .min()
}

/// A snap that thinning may delete.
#[derive(Debug, Clone)]
pub struct ThinCandidate {
    pub tag: String,
    pub snap: Snap,
    /// The snap holds build output: a build folder in it is a plain folder
    /// with files, or its `.grove-trash` holds old build output. These go
    /// first.
    pub heavy: bool,
}

/// Every snap thinning may delete, in the order it deletes them: snaps
/// with build output first, then the rest, oldest first within each. The
/// newest snap of each registered lane is never a candidate.
pub fn thin_candidates(
    work_dir: &Path,
    registry: &crate::registry::Registry,
    build: &[PathBuf],
) -> Vec<ThinCandidate> {
    let root = work_dir.join(".grove").join("snaps");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let tag = entry.file_name().to_string_lossy().into_owned();
        let mut snaps = list_snaps(work_dir, &tag);
        if registry.projects.contains_key(&tag) {
            snaps.pop();
        }
        for snap in snaps {
            let trash = snap.path.join(crate::config::repo::TRASH_DIR);
            let heavy = build
                .iter()
                .any(|rel| build_dirs::state(&snap.path.join(rel)) == DirState::Full)
                || std::fs::read_dir(&trash)
                    .is_ok_and(|d| d.flatten().any(|e| e.file_name() != ".gitignore"));
            out.push(ThinCandidate {
                tag: tag.clone(),
                snap,
                heavy,
            });
        }
    }
    out.sort_by_key(|c| (!c.heavy, c.snap.time));
    out
}

/// Below `snap.thin_below_gib` of free data space, delete snaps in batches
/// of `snap.thin_batch`, in [`thin_candidates`] order. After each batch,
/// wait for quiet I/O and `snap.thin_pause_secs` (the btrfs cleaner frees
/// the space after the delete returns), then read free space again. Stops
/// once free space is back at or above the line, when no candidate is left,
/// or after `snap.thin_max_batches` batches. Returns how many it deleted.
pub fn thin(
    work_dir: &Path,
    grove_dir: &Path,
    build: &[PathBuf],
    cfg: &SnapConfig,
    mut read_free: impl FnMut() -> Option<u64>,
    mut sleep: impl FnMut(std::time::Duration),
    dry_run: bool,
) -> Result<usize> {
    let line = cfg.thin_below_gib();
    let mut deleted = 0;
    for batch in 0..cfg.thin_max_batches() {
        let Some(free) = read_free() else {
            bail!("could not read free data space; no thinning");
        };
        if free >= line.saturating_mul(GIB) {
            if deleted > 0 {
                println!(
                    "thinned {deleted} snap(s); {:.1} GiB free, at or above the {line} GiB line",
                    gib(free)
                );
            }
            return Ok(deleted);
        }
        // Read the registry again for each batch: a lane registered during
        // the pause keeps its newest snap.
        let registry = load_registry(grove_dir)?;
        let candidates = thin_candidates(work_dir, &registry, build);
        if candidates.is_empty() {
            eprintln!(
                "warning: {:.1} GiB free, below the {line} GiB line, and no snap left to thin",
                gib(free)
            );
            return Ok(deleted);
        }
        let reason = format!("{:.1} GiB free, below the {line} GiB line", gib(free));
        for c in candidates.iter().take(cfg.thin_batch()) {
            delete_snap(&c.snap, &c.tag, &reason, dry_run)?;
            deleted += 1;
        }
        if dry_run {
            return Ok(deleted);
        }
        if batch + 1 < cfg.thin_max_batches() {
            crate::machine_lock::wait_for_quiet_io(
                crate::machine_lock::io_pressure,
                &mut sleep,
                std::time::Duration::from_secs(5),
                std::time::Duration::from_secs(600),
                |_, _| {},
            );
            sleep(std::time::Duration::from_secs(cfg.thin_pause_secs()));
        }
    }
    eprintln!(
        "note: thinned {deleted} snap(s) in {} batches, the most for one run",
        cfg.thin_max_batches()
    );
    Ok(deleted)
}

/// Find the snap of `tag` named `name` (its UTC time, as `grove snap list`
/// prints it).
fn find_snap(work_dir: &Path, tag: &str, name: &str) -> Result<Snap> {
    list_snaps(work_dir, tag)
        .into_iter()
        .find(|s| s.path.file_name().is_some_and(|n| n == name))
        .ok_or_else(|| anyhow!("no snap {name} of '{tag}'; see `grove snap list {tag}`"))
}

/// Print the snaps of `tag`, oldest first.
pub fn run_list(cx: &RepoContext, tag: &str) -> Result<()> {
    for snap in list_snaps(&cx.resolved.work_dir, tag) {
        println!("{}", snap.path.display());
    }
    Ok(())
}

/// Restore from snap `name` of `tag`: one file (`file`, relative to the lane)
/// or, without it, the whole lane. Nothing is overwritten: the current file
/// or lane is moved aside first, and the message says where.
pub fn run_restore(cx: &RepoContext, tag: &str, name: &str, file: Option<&Path>) -> Result<()> {
    let work_dir = &cx.resolved.work_dir;
    let project = cx
        .registry
        .projects
        .get(tag)
        .ok_or_else(|| anyhow!("'{tag}' is not registered"))?;
    let lane = &project.path;
    let snap = find_snap(work_dir, tag, name)?;
    let stamp = OffsetDateTime::now_utc().format(NAME_FORMAT)?;

    if let Some(rel) = file {
        check_rel(rel)?;
        no_symlinked_parents(&snap.path, rel)?;
        no_symlinked_parents(lane, rel)?;
        let from = snap.path.join(rel);
        if std::fs::symlink_metadata(&from).is_err() {
            bail!("{} is not in the snap", rel.display());
        }
        let to = lane.join(rel);
        if std::fs::symlink_metadata(&to).is_ok() {
            let name = to.file_name().unwrap_or_default().to_string_lossy();
            let aside = move_aside(
                &to,
                &to.with_file_name(format!("{name}.before-restore-{stamp}")),
            )?;
            println!("moved the current file to {}", aside.display());
        }
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let out = std::process::Command::new("cp")
            .args(["-a", "--reflink=auto"])
            .arg(&from)
            .arg(&to)
            .output()?;
        if !out.status.success() {
            bail!("cp: {}", String::from_utf8_lossy(&out.stderr));
        }
        println!("restored {} from {}", to.display(), snap.path.display());
        return Ok(());
    }

    // The whole lane. The snap must be of this lane: its .git names the same
    // admin directory.
    let gitfile = |p: &Path| std::fs::read_to_string(p.join(".git")).ok();
    if gitfile(&snap.path).is_none() || gitfile(&snap.path) != gitfile(lane) {
        bail!(
            "{} does not belong to the lane at {} (its .git differs)",
            snap.path.display(),
            lane.display()
        );
    }
    // Nested worktrees in the lane's .scratch are not in the snap; moving
    // the lane aside would cut them off from their registrations.
    let scratch = lane.join(crate::cli::new::SCRATCH_DIR);
    let busy = match std::fs::read_dir(&scratch) {
        Ok(mut d) => d.next().is_some(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => bail!("could not read {}: {e}", scratch.display()),
    };
    if busy {
        bail!(
            "{} is not empty and the snap does not hold it; move what is in it first, \
             or restore single files with --file",
            scratch.display()
        );
    }
    let archive = work_dir.join(".archive");
    std::fs::create_dir_all(&archive)?;
    let aside = move_aside(lane, &archive.join(format!("{tag}.before-restore-{stamp}")))?;
    // The old tree must not share the restored lane's admin directory: git
    // run in it would change the lane's index and HEAD.
    let detached = match move_aside(&aside.join(".git"), &aside.join(".git.detached-by-grove")) {
        Ok(p) => p,
        Err(e) => {
            std::fs::rename(&aside, lane)?;
            bail!("{e}; the lane was left as it was");
        }
    };
    if let Err(e) = btrfs::snapshot(&snap.path, lane, false) {
        std::fs::rename(&detached, aside.join(".git"))?;
        std::fs::rename(&aside, lane)?;
        bail!("{e}; the lane was left as it was");
    }
    // The snap holds only an empty placeholder for the lane's .scratch
    // subvolume: make it a subvolume again, as every lane has.
    if std::fs::read_dir(&scratch).is_ok_and(|mut d| d.next().is_none())
        && !btrfs::is_subvolume(&scratch)
    {
        // The restore itself is done: a failure here is a warning, not a
        // reason to report the restore as failed with the lane replaced.
        let made = std::fs::remove_dir(&scratch)
            .map_err(|e| e.to_string())
            .and_then(|_| btrfs::create_subvolume(&scratch).map_err(|e| e.to_string()));
        if let Err(e) = made {
            eprintln!(
                "warning: could not make {} a subvolume again: {e}",
                scratch.display()
            );
        }
    }
    // Build folders: empty subvolumes again. An older snap may hold one as a
    // plain folder with files; that output moves to the lane's trash folder.
    if let Ok((build, _)) = crate::config::repo::lane_layout(work_dir) {
        let stamp = build_dirs::stamp_now();
        let mut trashed = false;
        for rel in &build {
            let made = match build_dirs::state(&lane.join(rel)) {
                DirState::Full => build_dirs::move_to_trash(lane, rel, &stamp).and_then(|_| {
                    trashed = true;
                    build_dirs::make_empty_subvolume(lane, rel)
                }),
                DirState::Missing | DirState::EmptyDir => {
                    build_dirs::make_empty_subvolume(lane, rel)
                }
                _ => Ok(false),
            };
            if let Err(e) = made {
                eprintln!("warning: build folder {}: {e}", rel.display());
            }
        }
        if trashed {
            println!(
                "the snap's build output moved to the lane's trash folder; delete it slowly \
                 with: {}",
                build_dirs::purge_hint(lane)
            );
        }
    }
    // The index in the admin directory is the current one: refresh its stat
    // data so `git status` shows what the restore changed.
    let _ = std::process::Command::new("git")
        .arg("-C")
        .arg(lane)
        .args(["update-index", "-q", "--refresh"])
        .output();
    println!(
        "restored {} from {}; the lane as it was is at {} (its .git renamed to {})",
        lane.display(),
        snap.path.display(),
        aside.display(),
        detached.file_name().unwrap_or_default().to_string_lossy()
    );
    Ok(())
}

/// A path inside a lane: relative, plain names only, not empty, not `.git`.
fn check_rel(rel: &Path) -> Result<()> {
    let mut parts = rel.components();
    let first = parts.next();
    let plain = first.is_some()
        && rel
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    if !plain {
        bail!("give the file as a plain path inside the lane");
    }
    if first.is_some_and(|c| c.as_os_str() == ".git") {
        bail!("the lane's .git is not restored; it names the lane's admin directory");
    }
    Ok(())
}

/// Refuse when a directory on the way to `root/rel` is a symlink, which
/// could lead outside `root`.
fn no_symlinked_parents(root: &Path, rel: &Path) -> Result<()> {
    let mut at = root.to_path_buf();
    let parents: Vec<_> = rel.components().collect();
    for part in &parents[..parents.len().saturating_sub(1)] {
        at.push(part);
        if std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
            bail!(
                "{} is a symlink; restore the file it leads to instead",
                at.display()
            );
        }
    }
    Ok(())
}

/// Rename `path` to `dest`, never replacing an existing entry: a counter is
/// added to the name until it is free. Returns the new path.
fn move_aside(path: &Path, dest: &Path) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    for n in 0..1000 {
        let candidate = if n == 0 {
            dest.to_path_buf()
        } else {
            let mut name = dest.as_os_str().to_os_string();
            name.push(format!(".{n}"));
            PathBuf::from(name)
        };
        let from = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        let to = std::ffi::CString::new(candidate.as_os_str().as_bytes())?;
        let rc = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(candidate);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EEXIST) {
            return Err(anyhow!(
                "rename {} to {}: {err}",
                path.display(),
                candidate.display()
            ));
        }
    }
    bail!("no free name for {} next to it", path.display())
}

#[cfg(test)]
mod tests;
