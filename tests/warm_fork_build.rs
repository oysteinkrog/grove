//! `grove fork --warm` must give a fork whose copied build output is still
//! fresh: a cargo build right after the fork compiles nothing.
//!
//! The case that broke: the base checkout has moved on since the source lane
//! was built, so files that differ between the base and the source branch are
//! rewritten by the fork's checkout with a new mtime, and cargo sees them as
//! newer than the copied output.
//!
//! Runs only when `GROVE_BTRFS_TEST_DIR` names a directory on btrfs. One test
//! per binary, because it sets `GROVE_SNAPSHOT` for the whole process.

#[allow(dead_code)]
mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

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

/// Run `cargo build` in `dir` with a private, empty CARGO_HOME, so no user
/// config can put the output or fingerprints anywhere but `dir/target`;
/// returns (seconds, crates compiled).
fn cargo_build(dir: &Path, cargo_home: &Path) -> (f64, Vec<String>) {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let start = Instant::now();
    let target_dir = format!(
        "build.target-dir={:?}",
        dir.join("target").display().to_string()
    );
    let out = Command::new(cargo)
        .args(["build", "--offline", "--config", &target_dir])
        .current_dir(dir)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env_remove("CARGO_MANIFEST_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .env("CARGO_HOME", cargo_home)
        .output()
        .unwrap();
    let secs = start.elapsed().as_secs_f64();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "cargo build in {}: {err}",
        dir.display()
    );
    let compiled = err
        .lines()
        .filter(|l| l.trim_start().starts_with("Compiling"))
        .map(|l| l.trim().to_string())
        .collect();
    (secs, compiled)
}

