//! `grove convert-build-dirs <tag>`: turn one lane's build folders into
//! nested subvolumes, once.
//!
//! A lane made before `build_subvolumes` was set has its build folders as
//! plain folders. `grove snap` still snaps such a lane, but each snap pins
//! that hour's build output, and below `snap.pause_below_gib` it is not
//! snapped at all. This converts one lane:
//!
//! 1. Refuses when another grove command holds the lane lock, when a jobd
//!    job (waiting or running) has its working directory in the lane, or
//!    when a process uses anything under a build folder (working directory,
//!    open or mapped file, executable). A build that writes into a folder
//!    while it moves would lose its output.
//! 2. Moves each plain build folder into the lane's `.grove-trash` (a
//!    rename inside the lane's subvolume: instant, no file touched), and
//!    makes an empty subvolume in its place. Missing or empty folders just
//!    become subvolumes.
//! 3. Prints the `lane-trash-purge` command that deletes the old output
//!    slowly. Nothing is deleted here.
//!
//! The next build in the lane starts cold.

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};

use crate::git::btrfs;
use crate::git::build_dirs::{self, DirState};
use crate::repo::RepoContext;

pub struct ConvertArgs {
    pub tag: String,
    pub dry_run: bool,
    /// Do not ask jobd for jobs in the lane (for machines without jobd).
    pub skip_job_check: bool,
}

pub fn run(args: &ConvertArgs, cx: &RepoContext) -> Result<()> {
    run_with(args, cx, Path::new("/proc"), build_dirs::read_job_queue)
}

