use super::*;
use crate::config::global::ReposManifest;
use crate::registry::{Project, Registry};
use std::process::Command;
use time::macros::datetime;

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

const OLD: Retention = Retention {
    hourly: 24,
    daily: 3,
};

#[test]
fn retention_keeps_hourly_daily_and_the_newest() {
    let now = datetime!(2026-11-10 12:30 UTC);
    let times = vec![
        datetime!(2026-11-01 08:00 UTC), // 9 days old: gone
        datetime!(2026-11-08 09:00 UTC), // newest of its day, within 3 days
        datetime!(2026-11-08 10:00 UTC),
        datetime!(2026-11-10 11:05 UTC), // same hour as the next: older one goes
        datetime!(2026-11-10 11:40 UTC),
        datetime!(2026-11-10 12:10 UTC),
    ];
    let keep = retained(&times, now, true, OLD);
    assert_eq!(keep, vec![false, false, true, false, true, true]);
    // An orphan's snaps all age out; a live lane keeps its newest.
    let late = datetime!(2026-12-01 00:00 UTC);
    assert_eq!(retained(&times, late, false, OLD), vec![false; 6]);
    assert!(*retained(&times, late, true, OLD).last().unwrap());
}

/// The schedule these tests were written for (24 hourly snaps), with the
/// free-space lines off: the scratch filesystem's free space is whatever the
/// machine has.
fn old_schedule(grove_dir: &Path) {
    std::fs::write(
        grove_dir.join("config.json"),
        r#"{"schema_version": 1, "snap": {"keep_hourly": 24, "pause_below_gib": 0,
            "stop_below_gib": 0, "thin_below_gib": 0, "thin_pause_secs": 0,
            "thin_max_batches": 1000}}"#,
    )
    .unwrap();
}

fn context(main: &Path, work_dir: &Path) -> RepoContext {
    let resolved = crate::config::ResolvedConfig {
        main_repo: main.to_path_buf(),
        work_dir: work_dir.to_path_buf(),
        dir_prefix: String::new(),
        upstream_remote: "if".into(),
        fork_remote: "if".into(),
        default_base: "main".into(),
        issue_prefix: None,
        launch: None,
    };
    RepoContext {
        id: "t".into(),
        global: ReposManifest {
            schema_version: 1,
            default_repo: None,
            repos: Default::default(),
        },
        resolved,
        registry: Registry::load(&work_dir.join(".grove")).unwrap(),
    }
}

