pub mod adopt;
pub mod cd;
pub mod completions;
pub mod convert;
pub mod done;
pub mod fork;
pub mod freeze;
pub mod gc;
pub mod launch;
pub mod list;
pub mod new;
pub mod path;
pub mod rename;
pub mod repo;
pub mod snap;
pub mod status;
pub mod who;

use clap::Parser;
use clap_complete::Shell;

const LONG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("GROVE_GIT_SHA"),
    " ",
    env!("GROVE_BUILD_DATE"),
    ")"
);

#[derive(Parser, Debug)]
#[command(
    name = "grove",
    version,
    long_version = LONG_VERSION,
    about = "Fast multi-repo git-worktree manager"
)]
pub struct Cli {
    /// Increase log verbosity (-v = INFO, -vv = DEBUG, -vvv = TRACE)
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,

    /// Operate on this specific repo (overrides cwd-based detection)
    #[arg(long, global = true)]
    pub repo: Option<String>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(clap::Subcommand, Debug)]
pub enum SnapCmd {
    /// List the snaps of a lane, oldest first
    List { tag: String },
    /// Restore a lane, or one file of it, from a snap. The current lane or
    /// file is moved aside first, never overwritten.
    Restore {
        tag: String,
        /// The snap's name (its UTC time) as `grove snap list` prints it
        snap: String,
        /// One file, relative to the lane, instead of the whole lane
        #[arg(long)]
        file: Option<std::path::PathBuf>,
    },
}

#[derive(clap::Subcommand, Debug)]
pub enum Command {
    /// Create a new worktree project
    New {
        tag: String,
        #[arg(long)]
        issue: Option<u32>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        no_fetch: bool,
        /// Place the worktree under `.scratch/` and record a TTL-based expiry
        /// instead of a durable top-level project.
        #[arg(long)]
        ephemeral: bool,
        /// TTL for `--ephemeral` (e.g. `14d`, `48h`, `30m`). Defaults to 14d.
        /// Has no effect without `--ephemeral`.
        #[arg(long)]
        ttl: Option<String>,
    },
    /// Fork an existing project's branch into a new worktree
    Fork {
        positionals: Vec<String>,
        #[arg(long)]
        issue: Option<u32>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        no_fetch: bool,
        /// Place the worktree under `.scratch/` and record a TTL-based expiry
        /// instead of a durable top-level project.
        #[arg(long)]
        ephemeral: bool,
        /// TTL for `--ephemeral` (e.g. `14d`, `48h`, `30m`). Defaults to 14d.
        /// Has no effect without `--ephemeral`.
        #[arg(long)]
        ttl: Option<String>,
        /// Copy the whole source lane, build output included, instead of the
        /// clean base. Slow on large lanes and heavy on the filesystem.
        #[arg(long)]
        copy_source: bool,
        /// Start with the source lane's build output: a snapshot of each of
        /// its build subvolumes (`build_subvolumes` in .grove/config.json).
        /// Without it the fork's build folders start empty. When the source
        /// lane is a subvolume, the fork is a snapshot of it (as with
        /// --copy-source), so source files keep their times and the copied
        /// output stays fresh.
        #[arg(long)]
        warm: bool,
    },
    /// List all projects
    List {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        short: bool,
        #[arg(long)]
        json: bool,
        /// Skip git status scans entirely
        #[arg(long)]
        no_status: bool,
        /// Ignore cached status and rescan every project
        #[arg(long)]
        refresh: bool,
    },
    /// Show git status for projects
    Status {
        tags: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// Print the path to a project worktree
    Path { tag: String },
    /// Change directory to a project worktree (prints path for shell integration)
    Cd { tag: String },
    /// Import an existing worktree into the registry
    Adopt {
        tag: String,
        path: std::path::PathBuf,
        #[arg(long)]
        move_dir: bool,
        #[arg(long)]
        issue: Option<u32>,
        #[arg(long)]
        base: Option<String>,
    },
    /// Rename a project
    Rename {
        old: String,
        new: String,
        #[arg(long)]
        no_move: bool,
    },
    /// Read-only snapshots of lanes that are btrfs subvolumes (for a timer)
    Snap {
        #[command(subcommand)]
        cmd: Option<SnapCmd>,
        /// Print what would be snapped and deleted, change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Make one lane's build folders nested subvolumes, so its snaps leave
    /// build output out. Old build output moves to the lane's .grove-trash.
    ConvertBuildDirs {
        tag: String,
        /// Print what would change, change nothing
        #[arg(long)]
        dry_run: bool,
        /// Do not ask jobd for jobs in the lane (machines without jobd)
        #[arg(long)]
        skip_job_check: bool,
    },
    /// Exclude a project from grove launch
    Freeze { tag: String },
    /// Re-include a frozen project in grove launch
    Thaw { tag: String },
    /// Manage repo configuration
    Repo {
        #[command(subcommand)]
        cmd: RepoCmd,
    },
    /// Launch terminal tabs with Claude Code for projects
    Launch {
        #[arg(long)]
        only: Option<Vec<String>>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        no_claude: bool,
    },
    /// Remove a worktree project (defaults to the current directory's worktree)
    Done {
        tag: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        keep_local: bool,
        #[arg(long)]
        keep_remote: bool,
    },
    /// Audit the work_dir and clean up what is safe to remove
    Gc {
        /// Report what would change and stop.
        #[arg(long)]
        dry_run: bool,
        /// Apply the bookkeeping categories (1, 4, 5, 6) without asking.
        #[arg(long)]
        yes: bool,
    },
    /// Show which Claude Code session owns a worktree and whether it is alive
    Who {
        /// A project tag or a worktree path. Omit to list every worktree.
        target: Option<String>,
    },
    /// Generate shell completion scripts
    #[command(hide = true, name = "__completions")]
    Completions { shell: Shell },
}

#[derive(clap::Subcommand, Debug)]
pub enum RepoCmd {
    /// Print the work_dir of the current or default repo
    Path {
        #[arg(long)]
        default: bool,
    },
    /// Add a repo to repos.json
    Add {
        path: std::path::PathBuf,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        issue_prefix: Option<String>,
        #[arg(long)]
        upstream: Option<String>,
        #[arg(long)]
        fork: Option<String>,
        #[arg(long)]
        default_base: Option<String>,
        #[arg(long = "default")]
        make_default: bool,
    },
    /// List configured repos
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show full details for one repo
    Show { id: String },
    /// Remove a repo from repos.json
    Remove {
        id: String,
        #[arg(long)]
        force: bool,
    },
    /// Set the default_repo in repos.json
    Default { id: String },
}
