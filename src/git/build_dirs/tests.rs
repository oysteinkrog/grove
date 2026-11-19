use super::*;
use crate::git::btrfs::tests::btrfs_scratch;

#[test]
fn jobs_in_lane_matches_cwd_inside_the_lane_only() {
    let json = r#"{"jobs": [
        {"id": "a", "state": "running", "cwd": "/w/lane"},
        {"id": "b", "state": "waiting", "cwd": "/w/lane/rust"},
        {"id": "c", "state": "running", "cwd": "/w/lane-2"},
        {"id": "d", "state": "running"}
    ]}"#;
    let got = jobs_in_lane(json, Path::new("/w/lane")).unwrap();
    assert_eq!(got, vec!["a (running)", "b (waiting)"]);
    assert!(
        jobs_in_lane(r#"{"jobs": []}"#, Path::new("/w/lane"))
            .unwrap()
            .is_empty()
    );
    assert!(jobs_in_lane("not json", Path::new("/w/lane")).is_err());
    assert!(jobs_in_lane(r#"{"x": 1}"#, Path::new("/w/lane")).is_err());
}

#[test]
fn processes_using_reads_cwd_fds_and_maps() {
    let tmp = tempfile::tempdir().unwrap();
    let proc = tmp.path();
    let mk = |pid: &str, comm: &str| {
        let d = proc.join(pid);
        std::fs::create_dir_all(d.join("fd")).unwrap();
        std::fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
        d
    };
    let a = mk("10", "cargo");
    std::os::unix::fs::symlink("/w/lane/rust/target", a.join("cwd")).unwrap();
    let b = mk("11", "rustc");
    std::os::unix::fs::symlink("/w/lane/src", b.join("cwd")).unwrap();
    std::os::unix::fs::symlink("/w/lane/rust/target/debug/.cargo-lock", b.join("fd/3")).unwrap();
    let c = mk("12", "test");
    std::fs::write(
        c.join("maps"),
        "55d0-55e0 r-xp 00000000 00:2a 123                 /w/lane/rust/target/debug/deps/t 1\n\
         7f00-7f10 rw-p 00000000 00:00 0 \n",
    )
    .unwrap();
    let d = mk("13", "fish");
    std::os::unix::fs::symlink("/w/lane", d.join("cwd")).unwrap();
    mk("self", "x");

    let mut got = processes_using(proc, &[PathBuf::from("/w/lane/rust/target")]).unwrap();
    got.sort();
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(got[0].starts_with("10 (cargo): cwd"));
    assert!(got[1].starts_with("11 (rustc): open"));
    assert_eq!(
        got[2],
        "12 (test): mapped /w/lane/rust/target/debug/deps/t 1"
    );
    // A /proc that cannot be read is an error, never "nobody".
    assert!(processes_using(&proc.join("missing"), &[PathBuf::from("/w")]).is_err());
}

#[test]
fn build_folders_become_subvolumes_and_full_ones_go_to_trash() {
    let Some(tmp) = btrfs_scratch() else {
        return;
    };
    let lane = tmp.path().join("lane");
    btrfs::create_subvolume(&lane).unwrap();
    let rels = [
        PathBuf::from("rust/target"),
        PathBuf::from("artifacts"),
        PathBuf::from("BUILD"),
        PathBuf::from("afile"),
    ];
    // rust/target missing, artifacts empty, BUILD full, afile a file.
    std::fs::create_dir(lane.join("artifacts")).unwrap();
    std::fs::create_dir_all(lane.join("BUILD/x")).unwrap();
    std::fs::write(lane.join("BUILD/x/o.obj"), "obj").unwrap();
    std::fs::write(lane.join("afile"), "f").unwrap();

    assert_eq!(state(&lane.join("rust/target")), DirState::Missing);
    assert_eq!(state(&lane.join("artifacts")), DirState::EmptyDir);
    assert_eq!(state(&lane.join("BUILD")), DirState::Full);
    assert_eq!(state(&lane.join("afile")), DirState::Other);
    assert!(make_empty_subvolume(&lane, Path::new("BUILD")).is_err());

    let notes = prepare_new_lane(&lane, &rels, None);
    assert!(btrfs::is_subvolume(&lane.join("rust/target")));
    assert!(btrfs::is_subvolume(&lane.join("artifacts")));
    assert!(btrfs::is_subvolume(&lane.join("BUILD")));
    assert_eq!(state(&lane.join("BUILD")), DirState::Subvolume);
    assert!(
        std::fs::read_dir(lane.join("BUILD"))
            .unwrap()
            .next()
            .is_none()
    );
    assert!(lane.join("afile").is_file());
    let trash = lane.join(TRASH_DIR);
    assert_eq!(
        std::fs::read_to_string(trash.join(".gitignore")).unwrap(),
        "*\n"
    );
    let moved: Vec<_> = std::fs::read_dir(&trash)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("BUILD."))
        .collect();
    assert_eq!(moved.len(), 1);
    assert!(trash.join(&moved[0]).join("x/o.obj").is_file());
    assert!(
        notes.iter().any(|n| n.contains("lane-trash-purge")),
        "{notes:?}"
    );

    // A lane snapshot leaves the build subvolumes out.
    std::fs::write(lane.join("rust/target/big"), "build output").unwrap();
    let snap = tmp.path().join("snap");
    btrfs::snapshot(&lane, &snap, true).unwrap();
    assert_eq!(state(&snap.join("rust/target")), DirState::EmptyDir);

    // A fork with warm_from gets a snapshot of the source's build subvolume.
    let fork = tmp.path().join("fork");
    btrfs::snapshot(&lane, &fork, false).unwrap();
    let notes = prepare_new_lane(&fork, &rels[..2], Some(&lane));
    assert!(btrfs::is_subvolume(&fork.join("rust/target")), "{notes:?}");
    assert_eq!(
        std::fs::read_to_string(fork.join("rust/target/big")).unwrap(),
        "build output"
    );

    // Without it, an empty one.
    let cold = tmp.path().join("cold");
    btrfs::snapshot(&lane, &cold, false).unwrap();
    prepare_new_lane(&cold, &rels[..2], None);
    assert!(btrfs::is_subvolume(&cold.join("rust/target")));
    assert!(!cold.join("rust/target/big").exists());

    // The lane lock: one holder at a time.
    let held = try_lane_lock(tmp.path(), "lane").unwrap();
    assert!(held.is_some());
    assert!(try_lane_lock(tmp.path(), "lane").unwrap().is_none());
    drop(held);
    // A child forked by another test thread may hold a copy of the closed
    // descriptor until its exec; give it a moment.
    let again = (0..100).any(|_| {
        let got = try_lane_lock(tmp.path(), "lane").unwrap().is_some();
        if !got {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        got
    });
    assert!(again);

    for p in [&snap, &fork, &cold, &lane] {
        let nested: Vec<_> = rels[..3].iter().map(|r| p.join(r)).collect();
        btrfs::delete_subvolume(p, &nested).unwrap();
    }
}