#[test]
fn snap_skips_unchanged_lanes_restores_and_prunes() {
    let Some(tmp) = crate::git::btrfs::tests::btrfs_scratch() else {
        return;
    };
    let work_dir = tmp.path().to_path_buf();
    let main = work_dir.join("master");
    std::fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    std::fs::write(main.join("a.txt"), "one\n").unwrap();
    std::fs::write(main.join(".gitignore"), "*.db\n").unwrap();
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
    let lane = work_dir.join("lane");
    btrfs::create_subvolume(&lane).unwrap();
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "lane",
            lane.to_str().unwrap(),
            "main",
        ],
    );
    let grove_dir = work_dir.join(".grove");
    std::fs::create_dir_all(&grove_dir).unwrap();
    old_schedule(&grove_dir);
    let project = Project {
        path: lane.clone(),
        branch: "lane".into(),
        base: "main".into(),
        created: OffsetDateTime::now_utc(),
        issue: None,
        frozen: false,
        expires_at: None,
        owner: None,
    };
    Registry::insert_on_disk(&grove_dir, "lane".into(), project).unwrap();
    let cx = context(&main, &work_dir);
    let args = SnapArgs { dry_run: false };
    let t0 = datetime!(2026-11-03 10:00 UTC);
    let hours = |h: i64| t0 + time::Duration::hours(h);

    // Uncommitted work is what the snaps are for.
    std::fs::write(lane.join("a.txt"), "edited, not committed\n").unwrap();
    // Below the headroom floor: no snap, a warning, no failure.
    btrfs::TEST_FLOOR_GIB.with(|c| c.set(Some(1 << 30)));
    run_at(&args, &cx, t0).unwrap();
    assert!(list_snaps(&work_dir, "lane").is_empty());
    btrfs::TEST_FLOOR_GIB.with(|c| c.set(Some(0)));
    btrfs::create_subvolume(&lane.join(".scratch")).unwrap();
    run_at(&args, &cx, t0).unwrap();
    assert_eq!(list_snaps(&work_dir, "lane").len(), 1);
    run_at(&args, &cx, hours(1)).unwrap();
    assert_eq!(
        list_snaps(&work_dir, "lane").len(),
        1,
        "unchanged lane is not snapped again"
    );
    std::fs::write(lane.join("b.db"), "ignored output\n").unwrap();
    run_at(&args, &cx, hours(2)).unwrap();
    let snaps = list_snaps(&work_dir, "lane");
    assert_eq!(snaps.len(), 2, "an ignored file is a change too");
    assert!(btrfs::subvol_info(&snaps[0].path).unwrap().readonly);

    // Damage the lane, then restore one file and the whole lane.
    std::fs::remove_file(lane.join("a.txt")).unwrap();
    std::fs::write(lane.join("b.db"), "broken\n").unwrap();
    let first = snaps[0]
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    run_restore(&cx, "lane", &first, Some(Path::new("a.txt"))).unwrap();
    assert_eq!(
        std::fs::read_to_string(lane.join("a.txt")).unwrap(),
        "edited, not committed\n"
    );
    for bad in ["../x", "", ".git", "/etc/passwd"] {
        assert!(
            run_restore(&cx, "lane", &first, Some(Path::new(bad))).is_err(),
            "{bad}"
        );
    }
    // Twice within one second: both earlier versions are kept.
    run_restore(&cx, "lane", &first, Some(Path::new("a.txt"))).unwrap();
    run_restore(&cx, "lane", &first, Some(Path::new("a.txt"))).unwrap();
    let kept = std::fs::read_dir(&lane)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("a.txt.before-restore-")
        })
        .count();
    assert_eq!(kept, 2);
    for e in std::fs::read_dir(&lane).unwrap().flatten() {
        if e.file_name()
            .to_string_lossy()
            .starts_with("a.txt.before-restore-")
        {
            std::fs::remove_file(e.path()).unwrap();
        }
    }
    // A symlinked directory on the way is refused.
    std::os::unix::fs::symlink("/etc", lane.join("out")).unwrap();
    assert!(run_restore(&cx, "lane", &first, Some(Path::new("out/passwd"))).is_err());
    std::fs::remove_file(lane.join("out")).unwrap();

    let second = snaps[1]
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    run_restore(&cx, "lane", &second, None).unwrap();
    assert!(btrfs::is_subvolume(&lane));
    assert!(
        btrfs::is_subvolume(&lane.join(".scratch")),
        "restored as a subvolume"
    );
    assert_eq!(
        std::fs::read_to_string(lane.join("b.db")).unwrap(),
        "ignored output\n"
    );
    assert_eq!(git(&lane, &["status", "--porcelain"]), "M a.txt");
    assert_eq!(git(&lane, &["branch", "--show-current"]), "lane");
    let aside: Vec<_> = std::fs::read_dir(work_dir.join(".archive"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(aside.len(), 1, "the damaged lane is kept aside");
    assert!(
        !aside[0].path().join(".git").exists(),
        "the old tree is detached"
    );
    assert!(aside[0].path().join(".git.detached-by-grove").exists());

    // Pruning: days later a live lane keeps only its newest snap...
    std::fs::write(lane.join("c.txt"), "x").unwrap();
    run_at(&args, &cx, hours(3)).unwrap();
    assert_eq!(list_snaps(&work_dir, "lane").len(), 3);
    run_at(&args, &cx, hours(24 * 5)).unwrap();
    assert_eq!(list_snaps(&work_dir, "lane").len(), 1);
    // ...and once it is gone, its snaps go after the grace period.
    Registry::remove_on_disk_if(&grove_dir, "lane", |_| true).unwrap();
    let cx = context(&main, &work_dir);
    run_at(&args, &cx, hours(24 * 10)).unwrap();
    assert_eq!(list_snaps(&work_dir, "lane").len(), 1, "within grace");
    run_at(&args, &cx, hours(24 * 11)).unwrap();
    assert!(list_snaps(&work_dir, "lane").is_empty());
    assert!(!snaps_dir(&work_dir, "lane").exists());
    for e in std::fs::read_dir(work_dir.join(".archive"))
        .unwrap()
        .flatten()
    {
        btrfs::delete_subvolume(&e.path(), &[]).unwrap();
    }
}

fn registered(path: &Path) -> Project {
    Project {
        path: path.to_path_buf(),
        branch: "b".into(),
        base: "main".into(),
        created: OffsetDateTime::now_utc(),
        issue: None,
        frozen: false,
        expires_at: None,
        owner: None,
    }
}

/// A read-only snap of `src` for `tag` at `at`, as `grove snap` makes one.
fn fake_snap(work_dir: &Path, src: &Path, tag: &str, at: OffsetDateTime) -> PathBuf {
    let dir = snaps_dir(work_dir, tag);
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.join(at.format(NAME_FORMAT).unwrap());
    btrfs::snapshot(src, &dest, true).unwrap();
    dest
}

#[test]
fn gone_lane_snaps_are_deleted_after_the_grace_period_only() {
    let Some(tmp) = crate::git::btrfs::tests::btrfs_scratch() else {
        return;
    };
    let work_dir = tmp.path().to_path_buf();
    let main = work_dir.join("master");
    std::fs::create_dir_all(&main).unwrap();
    let grove_dir = work_dir.join(".grove");
    std::fs::create_dir_all(&grove_dir).unwrap();
    old_schedule(&grove_dir);
    let src = work_dir.join("src");
    btrfs::create_subvolume(&src).unwrap();
    std::fs::write(src.join("work.txt"), "uncommitted\n").unwrap();
    // "live" is registered (a plain dir, so it is not snapped again);
    // "gone" is not. Both have a snap from a week before.
    let live_dir = work_dir.join("live");
    std::fs::create_dir_all(&live_dir).unwrap();
    Registry::insert_on_disk(&grove_dir, "live".into(), registered(&live_dir)).unwrap();
    let t0 = datetime!(2026-11-03 10:00 UTC);
    let week_ago = t0 - time::Duration::days(7);
    let live_snap = fake_snap(&work_dir, &src, "live", week_ago);
    let gone_snap = fake_snap(&work_dir, &src, "gone", week_ago);
    let cx = context(&main, &work_dir);
    let args = SnapArgs { dry_run: false };
    let grace = time::Duration::hours(24);
    let hours = |h: i64| t0 + time::Duration::hours(h);
    btrfs::TEST_FLOOR_GIB.with(|c| c.set(Some(0)));

    // First run that finds the lane gone: kept, even though the snap is
    // older than the daily schedule, and the time is recorded.
    run_with_grace(&args, &cx, t0, grace).unwrap();
    assert!(gone_snap.exists(), "within grace");
    assert!(gone_marker(&work_dir, "gone").is_file());
    assert!(live_snap.exists(), "a live lane keeps its newest snap");

    // A dry run past the grace period deletes nothing.
    run_with_grace(&SnapArgs { dry_run: true }, &cx, hours(25), grace).unwrap();
    assert!(gone_snap.exists());

    run_with_grace(&args, &cx, hours(23), grace).unwrap();
    assert!(gone_snap.exists(), "still within grace");

    // An unreadable registry past the grace period deletes nothing.
    let reg = grove_dir.join("registry.json");
    let good = std::fs::read(&reg).unwrap();
    std::fs::write(&reg, "{ not json").unwrap();
    assert!(run_with_grace(&args, &cx, hours(25), grace).is_err());
    assert!(gone_snap.exists());
    std::fs::write(&reg, &good).unwrap();

    run_with_grace(&args, &cx, hours(25), grace).unwrap();
    assert!(!gone_snap.exists(), "past grace: deleted");
    assert!(!snaps_dir(&work_dir, "gone").exists());
    assert!(live_snap.exists(), "the live lane is untouched");
    assert!(btrfs::subvol_info(&live_snap).unwrap().readonly);
    assert!(src.join("work.txt").exists(), "nothing outside snaps");

    // A tag that comes back and goes again between two runs gets a fresh
    // grace period: saving the registry with the tag clears its mark.
    let back = fake_snap(&work_dir, &src, "back", week_ago);
    run_with_grace(&args, &cx, hours(26), grace).unwrap();
    assert!(gone_marker(&work_dir, "back").is_file());
    Registry::insert_on_disk(&grove_dir, "back".into(), registered(&live_dir)).unwrap();
    assert!(!gone_marker(&work_dir, "back").exists());
    Registry::remove_on_disk_if(&grove_dir, "back", |_| true).unwrap();
    let cx = context(&main, &work_dir);
    run_with_grace(&args, &cx, hours(60), grace).unwrap();
    assert!(back.exists(), "fresh grace period after the tag left again");

    // A marker that is a symlink is replaced, never written through.
    let outside = work_dir.join("outside.txt");
    std::fs::write(&outside, "not a time\n").unwrap();
    std::fs::remove_file(gone_marker(&work_dir, "back")).unwrap();
    std::os::unix::fs::symlink(&outside, gone_marker(&work_dir, "back")).unwrap();
    run_with_grace(&args, &cx, hours(70), grace).unwrap();
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "not a time\n");
    let marker = std::fs::symlink_metadata(gone_marker(&work_dir, "back")).unwrap();
    assert!(marker.is_file(), "the symlink was replaced by a file");
    assert!(back.exists(), "grace restarted at the replaced marker");
    run_with_grace(&args, &cx, hours(95), grace).unwrap();
    assert!(!back.exists());
    assert!(!snaps_dir(&work_dir, "back").exists());

    btrfs::delete_subvolume(&live_snap, &[]).unwrap();
    btrfs::delete_subvolume(&src, &[]).unwrap();
}

