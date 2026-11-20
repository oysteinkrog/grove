//! Build subvolumes in snapshot lanes: `grove new`, `grove fork` (cold,
//! `--copy-source`, `--warm`) and `grove done` with `build_subvolumes` set.
//!
//! Runs only when `GROVE_BTRFS_TEST_DIR` names a directory on btrfs; the
//! work dir and every subvolume go there. One test per binary, because it
//! sets `GROVE_SNAPSHOT` for the whole process.

#[allow(dead_code)]
mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use grove::config::global::{RepoEntry, ReposManifest};
use grove::git::btrfs;
use grove::registry::Registry;
use grove::repo::RepoContext;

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

fn context(main: &Path, work_dir: &Path) -> RepoContext {
    let entry = RepoEntry {
        main_repo: main.to_path_buf(),
        work_dir: work_dir.to_path_buf(),
        dir_prefix: String::new(),
        upstream_remote: "if".to_string(),
        fork_remote: "if".to_string(),
        default_base: "master".to_string(),
        issue_prefix: None,
        launch: None,
    };
    let mut repos = BTreeMap::new();
    repos.insert("test".to_string(), entry);
    let grove_dir = work_dir.join(".grove");
    std::fs::create_dir_all(&grove_dir).unwrap();
    RepoContext {
        id: "test".to_string(),
        global: ReposManifest {
            schema_version: 1,
            default_repo: Some("test".to_string()),
            repos,
        },
        resolved: grove::config::ResolvedConfig {
            main_repo: main.to_path_buf(),
            work_dir: work_dir.to_path_buf(),
            dir_prefix: String::new(),
            upstream_remote: "if".to_string(),
            fork_remote: "if".to_string(),
            default_base: "master".to_string(),
            issue_prefix: None,
            launch: None,
        },
        registry: Registry::load(&grove_dir).unwrap(),
    }
}

fn new_lane(main: &Path, work_dir: &Path, tag: &str) {
    grove::cli::new::run(
        &grove::cli::new::NewArgs {
            tag: tag.to_string(),
            issue: None,
            branch: None,
            base: None,
            no_fetch: true,
            ephemeral: true,
            ttl: None,
        },
        &context(main, work_dir),
    )
    .unwrap();
}

fn fork(main: &Path, work_dir: &Path, src: &str, tag: &str, copy_source: bool, warm: bool) {
    grove::cli::fork::run(
        &grove::cli::fork::ForkArgs {
            positionals: vec![src.to_string(), tag.to_string()],
            issue: None,
            branch: None,
            no_fetch: true,
            ephemeral: true,
            ttl: None,
            copy_source,
            warm,
        },
        &context(main, work_dir),
    )
    .unwrap();
}

#[test]
fn build_folders_are_subvolumes_in_new_and_forked_lanes() {
    common::isolate_machine_lock();
    let Some(root) = std::env::var_os("GROVE_BTRFS_TEST_DIR").map(PathBuf::from) else {
        eprintln!("skipping: GROVE_BTRFS_TEST_DIR is not set");
        return;
    };
    std::fs::create_dir_all(&root).unwrap();
    if !btrfs::is_btrfs(&root) {
        eprintln!("skipping: {} is not on btrfs", root.display());
        return;
    }
    // SAFETY: the only test in this binary, set before any grove code runs.
    unsafe {
        std::env::set_var(grove::git::snapshot::SNAPSHOT_ENV, "1");
        std::env::set_var("GROVE_JOB_QUEUE_CMD", r#"echo {"jobs":[]}"#);
    }

    let tmp = tempfile::tempdir_in(&root).unwrap();
    let bare = tmp.path().join("bare.git");
    let main = tmp.path().join("master");
    let work_dir = tmp.path().to_path_buf();
    Command::new("git")
        .args(["init", "-q", "--bare", "-b", "master"])
        .arg(&bare)
        .status()
        .unwrap();
    Command::new("git")
        .args(["clone", "-q", "-o", "if"])
        .arg(&bare)
        .arg(&main)
        .status()
        .unwrap();
    git(&main, &["config", "user.email", "t@example.com"]);
    git(&main, &["config", "user.name", "t"]);
    std::fs::write(main.join(".gitignore"), "build/\n.scratch/\nout/\n").unwrap();
    std::fs::write(main.join("a.txt"), "one\n").unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "one"]);
    git(&main, &["push", "-q", "if", "master"]);
    std::fs::create_dir_all(work_dir.join(".grove")).unwrap();
    std::fs::write(
        work_dir.join(".grove/config.json"),
        r#"{"schema_version": 1, "build_subvolumes": ["build", "out/bin"]}"#,
    )
    .unwrap();
    let lane = |tag: &str| work_dir.join(".scratch").join(tag);
    let empty_subvol =
        |p: &Path| btrfs::is_subvolume(p) && std::fs::read_dir(p).unwrap().next().is_none();

    new_lane(&main, &work_dir, "lane1");
    let lane1 = lane("lane1");
    assert!(btrfs::is_subvolume(&lane1));
    assert!(empty_subvol(&lane1.join("build")));
    assert!(empty_subvol(&lane1.join("out/bin")));
    assert_eq!(git(&lane1, &["status", "--porcelain"]), "");
    std::fs::write(lane1.join("build/out.bin"), "object\n").unwrap();

    // Default fork (from the base): empty build subvolumes.
    fork(&main, &work_dir, "lane1", "cold", false, false);
    assert!(empty_subvol(&lane("cold").join("build")));

    // --copy-source without --warm: the snapshot's placeholder becomes an
    // empty subvolume.
    fork(&main, &work_dir, "lane1", "copy", true, false);
    assert!(empty_subvol(&lane("copy").join("build")));

    // --warm: a snapshot of the source's build subvolume.
    fork(&main, &work_dir, "lane1", "hot", false, true);
    let hot = lane("hot");
    assert!(btrfs::is_subvolume(&hot.join("build")));
    assert_eq!(
        std::fs::read_to_string(hot.join("build/out.bin")).unwrap(),
        "object\n"
    );
    assert!(empty_subvol(&hot.join("out/bin")));
    fork(&main, &work_dir, "lane1", "hot2", true, true);
    assert!(lane("hot2").join("build/out.bin").is_file());
    assert_eq!(git(&hot, &["status", "--porcelain"]), "");

    // done deletes a lane with a full build subvolume on the fast path: a
    // directory the user cannot write inside it proves no file was unlinked.
    if btrfs::rm_allowed(&work_dir) {
        use std::os::unix::fs::PermissionsExt;
        let ro = hot.join("build/ro");
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::write(ro.join("x.o"), "x").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        grove::cli::done::run(
            &grove::cli::done::DoneArgs {
                tag: Some("hot".to_string()),
                force: true,
                keep_local: true,
                keep_remote: true,
            },
            &context(&main, &work_dir),
        )
        .unwrap();
        assert!(!hot.exists());
    } else {
        eprintln!("user_subvol_rm_allowed is not set: fast done not tested");
    }
}