#[test]
fn a_warm_fork_rebuilds_nothing() {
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
    let tmp = tempfile::tempdir_in(&root).unwrap();
    let event_log = tmp.path().join("events.jsonl");
    // SAFETY: the only test in this binary, set before any grove code runs.
    unsafe {
        std::env::set_var(grove::git::snapshot::SNAPSHOT_ENV, "1");
        std::env::set_var("GROVE_EVENT_LOG", &event_log);
        std::env::set_var("GROVE_JOB_QUEUE_CMD", r#"echo {"jobs":[]}"#);
    }
    grove::events::enable();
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
    std::fs::write(main.join(".gitignore"), "target/\n.scratch/\n.env\n").unwrap();
    std::fs::write(
        main.join("Cargo.toml"),
        "[package]\nname = \"warmcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::create_dir_all(main.join("src")).unwrap();
    std::fs::write(
        main.join("src/lib.rs"),
        "mod other;\npub fn f() -> u32 { other::g() }\n",
    )
    .unwrap();
    std::fs::write(main.join("src/other.rs"), "pub fn g() -> u32 { 1 }\n").unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "one"]);
    git(&main, &["push", "-q", "if", "master"]);
    std::fs::create_dir_all(work_dir.join(".grove")).unwrap();
    std::fs::write(
        work_dir.join(".grove/config.json"),
        r#"{"schema_version": 1, "build_subvolumes": ["target"]}"#,
    )
    .unwrap();
    let lane = |tag: &str| work_dir.join(".scratch").join(tag);

    grove::cli::new::run(
        &grove::cli::new::NewArgs {
            tag: "src".to_string(),
            issue: None,
            branch: None,
            base: None,
            no_fetch: true,
            ephemeral: true,
            ttl: None,
        },
        &context(&main, &work_dir),
    )
    .unwrap();
    let src = lane("src");
    let cargo_home = tmp.path().join("cargo-home");
    std::fs::create_dir_all(&cargo_home).unwrap();
    let (cold, compiled) = cargo_build(&src, &cargo_home);
    assert_eq!(compiled.len(), 1, "{compiled:?}");
    eprintln!("source lane cold build: {cold:.2} s");
    std::fs::write(src.join(".env"), "SECRET=local\n").unwrap();
    std::fs::write(src.join("notes.txt"), "untracked\n").unwrap();

    // The base moves on: master changes a source file the lane still has
    // at its old content.
    std::fs::write(main.join("src/other.rs"), "pub fn g() -> u32 { 2 }\n").unwrap();
    git(&main, &["commit", "-q", "-am", "two"]);
    git(&main, &["push", "-q", "if", "master"]);
    git(&main, &["fetch", "-q", "if"]);

    grove::cli::fork::run(
        &grove::cli::fork::ForkArgs {
            positionals: vec!["src".to_string(), "hot".to_string()],
            issue: None,
            branch: None,
            no_fetch: true,
            ephemeral: true,
            ttl: None,
            copy_source: false,
            warm: true,
        },
        &context(&main, &work_dir),
    )
    .unwrap();
    let hot = lane("hot");
    assert_eq!(
        std::fs::read_to_string(hot.join("src/other.rs")).unwrap(),
        "pub fn g() -> u32 { 1 }\n"
    );
    assert_eq!(git(&hot, &["status", "--porcelain"]), "");
    assert!(
        !hot.join(".env").exists(),
        "--warm copies build output only, not the source's other ignored files"
    );
    assert!(
        !hot.join("notes.txt").exists(),
        "untracked files stay behind"
    );
    // The output is really in the fork's own target, not in a shared cache.
    assert!(btrfs::is_subvolume(&hot.join("target")));
    assert!(hot.join("target/debug/libwarmcrate.rlib").is_file());
    let (warm, compiled) = cargo_build(&hot, &cargo_home);
    eprintln!("warm fork build: {warm:.2} s, compiled {compiled:?}");
    assert!(
        compiled.is_empty(),
        "a warm fork recompiled {compiled:?}: its sources look newer than the copied output"
    );
    let last_event = || {
        let text = std::fs::read_to_string(&event_log).unwrap();
        serde_json::from_str::<serde_json::Value>(text.lines().last().unwrap()).unwrap()
    };
    let event = last_event();
    assert_eq!(event["op"], "fork");
    assert_eq!(event["copy"], "snapshot");
    assert!(event.get("fallback").is_none());

    // When grove cannot tell whether a build runs in the source, the fork
    // starts cold: an empty target subvolume.
    // SAFETY: the only test in this binary; no other thread reads it now.
    unsafe { std::env::set_var("GROVE_JOB_QUEUE_CMD", "false") };
    grove::cli::fork::run(
        &grove::cli::fork::ForkArgs {
            positionals: vec!["src".to_string(), "unsure".to_string()],
            issue: None,
            branch: None,
            no_fetch: true,
            ephemeral: true,
            ttl: None,
            copy_source: false,
            warm: true,
        },
        &context(&main, &work_dir),
    )
    .unwrap();
    let unsure = lane("unsure").join("target");
    assert!(btrfs::is_subvolume(&unsure));
    assert!(std::fs::read_dir(&unsure).unwrap().next().is_none());
    // SAFETY: as above.
    unsafe { std::env::set_var("GROVE_JOB_QUEUE_CMD", r#"echo {"jobs":[]}"#) };

    // A base grove cannot use: the lane falls back, and its event says why.
    let base = grove::git::base::base_path(&work_dir);
    std::fs::write(base.join("notes.txt"), "someone's work\n").unwrap();
    grove::cli::new::run(
        &grove::cli::new::NewArgs {
            tag: "plain".to_string(),
            issue: None,
            branch: None,
            base: None,
            no_fetch: true,
            ephemeral: true,
            ttl: None,
        },
        &context(&main, &work_dir),
    )
    .unwrap();
    let event = last_event();
    assert_eq!(event["op"], "new");
    assert_ne!(event["copy"], "snapshot");
    let why = event["fallback"].as_str().unwrap_or_default();
    assert!(why.contains("notes.txt"), "fallback reason: {why}");
    let fallback_log = std::fs::read_to_string(tmp.path().join("fallback.log")).unwrap();
    assert_eq!(fallback_log.lines().count(), 1, "{fallback_log}");
    let fields: Vec<&str> = fallback_log.trim_end().split('\t').collect();
    assert_eq!(fields[1], "plain");
    assert!(fields[3].contains("notes.txt"));
}