#[test]
fn unreadable_or_missing_registry_deletes_nothing() {
    let tmp = tempfile::TempDir::new().unwrap();
    let work_dir = tmp.path().to_path_buf();
    let main = work_dir.join("master");
    std::fs::create_dir_all(&main).unwrap();
    let grove_dir = work_dir.join(".grove");
    std::fs::create_dir_all(&grove_dir).unwrap();
    old_schedule(&grove_dir);
    let snap = snaps_dir(&work_dir, "gone").join("20261001T000000Z");
    std::fs::create_dir_all(&snap).unwrap();
    let cx = context(&main, &work_dir);
    let args = SnapArgs { dry_run: false };
    let late = datetime!(2026-12-01 00:00 UTC);
    let grace = time::Duration::hours(0);

    // Missing: elsewhere grove reads this as empty, which would make every
    // lane look gone.
    let err = run_with_grace(&args, &cx, late, grace).unwrap_err();
    assert!(
        err.to_string().contains("nothing snapped or deleted"),
        "{err}"
    );
    std::fs::write(grove_dir.join("registry.json"), "{ not json").unwrap();
    assert!(run_with_grace(&args, &cx, late, grace).is_err());
    assert!(snap.is_dir());
    assert!(!gone_marker(&work_dir, "gone").exists());
}