/// [`run`] with the `/proc` directory and the job queue reader passed in.
pub fn run_with(
    args: &ConvertArgs,
    cx: &RepoContext,
    proc: &Path,
    queue: impl Fn() -> Result<String, String>,
) -> Result<()> {
    let work_dir = &cx.resolved.work_dir;
    let tag = &args.tag;
    let (build, _) = crate::config::repo::lane_layout(work_dir).map_err(|e| anyhow!("{e}"))?;
    if build.is_empty() {
        bail!(
            "no build_subvolumes in {}; nothing to convert",
            work_dir.join(".grove").join("config.json").display()
        );
    }
    let project = cx
        .registry
        .projects
        .get(tag)
        .ok_or_else(|| anyhow!("'{tag}' is not registered"))?;
    let lane = project
        .path
        .canonicalize()
        .unwrap_or_else(|_| project.path.clone());
    if !btrfs::is_own_subvolume(&lane) {
        bail!(
            "{} is not a btrfs subvolume owned by you; only snapshot lanes have build subvolumes",
            lane.display()
        );
    }

    // Both locks first, so the plan below cannot be stale: another
    // conversion of this lane may just have finished.
    let lane_lock = if args.dry_run {
        None
    } else {
        let Some(lock) = build_dirs::try_lane_lock(work_dir, tag)? else {
            bail!("another grove command holds the lane lock of '{tag}'; try again later");
        };
        let machine = crate::machine_lock::MachineLock::acquire("convert", tag)
            .map_err(|e| anyhow!("{e}"))?;
        Some((lock, machine))
    };

    let mut todo: Vec<(&PathBuf, DirState)> = Vec::new();
    for rel in &build {
        match build_dirs::state(&lane.join(rel)) {
            DirState::Subvolume => println!("{}: already a subvolume", rel.display()),
            DirState::Other => bail!(
                "{} is not a folder; move it away first",
                lane.join(rel).display()
            ),
            s => todo.push((rel, s)),
        }
    }
    if todo.is_empty() {
        println!("{tag}: nothing to convert");
        return Ok(());
    }
    if args.dry_run {
        for (rel, s) in &todo {
            let what = if *s == DirState::Full {
                "move to the lane's trash folder, then make an empty subvolume"
            } else {
                "make an empty subvolume"
            };
            println!("would {what}: {}", lane.join(rel).display());
        }
        return Ok(());
    }

    if !args.skip_job_check {
        let text = queue()
            .map_err(|e| anyhow!("{e}; pass --skip-job-check if this machine has no jobd"))?;
        let jobs = build_dirs::jobs_in_lane(&text, &lane).map_err(|e| anyhow!("{e}"))?;
        if !jobs.is_empty() {
            bail!(
                "jobd jobs use '{tag}': {}; convert it when they are done",
                jobs.join(", ")
            );
        }
    }
    let paths: Vec<PathBuf> = todo.iter().map(|(rel, _)| lane.join(rel)).collect();
    let users = build_dirs::processes_using(proc, &paths).map_err(|e| anyhow!("{e}"))?;
    if !users.is_empty() {
        bail!(
            "processes use the build folders of '{tag}':\n  {}\nconvert it when they are done",
            users.join("\n  ")
        );
    }

    let stamp = build_dirs::stamp_now();
    let mut trashed = false;
    for (rel, s) in todo {
        if s == DirState::Full {
            let to = build_dirs::move_to_trash(&lane, rel, &stamp).map_err(|e| anyhow!("{e}"))?;
            println!("moved {} to {}", lane.join(rel).display(), to.display());
            trashed = true;
        }
        build_dirs::make_empty_subvolume(&lane, rel).map_err(|e| anyhow!("{e}"))?;
        println!("made {} an empty subvolume", lane.join(rel).display());
    }
    if trashed {
        println!(
            "The old build output is in {}. Delete it slowly with:\n  {}",
            lane.join(crate::config::repo::TRASH_DIR).display(),
            build_dirs::purge_hint(&lane)
        );
    }
    drop(lane_lock);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::global::ReposManifest;
    use crate::registry::{Project, Registry};

    fn context(work_dir: &Path) -> RepoContext {
        RepoContext {
            id: "t".into(),
            global: ReposManifest::default(),
            resolved: crate::config::ResolvedConfig {
                main_repo: work_dir.join("master"),
                work_dir: work_dir.to_path_buf(),
                dir_prefix: String::new(),
                upstream_remote: "if".into(),
                fork_remote: "if".into(),
                default_base: "main".into(),
                issue_prefix: None,
                launch: None,
            },
            registry: Registry::load(&work_dir.join(".grove")).unwrap(),
        }
    }

    #[test]
    fn converts_one_lane_and_refuses_while_it_is_busy() {
        let Some(tmp) = crate::git::btrfs::tests::btrfs_scratch() else {
            return;
        };
        let work_dir = tmp.path().canonicalize().unwrap();
        let grove_dir = work_dir.join(".grove");
        std::fs::create_dir_all(&grove_dir).unwrap();
        std::fs::write(
            grove_dir.join("config.json"),
            r#"{"schema_version": 1, "build_subvolumes": ["rust/target", "artifacts", "BUILD"]}"#,
        )
        .unwrap();
        let lane = work_dir.join("lane");
        btrfs::create_subvolume(&lane).unwrap();
        std::fs::create_dir_all(lane.join("rust/target/debug")).unwrap();
        std::fs::write(lane.join("rust/target/debug/app"), "binary").unwrap();
        std::fs::create_dir(lane.join("artifacts")).unwrap();
        let project = Project {
            path: lane.clone(),
            branch: "b".into(),
            base: "main".into(),
            created: time::OffsetDateTime::now_utc(),
            issue: None,
            frozen: false,
            expires_at: None,
            owner: None,
        };
        Registry::insert_on_disk(&grove_dir, "lane".into(), project).unwrap();
        let cx = context(&work_dir);
        let proc = tmp.path().join("fakeproc");
        std::fs::create_dir_all(&proc).unwrap();
        let args = |dry_run| ConvertArgs {
            tag: "lane".into(),
            dry_run,
            skip_job_check: false,
        };
        let no_jobs = || Ok(r#"{"jobs": []}"#.to_string());
        let unchanged = |lane: &Path| {
            assert!(lane.join("rust/target/debug/app").is_file());
            assert!(!btrfs::is_subvolume(&lane.join("artifacts")));
        };

        // A flock is held until every copy of its file descriptor is closed,
        // and a child that another test thread forks holds a copy until it
        // runs exec. So a lane lock the last call just released can still
        // read as held for a moment: retry a call that fails on it.
        let run = |queue: &dyn Fn() -> Result<String, String>| {
            for _ in 0..100 {
                match run_with(&args(false), &cx, &proc, queue) {
                    Err(e) if e.to_string().contains("lane lock") => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    other => return other,
                }
            }
            panic!("lane lock still held after 2 s");
        };

        // Dry run: nothing changes.
        run_with(&args(true), &cx, &proc, no_jobs).unwrap();
        unchanged(&lane);

        // A jobd job in the lane.
        let job = format!(
            r#"{{"jobs": [{{"id": "j1", "state": "running", "cwd": "{}"}}]}}"#,
            lane.join("rust").display()
        );
        let err = run(&|| Ok(job.clone())).unwrap_err();
        assert!(err.to_string().contains("j1"), "{err}");
        unchanged(&lane);
        // jobd cannot be asked.
        let err = run(&|| Err("no jobd".into())).unwrap_err();
        assert!(err.to_string().contains("no jobd"), "{err}");
        unchanged(&lane);

        // A process works in a build folder.
        let pid = proc.join("4242");
        std::fs::create_dir_all(pid.join("fd")).unwrap();
        std::fs::write(pid.join("comm"), "cargo\n").unwrap();
        std::os::unix::fs::symlink(lane.join("rust/target/debug"), pid.join("cwd")).unwrap();
        let err = run(&no_jobs).unwrap_err();
        assert!(err.to_string().contains("4242 (cargo)"), "{err}");
        unchanged(&lane);
        std::fs::remove_file(pid.join("cwd")).unwrap();

        // Another grove command holds the lane lock.
        let mut held = None;
        for _ in 0..100 {
            held = build_dirs::try_lane_lock(&work_dir, "lane").unwrap();
            if held.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(held.is_some());
        let err = run_with(&args(false), &cx, &proc, no_jobs).unwrap_err();
        assert!(err.to_string().contains("lane lock"), "{err}");
        unchanged(&lane);
        drop(held);

        run(&no_jobs).unwrap();
        for rel in ["rust/target", "artifacts", "BUILD"] {
            assert!(btrfs::is_subvolume(&lane.join(rel)), "{rel}");
            assert!(std::fs::read_dir(lane.join(rel)).unwrap().next().is_none());
        }
        let trash = lane.join(crate::config::repo::TRASH_DIR);
        let old: Vec<_> = std::fs::read_dir(&trash)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("rust_target.")
            })
            .collect();
        assert_eq!(old.len(), 1);
        assert!(old[0].join("debug/app").is_file());

        // Twice is a no-op.
        run(&no_jobs).unwrap();

        let nested: Vec<_> = ["rust/target", "artifacts", "BUILD"]
            .iter()
            .map(|r| lane.join(r))
            .collect();
        btrfs::delete_subvolume(&lane, &nested).unwrap();
    }
}