#[test]
fn grace_period_comes_from_the_environment() {
    // Read through a helper so the test does not race other tests on the
    // process environment.
    assert_eq!(DEFAULT_ORPHAN_GRACE_HOURS, 24);
    assert_eq!(parse_grace(Some("48")), time::Duration::hours(48));
    assert_eq!(parse_grace(Some(" 0 ")), time::Duration::hours(0));
    assert_eq!(parse_grace(Some("-3")), time::Duration::hours(24));
    assert_eq!(parse_grace(Some("x")), time::Duration::hours(24));
    assert_eq!(parse_grace(None), time::Duration::hours(24));
}

#[test]
fn free_space_lines() {
    let cfg = SnapConfig::default();
    let gib = 1u64 << 30;
    let line = cfg.pause_below_gib();
    assert!(free_space_ok(Some(120 * gib), line, "k").is_ok());
    assert!(free_space_ok(Some(119 * gib), line, "k").is_err());
    assert!(free_space_ok(None, line, "k").is_err());
    assert_eq!(cfg.stop_below_gib(), 20);
    let off = SnapConfig {
        pause_below_gib: Some(0),
        ..Default::default()
    };
    assert!(free_space_ok(Some(0), off.pause_below_gib(), "k").is_ok());
}

#[test]
fn default_retention_is_six_hourly_and_three_daily() {
    let ret = Retention::from(&SnapConfig::default());
    assert_eq!(
        ret,
        Retention {
            hourly: 6,
            daily: 3
        }
    );
    let now = datetime!(2026-11-10 12:30 UTC);
    let times: Vec<_> = (0..10)
        .rev()
        .map(|h| now - time::Duration::hours(h) - time::Duration::minutes(10))
        .collect();
    let keep = retained(&times, now, true, ret);
    // The last 6 hours. All ten are on one day, whose newest is already kept.
    assert_eq!(keep.iter().filter(|k| **k).count(), 6);
    assert!(keep[4..].iter().all(|k| *k));
}

#[test]
fn thinning_takes_build_heavy_then_oldest_and_stops_above_the_line() {
    let Some(tmp) = crate::git::btrfs::tests::btrfs_scratch() else {
        return;
    };
    let work_dir = tmp.path().to_path_buf();
    let grove_dir = work_dir.join(".grove");
    std::fs::create_dir_all(&grove_dir).unwrap();
    let clean = work_dir.join("clean");
    btrfs::create_subvolume(&clean).unwrap();
    let heavy = work_dir.join("heavy");
    btrfs::create_subvolume(&heavy).unwrap();
    std::fs::create_dir_all(heavy.join("rust/target")).unwrap();
    std::fs::write(heavy.join("rust/target/lib.rlib"), "build").unwrap();
    let live_dir = work_dir.join("live");
    std::fs::create_dir_all(&live_dir).unwrap();
    Registry::insert_on_disk(&grove_dir, "live".into(), registered(&live_dir)).unwrap();
    let registry = Registry::load(&grove_dir).unwrap();
    let t = |h: i64| datetime!(2026-11-10 00:00 UTC) + time::Duration::hours(h);
    let live_old = fake_snap(&work_dir, &clean, "live", t(0));
    let live_heavy = fake_snap(&work_dir, &heavy, "live", t(5));
    let live_newest = fake_snap(&work_dir, &heavy, "live", t(9));
    let gone_old = fake_snap(&work_dir, &clean, "gone", t(1));
    let gone_new = fake_snap(&work_dir, &clean, "gone", t(8));
    let build = vec![PathBuf::from("rust/target")];

    let order: Vec<_> = thin_candidates(&work_dir, &registry, &build)
        .into_iter()
        .map(|c| c.snap.path)
        .collect();
    assert_eq!(
        order,
        vec![
            live_heavy.clone(),
            live_old.clone(),
            gone_old.clone(),
            gone_new.clone()
        ]
    );

    let gib = 1u64 << 30;
    let cfg = SnapConfig {
        thin_below_gib: Some(80),
        thin_batch: Some(2),
        thin_pause_secs: Some(7),
        ..Default::default()
    };
    // Dry run: one batch listed, nothing deleted.
    let n = thin(
        &work_dir,
        &grove_dir,
        &build,
        &cfg,
        || Some(10 * gib),
        |_| {},
        true,
    )
    .unwrap();
    assert_eq!(n, 2);
    assert!(live_heavy.exists());

    // Free space is low, then above the line after the first batch.
    let mut reads = vec![Some(10 * gib), Some(81 * gib)].into_iter();
    let mut slept = Vec::new();
    let n = thin(
        &work_dir,
        &grove_dir,
        &build,
        &cfg,
        || reads.next().flatten(),
        |d| slept.push(d),
        false,
    )
    .unwrap();
    assert_eq!(n, 2);
    assert!(!live_heavy.exists() && !live_old.exists());
    assert!(gone_old.exists() && gone_new.exists() && live_newest.exists());
    assert_eq!(slept, vec![std::time::Duration::from_secs(7)]);

    // Still low: everything but the newest of the registered lane goes.
    let n = thin(
        &work_dir,
        &grove_dir,
        &build,
        &cfg,
        || Some(gib),
        |_| {},
        false,
    )
    .unwrap();
    assert_eq!(n, 2);
    assert!(!gone_old.exists() && !gone_new.exists());
    assert!(live_newest.exists());
    // Free space unknown: an error, nothing deleted.
    assert!(thin(&work_dir, &grove_dir, &build, &cfg, || None, |_| {}, false).is_err());
    assert!(live_newest.exists());

    for p in [&live_newest, &clean, &heavy] {
        btrfs::delete_subvolume(p, &[]).unwrap();
    }
}

#[test]
fn an_unconverted_lane_is_still_snapped_with_its_build_output() {
    let Some(tmp) = crate::git::btrfs::tests::btrfs_scratch() else {
        return;
    };
    let work_dir = tmp.path().to_path_buf();
    let main = work_dir.join("master");
    std::fs::create_dir_all(&main).unwrap();
    let grove_dir = work_dir.join(".grove");
    std::fs::create_dir_all(&grove_dir).unwrap();
    std::fs::write(
        grove_dir.join("config.json"),
        r#"{"schema_version": 1, "build_subvolumes": ["rust/target", "artifacts"],
            "snap": {"pause_below_gib": 0, "stop_below_gib": 0, "thin_below_gib": 0}}"#,
    )
    .unwrap();
    let lane = work_dir.join("lane");
    btrfs::create_subvolume(&lane).unwrap();
    std::fs::write(lane.join("work.txt"), "wip").unwrap();
    std::fs::create_dir_all(lane.join("rust/target")).unwrap();
    std::fs::write(lane.join("rust/target/big"), "build output").unwrap();
    std::fs::create_dir(lane.join("artifacts")).unwrap();
    Registry::insert_on_disk(&grove_dir, "lane".into(), registered(&lane)).unwrap();
    let cx = context(&main, &work_dir);
    let args = SnapArgs { dry_run: false };
    btrfs::TEST_FLOOR_GIB.with(|c| c.set(Some(0)));

    let t0 = datetime!(2026-11-10 10:00 UTC);
    run_at(&args, &cx, t0).unwrap();
    // Snapped the old way, build output included, so the lane keeps its
    // undo net; the empty build folder became a subvolume.
    let snaps = list_snaps(&work_dir, "lane");
    assert_eq!(snaps.len(), 1);
    assert!(snaps[0].path.join("rust/target/big").is_file());
    assert!(btrfs::is_subvolume(&lane.join("artifacts")));

    // Converted by hand (what `grove convert-build-dirs` does): the next run
    // makes the empty folder a subvolume and snaps the lane without the
    // build output.
    let trashed = build_dirs::move_to_trash(&lane, Path::new("rust/target"), "t").unwrap();
    build_dirs::make_empty_subvolume(&lane, Path::new("rust/target")).unwrap();
    std::fs::write(lane.join("rust/target/new"), "new build").unwrap();
    // Not purged yet: the snap waits (snap.trash_wait_hours).
    run_at(&args, &cx, t0 + time::Duration::hours(1)).unwrap();
    assert_eq!(list_snaps(&work_dir, "lane").len(), 1);
    // What lane-trash-purge does.
    std::fs::remove_dir_all(&trashed).unwrap();
    run_at(&args, &cx, t0 + time::Duration::hours(1)).unwrap();
    let snaps = list_snaps(&work_dir, "lane");
    assert_eq!(snaps.len(), 2);
    let snap = &snaps[1].path;
    assert!(snap.join("work.txt").is_file());
    assert!(!snap.join("rust/target/new").exists());
    assert!(
        !snap
            .join(".grove-trash")
            .join(trashed.file_name().unwrap())
            .exists()
    );

    // Restore recreates the build subvolumes empty.
    let name = snap.file_name().unwrap().to_string_lossy().into_owned();
    std::fs::write(lane.join(".git"), "gitdir: /x\n").unwrap();
    // The snap needs the same .git as the lane: take a fresh one.
    run_at(&args, &cx, t0 + time::Duration::hours(2)).unwrap();
    let snaps = list_snaps(&work_dir, "lane");
    let newest = snaps
        .last()
        .unwrap()
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_ne!(newest, name);
    run_restore(&cx, "lane", &newest, None).unwrap();
    assert!(btrfs::is_subvolume(&lane.join("rust/target")));
    assert!(btrfs::is_subvolume(&lane.join("artifacts")));
    assert!(!lane.join("rust/target/new").exists());
    assert!(lane.join("work.txt").is_file());

    for e in std::fs::read_dir(work_dir.join(".archive"))
        .unwrap()
        .flatten()
    {
        let p = e.path();
        btrfs::delete_subvolume(&p, &[p.join("rust/target"), p.join("artifacts")]).unwrap();
    }
    for s in list_snaps(&work_dir, "lane") {
        btrfs::delete_subvolume(&s.path, &[]).unwrap();
    }
    btrfs::delete_subvolume(&lane, &[lane.join("rust/target"), lane.join("artifacts")]).unwrap();
}

#[test]
fn pacer_spreads_deletes_and_stops_at_the_run_budget() {
    let cfg = SnapConfig {
        thin_batch: Some(2),
        thin_max_batches: Some(3),
        thin_pause_secs: Some(9),
        ..Default::default()
    };
    let mut slept = Vec::new();
    let mut sleep = |d| slept.push(d);
    let mut pacer = Pacer::new(&cfg, &mut sleep);
    let allowed = (0..10).filter(|_| pacer.allow()).count();
    let deferred = pacer.deferred;
    assert_eq!(allowed, 6);
    assert_eq!(deferred, 4);
    assert_eq!(slept, vec![std::time::Duration::from_secs(9); 2]);
}

#[test]
fn the_retention_cut_is_spread_over_runs() {
    let Some(tmp) = crate::git::btrfs::tests::btrfs_scratch() else {
        return;
    };
    let work_dir = tmp.path().to_path_buf();
    let main = work_dir.join("master");
    std::fs::create_dir_all(&main).unwrap();
    let grove_dir = work_dir.join(".grove");
    std::fs::create_dir_all(&grove_dir).unwrap();
    std::fs::write(
        grove_dir.join("config.json"),
        r#"{"schema_version": 1, "snap": {"keep_hourly": 2, "keep_daily": 0,
            "pause_below_gib": 0, "stop_below_gib": 0, "thin_below_gib": 0,
            "thin_batch": 2, "thin_max_batches": 2, "thin_pause_secs": 0}}"#,
    )
    .unwrap();
    let src = work_dir.join("src");
    btrfs::create_subvolume(&src).unwrap();
    // A registered lane that is a plain folder: snapped by fake_snap only.
    let live_dir = work_dir.join("live");
    std::fs::create_dir_all(&live_dir).unwrap();
    Registry::insert_on_disk(&grove_dir, "live".into(), registered(&live_dir)).unwrap();
    let now = datetime!(2026-11-10 12:30 UTC);
    for h in 0..10 {
        fake_snap(&work_dir, &src, "live", now - time::Duration::hours(h));
    }
    let cx = context(&main, &work_dir);
    let args = SnapArgs { dry_run: false };
    btrfs::TEST_FLOOR_GIB.with(|c| c.set(Some(0)));
    // 10 snaps, 2 kept: 8 past the schedule, 4 per run.
    run_at(&args, &cx, now).unwrap();
    assert_eq!(list_snaps(&work_dir, "live").len(), 6);
    run_at(&args, &cx, now).unwrap();
    assert_eq!(list_snaps(&work_dir, "live").len(), 2);
    run_at(&args, &cx, now).unwrap();
    assert_eq!(list_snaps(&work_dir, "live").len(), 2);
    for s in list_snaps(&work_dir, "live") {
        btrfs::delete_subvolume(&s.path, &[]).unwrap();
    }
    btrfs::delete_subvolume(&src, &[]).unwrap();
}

#[test]
fn under_the_pause_line_only_converted_lanes_are_snapped() {
    let Some(tmp) = crate::git::btrfs::tests::btrfs_scratch() else {
        return;
    };
    let work_dir = tmp.path().to_path_buf();
    let main = work_dir.join("master");
    std::fs::create_dir_all(&main).unwrap();
    let grove_dir = work_dir.join(".grove");
    std::fs::create_dir_all(&grove_dir).unwrap();
    // The pause line far above any real free space, the stop line at 0.
    std::fs::write(
        grove_dir.join("config.json"),
        r#"{"schema_version": 1, "build_subvolumes": ["target"],
            "snap": {"pause_below_gib": 100000000, "stop_below_gib": 0, "thin_below_gib": 0}}"#,
    )
    .unwrap();
    let plain = work_dir.join("plain");
    btrfs::create_subvolume(&plain).unwrap();
    std::fs::create_dir(plain.join("target")).unwrap();
    std::fs::write(plain.join("target/o"), "build").unwrap();
    let done = work_dir.join("done");
    btrfs::create_subvolume(&done).unwrap();
    std::fs::write(done.join("src.rs"), "code").unwrap();
    Registry::insert_on_disk(&grove_dir, "plain".into(), registered(&plain)).unwrap();
    Registry::insert_on_disk(&grove_dir, "done".into(), registered(&done)).unwrap();
    let cx = context(&main, &work_dir);
    btrfs::TEST_FLOOR_GIB.with(|c| c.set(Some(0)));
    run_at(
        &SnapArgs { dry_run: false },
        &cx,
        datetime!(2026-11-10 12:00 UTC),
    )
    .unwrap();
    assert!(list_snaps(&work_dir, "plain").is_empty());
    assert_eq!(list_snaps(&work_dir, "done").len(), 1);
    // The converted lane's missing build folder became a subvolume.
    assert!(btrfs::is_subvolume(&done.join("target")));

    for s in list_snaps(&work_dir, "done") {
        btrfs::delete_subvolume(&s.path, &[]).unwrap();
    }
    btrfs::delete_subvolume(&done, &[done.join("target")]).unwrap();
    btrfs::delete_subvolume(&plain, &[]).unwrap();
}

#[test]
fn a_lane_with_unpurged_trash_waits_for_its_snap() {
    let Some(tmp) = crate::git::btrfs::tests::btrfs_scratch() else {
        return;
    };
    let work_dir = tmp.path().to_path_buf();
    let main = work_dir.join("master");
    std::fs::create_dir_all(&main).unwrap();
    let grove_dir = work_dir.join(".grove");
    std::fs::create_dir_all(&grove_dir).unwrap();
    let write_cfg = |wait: u64| {
        std::fs::write(
            grove_dir.join("config.json"),
            format!(
                r#"{{"schema_version": 1, "build_subvolumes": ["target"],
                    "snap": {{"pause_below_gib": 0, "stop_below_gib": 0, "thin_below_gib": 0,
                    "trash_wait_hours": {wait}}}}}"#
            ),
        )
        .unwrap();
    };
    write_cfg(6);
    let lane = work_dir.join("lane");
    btrfs::create_subvolume(&lane).unwrap();
    std::fs::create_dir(lane.join("target")).unwrap();
    std::fs::write(lane.join("target/o"), "old build").unwrap();
    std::fs::write(lane.join("src.rs"), "code").unwrap();
    // What convert-build-dirs does.
    build_dirs::move_to_trash(&lane, Path::new("target"), "t").unwrap();
    build_dirs::make_empty_subvolume(&lane, Path::new("target")).unwrap();
    assert!(pending_trash(&lane).is_some());
    Registry::insert_on_disk(&grove_dir, "lane".into(), registered(&lane)).unwrap();
    let cx = context(&main, &work_dir);
    let args = SnapArgs { dry_run: false };
    btrfs::TEST_FLOOR_GIB.with(|c| c.set(Some(0)));
    let t0 = datetime!(2026-11-10 10:00 UTC);

    // Trash not purged yet: the snap waits.
    run_at(&args, &cx, t0).unwrap();
    assert!(list_snaps(&work_dir, "lane").is_empty());

    // Past the wait (0 h here): snapped anyway, trash included.
    write_cfg(0);
    run_at(&args, &cx, t0 + time::Duration::hours(1)).unwrap();
    assert_eq!(list_snaps(&work_dir, "lane").len(), 1);

    // Purged: the trash folder holds only its .gitignore, no wait.
    write_cfg(6);
    let trash = lane.join(".grove-trash");
    for e in std::fs::read_dir(&trash).unwrap().flatten() {
        if e.file_name() != ".gitignore" {
            std::fs::remove_dir_all(e.path()).unwrap();
        }
    }
    assert!(pending_trash(&lane).is_none());
    std::fs::write(lane.join("src.rs"), "code 2").unwrap();
    run_at(&args, &cx, t0 + time::Duration::hours(2)).unwrap();
    assert_eq!(list_snaps(&work_dir, "lane").len(), 2);

    for s in list_snaps(&work_dir, "lane") {
        btrfs::delete_subvolume(&s.path, &[]).unwrap();
    }
    btrfs::delete_subvolume(&lane, &[lane.join("target")]).unwrap();
}
