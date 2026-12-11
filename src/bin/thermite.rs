use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use thermite::cache;
use thermite::commands::backport::state::BackportStep;
use thermite::commands::resolve::{self, BackportFlags};
use thermite::commands::tarball::TarballTarget;
#[cfg(feature = "tui")]
use thermite::commands::tui;
use thermite::commands::{backport, build, lintian, ppa, tarball, update, version};
use thermite::error::{Result, ThermiteError};
use thermite::shell;
use thermite::types::params::{CacheMode, TarballAction, TarballParams, UpdateParams};

/// thermite — Ubuntu Rust toolchain packaging tool.
#[derive(Debug, Parser)]
#[command(name = "thermite", version, about)]
struct Cli {
    /// Increase output verbosity.
    ///
    /// Pass once (-v) to print each external command before it runs.
    /// Pass twice (-vv) to also show a concise explanation with documentation
    /// links at the start of every phase.
    #[arg(short = 'v', long, action = ArgAction::Count, global = true)]
    verbose: u8,

    /// How to use the persistent Launchpad archive result cache
    /// (~/.cache/canonical/thermite/launchpad/).
    #[arg(
        long,
        global = true,
        value_enum,
        ignore_case = true,
        default_value = "on"
    )]
    cache: CacheMode,

    /// Approve irreversible operations (PPA creation, `dput`, `git push`)
    /// without asking. Required for those steps when stdin is not a terminal.
    #[arg(short = 'y', long, global = true)]
    yes: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Package a new upstream Rust toolchain release for Ubuntu.
    Update {
        /// Full Rust version being packaged, in X.Y.Z format (e.g. 1.85.1).
        #[arg(short = 'u', long)]
        rust_update_version: String,

        /// Full Rust version being replaced, in X.Y.Z format (e.g. 1.84.0).
        #[arg(short = 'o', long)]
        rust_old_version: String,

        /// Target Ubuntu release adjective (e.g. noble).
        #[arg(short = 'r', long)]
        release: String,

        /// Launchpad username (also used as personal Git remote name).
        #[arg(short = 'l', long)]
        lpuser: String,

        /// Launchpad bug ID number for this work (digits only).
        #[arg(short = 'b', long)]
        lp_bug_number: String,

        /// Local Git remote name for the Foundations rustc repository.
        #[arg(short = 'g', long, default_value = "foundations")]
        git_remote: String,

        /// Path to the root of the Debian source package (defaults to the
        /// current working directory).
        #[arg(short = 'd', long)]
        repo_dir: Option<PathBuf>,
    },

    /// Backport an existing Rust toolchain package to an older Ubuntu release.
    ///
    /// With no subcommand this runs the full interactive workflow. Use
    /// `start`/`next` to step through it, or any step name (`stage0`,
    /// `staging`, `compat`, …) to run just that step.
    #[command(args_conflicts_with_subcommands = true)]
    Backport {
        #[command(subcommand)]
        command: Option<Box<BackportCommands>>,

        #[command(flatten)]
        args: BackportArgs,
    },

    /// Build the package locally with sbuild.
    Build {
        /// Target Ubuntu release adjective (inferred from debian/changelog
        /// when omitted).
        #[arg(short = 'r', long)]
        release: Option<String>,

        /// Additional PPA to add as an sbuild repository (owner/name).
        /// Repeatable.
        #[arg(long)]
        extra_ppa: Vec<String>,

        /// Do not add the default staging (and stage0 seed) repositories.
        #[arg(long)]
        no_extra_ppas: bool,

        /// Stage0 seed PPA providing the bootstrap compiler (owner/name).
        #[arg(long)]
        stage0_ppa: Option<String>,

        /// After an interactive build failure, offer to retry.
        #[arg(long)]
        retry: bool,

        /// Path to the root of the Debian source package (defaults to the
        /// current working directory).
        #[arg(short = 'd', long)]
        repo_dir: Option<PathBuf>,
    },

    /// Build the installable source package (dpkg-buildpackage -S).
    Source {
        /// Skip the quilt reset and artifact cleanup before building.
        #[arg(long)]
        no_clean: bool,

        /// Path to the root of the Debian source package (defaults to the
        /// current working directory).
        #[arg(short = 'd', long)]
        repo_dir: Option<PathBuf>,
    },

    /// Run lintian over the source package.
    Lintian {
        /// Path to the root of the Debian source package (defaults to the
        /// current working directory).
        #[arg(short = 'd', long)]
        repo_dir: Option<PathBuf>,
    },

    /// Upload a `~ppaN` development build to your personal Launchpad PPA.
    Ppa {
        /// Launchpad username (defaults to $LPUSER or the active session).
        #[arg(short = 'l', long)]
        lpuser: Option<String>,

        /// Target Ubuntu release adjective (inferred from debian/changelog
        /// when omitted).
        #[arg(short = 'r', long)]
        release: Option<String>,

        /// PPA name under your Launchpad user (defaults to
        /// `rustc-X.Y-<release>`).
        #[arg(long)]
        ppa_name: Option<String>,

        /// Stage0 seed PPA providing the bootstrap compiler (owner/name).
        #[arg(long)]
        stage0_ppa: Option<String>,

        /// Print what would be uploaded without creating the PPA or uploading.
        #[arg(long)]
        dry_run: bool,

        /// Path to the root of the Debian source package (defaults to the
        /// current working directory).
        #[arg(short = 'd', long)]
        repo_dir: Option<PathBuf>,
    },

    /// Parse, explain, format, or bump Ubuntu rustc package version strings.
    Version {
        #[command(subcommand)]
        subcommand: VersionCommands,
    },

    /// Download or regenerate the orig and orig-vendor source tarballs.
    Tarball {
        #[command(subcommand)]
        action: TarballCommands,
    },

    /// Interactive terminal UI over the packaging commands.
    #[cfg(feature = "tui")]
    Tui {
        /// Path to the root of the Debian source package (defaults to the
        /// current working directory).
        #[arg(short = 'd', long)]
        repo_dir: Option<PathBuf>,

        /// Border/visual style: accessible (no borders, screen-reader
        /// friendly), ascii (plain + - |), or polished (rounded Unicode).
        /// Defaults to auto-detection from the environment.
        #[arg(short, long, value_enum, default_value = None)]
        style: Option<TuiStyleArg>,
    },
}

/// Progressive backport parameters.
///
/// Every value is optional: missing values are inferred from an active
/// workflow, the repository, `$LPUSER`, or an interactive prompt.
#[derive(Debug, Default, Clone, Args)]
struct BackportArgs {
    /// Full Rust version to backport, in X.Y.Z format (e.g. 1.85.0).
    #[arg(short = 'u', long)]
    rust_version: Option<String>,

    /// Ubuntu release to backport FROM (e.g. noble, or 'devel' for the
    /// current Ubuntu development release).
    #[arg(short = 's', long)]
    source_release: Option<String>,

    /// Ubuntu release to backport TO (e.g. jammy).
    #[arg(short = 'r', long)]
    release: Option<String>,

    /// Launchpad username (also used as personal Git remote name).
    #[arg(short = 'l', long)]
    lpuser: Option<String>,

    /// Launchpad bug ID number for this backport (digits only).
    /// Omit for proactive backports that have no associated bug.
    #[arg(short = 'b', long)]
    lp_bug_number: Option<String>,

    /// Local Git remote name for the Foundations rustc repository.
    #[arg(short = 'g', long)]
    git_remote: Option<String>,

    /// Path to the root of the Debian source package (defaults to the
    /// current working directory).
    #[arg(short = 'd', long)]
    repo_dir: Option<PathBuf>,

    /// Perform a dry run: skip all hard-to-revert operations (remote git
    /// push, PPA creation, dput uploads) and print what each would have
    /// done instead. All local operations (sbuild, lintian, etc.) still
    /// run normally.
    #[arg(long)]
    dry_run: bool,

    /// Bootstrap without rustc-(N-1) in the target release: build the
    /// package once with upstream pre-built stage0 binaries in a
    /// dedicated personal PPA ("the seed build"), then bootstrap the real
    /// build from it. See the backport runbook Appendix D.
    #[arg(long)]
    stage0: bool,

    /// Dedicated stage0 seed PPA name (under your Launchpad user).
    /// Defaults to `rustc-X.Y-<release>-stage0`.
    #[arg(long)]
    stage0_ppa: Option<String>,
}

impl BackportArgs {
    fn flags(&self) -> BackportFlags {
        BackportFlags {
            rust_version: self.rust_version.clone(),
            source_release: self.source_release.clone(),
            release: self.release.clone(),
            lpuser: self.lpuser.clone(),
            git_remote: self.git_remote.clone(),
            lp_bug_number: self.lp_bug_number.clone(),
            stage0: self.stage0,
            stage0_ppa: self.stage0_ppa.clone(),
            dry_run: self.dry_run,
        }
    }
}

#[derive(Debug, Subcommand)]
enum BackportCommands {
    /// Run the full workflow, every step interactively (the default).
    #[command(display_order = 0)]
    Run(BackportArgs),

    /// Workflow: start a step-by-step run and write its state.
    #[command(display_order = 10)]
    Start(BackportArgs),

    /// Workflow: run the next step of the active workflow.
    #[command(alias = "continue", display_order = 11)]
    Next {
        /// Keep running automated steps until one needs the user.
        #[arg(long)]
        until_pause: bool,

        /// Path to the root of the Debian source package (defaults to the
        /// current working directory).
        #[arg(short = 'd', long)]
        repo_dir: Option<PathBuf>,
    },

    /// Workflow: show the active workflow's progress.
    #[command(display_order = 12)]
    Status {
        /// Output the state file as JSON.
        #[arg(long)]
        json: bool,

        /// Path to the root of the Debian source package (defaults to the
        /// current working directory).
        #[arg(short = 'd', long)]
        repo_dir: Option<PathBuf>,
    },

    /// Workflow: skip the current step.
    #[command(display_order = 13)]
    Skip {
        /// Path to the root of the Debian source package (defaults to the
        /// current working directory).
        #[arg(short = 'd', long)]
        repo_dir: Option<PathBuf>,
    },

    /// Workflow: discard the state (the branch and files stay).
    #[command(display_order = 14)]
    Abort {
        /// Path to the root of the Debian source package (defaults to the
        /// current working directory).
        #[arg(short = 'd', long)]
        repo_dir: Option<PathBuf>,
    },

    /// Step: create or switch to the `<release>-X.Y` branch.
    #[command(display_order = 20)]
    Branch(BackportArgs),

    /// Step: write and commit the backport changelog entry.
    #[command(display_order = 21)]
    Changelog(BackportArgs),

    /// Step: run the compatibility checks.
    #[command(display_order = 22)]
    Compat {
        #[command(flatten)]
        args: BackportArgs,

        /// Apply the dh-cargo compatibility quick-fix automatically when it
        /// applies, instead of only offering it.
        #[arg(long)]
        apply_dh_cargo_fix: bool,

        /// Print the check results as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Step: remove the autopkgtest self-build test.
    #[command(display_order = 23)]
    DisableSelfBuild(BackportArgs),

    /// Step: build the stage0 seed package and upload it to its PPA.
    #[command(display_order = 24)]
    Stage0(BackportArgs),

    /// Step: finalize the changelog and upload to the staging PPA.
    #[command(display_order = 25)]
    Staging {
        #[command(flatten)]
        args: BackportArgs,

        /// Skip the `dch -r` editor and upload the current changelog entry.
        #[arg(long)]
        no_edit: bool,
    },

    /// Step: print the staging-PPA autopkgtest URLs.
    #[command(display_order = 26)]
    Autopkgtest(BackportArgs),

    /// Step: push the branch to the Foundations repository.
    #[command(display_order = 27)]
    Push(BackportArgs),
}

/// CLI value for `thermite tui --style`.
#[cfg(feature = "tui")]
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum TuiStyleArg {
    /// No borders; pane titles are plain text.
    Accessible,
    /// Plain `+ - |` borders.
    Ascii,
    /// Rounded Unicode box-drawing borders.
    Polished,
}

#[cfg(feature = "tui")]
impl TuiStyleArg {
    fn into_ui_style(self) -> tui::UiStyle {
        match self {
            TuiStyleArg::Accessible => tui::UiStyle::Accessible,
            TuiStyleArg::Ascii => tui::UiStyle::Ascii,
            TuiStyleArg::Polished => tui::UiStyle::Polished,
        }
    }
}

#[derive(Debug, Subcommand)]
enum VersionCommands {
    /// Parse a version string and display its components.
    ///
    /// INPUT can be a version string, a path to a directory containing
    /// debian/changelog, or a path to a changelog file.
    /// When omitted, uses the current directory.
    Parse {
        /// Version string, path to a package directory, or path to a
        /// debian/changelog file. Defaults to the current directory.
        input: Option<String>,

        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Explain each component of a version string with documentation.
    ///
    /// INPUT can be a version string, a path to a directory containing
    /// debian/changelog, or a path to a changelog file.
    /// When omitted, uses the current directory.
    Explain {
        /// Version string, path to a package directory, or path to a
        /// debian/changelog file. Defaults to the current directory.
        input: Option<String>,
    },

    /// Construct a version string from individual components.
    Format {
        /// Upstream Rust version in X.Y.Z format (required).
        #[arg(long)]
        upstream: String,

        /// Repack number (the N in +dfsgN). Omit for bare +dfsg.
        #[arg(long)]
        repack: Option<u32>,

        /// Target series number for backports (e.g. "24.04").
        /// Mutually exclusive with --release.
        #[arg(long)]
        series: Option<String>,

        /// Target Ubuntu release adjective (e.g. "noble").
        /// Resolves to the series number automatically.
        /// Mutually exclusive with --series.
        #[arg(long)]
        release: Option<String>,

        /// Backport repack number (requires --series or --release).
        #[arg(long)]
        backport_repack: Option<u32>,

        /// Mark as stage0 bootstrap (requires --series or --release).
        #[arg(long)]
        stage0: bool,

        /// Ubuntu revision number (default: 1).
        #[arg(long, default_value = "1")]
        ubuntu_revision: u32,

        /// Backport revision number (default: 1 when series is set).
        #[arg(long)]
        backport_revision: Option<u32>,

        /// PPA upload number. Omit for non-PPA (final archive) versions.
        #[arg(long)]
        ppa: Option<u32>,
    },

    /// Bump a version string according to a specified operation.
    Bump {
        #[command(subcommand)]
        operation: BumpOperationCmd,
    },
}

#[derive(Debug, Subcommand)]
enum BumpOperationCmd {
    /// New upstream patch release: resets all fields.
    PatchRelease {
        /// The new upstream version (e.g. "1.95.1").
        #[arg(long)]
        upstream: String,

        /// Version string, path to a package directory, or path to a
        /// debian/changelog file. Defaults to the current directory.
        input: Option<String>,

        /// Output the bumped version as JSON (includes all parsed fields).
        #[arg(long)]
        json: bool,
    },

    /// Increment the Ubuntu revision number.
    UbuntuRevision {
        /// Version string, path to a package directory, or path to a
        /// debian/changelog file. Defaults to the current directory.
        input: Option<String>,

        /// Output the bumped version as JSON (includes all parsed fields).
        #[arg(long)]
        json: bool,
    },

    /// Increment the repack number (resets Ubuntu revision to 1).
    Repack {
        /// Version string, path to a package directory, or path to a
        /// debian/changelog file. Defaults to the current directory.
        input: Option<String>,

        /// Output the bumped version as JSON (includes all parsed fields).
        #[arg(long)]
        json: bool,
    },

    /// Generate a backport version (adds series, sets backport_revision=1).
    Backport {
        /// Target series number (e.g. "24.04").
        #[arg(long)]
        series: Option<String>,

        /// Target Ubuntu release adjective (e.g. "noble").
        #[arg(long)]
        release: Option<String>,

        /// Version string, path to a package directory, or path to a
        /// debian/changelog file. Defaults to the current directory.
        input: Option<String>,

        /// Output the bumped version as JSON (includes all parsed fields).
        #[arg(long)]
        json: bool,
    },

    /// Increment the backport revision.
    BackportRevision {
        /// Version string, path to a package directory, or path to a
        /// debian/changelog file. Defaults to the current directory.
        input: Option<String>,

        /// Output the bumped version as JSON (includes all parsed fields).
        #[arg(long)]
        json: bool,
    },

    /// Increment the backport repack (resets backport revision to 1).
    BackportRepack {
        /// Version string, path to a package directory, or path to a
        /// debian/changelog file. Defaults to the current directory.
        input: Option<String>,

        /// Output the bumped version as JSON (includes all parsed fields).
        #[arg(long)]
        json: bool,
    },

    /// Retarget a backport to a different series.
    Retarget {
        /// New target series number (e.g. "22.04").
        #[arg(long)]
        series: Option<String>,

        /// New target Ubuntu release adjective (e.g. "jammy").
        #[arg(long)]
        release: Option<String>,

        /// Version string, path to a package directory, or path to a
        /// debian/changelog file. Defaults to the current directory.
        input: Option<String>,

        /// Output the bumped version as JSON (includes all parsed fields).
        #[arg(long)]
        json: bool,
    },

    /// Increment the PPA number (for iterating on PPA builds).
    Ppa {
        /// Version string, path to a package directory, or path to a
        /// debian/changelog file. Defaults to the current directory.
        input: Option<String>,

        /// Output the bumped version as JSON (includes all parsed fields).
        #[arg(long)]
        json: bool,
    },

    /// Remove the PPA suffix (for final archive upload).
    ClearPpa {
        /// Version string, path to a package directory, or path to a
        /// debian/changelog file. Defaults to the current directory.
        input: Option<String>,

        /// Output the bumped version as JSON (includes all parsed fields).
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum TarballCommands {
    /// Download the tarball(s) from the staging PPA or the Ubuntu archive.
    Download {
        #[command(subcommand)]
        target: DownloadTarget,
    },
    /// Generate the tarball(s) locally (uscan or debian/rules vendor-tarball).
    Generate {
        #[command(subcommand)]
        target: GenerateTarget,
    },
    /// Extract an already-obtained tarball's contents into the repo directory.
    Overlay {
        #[command(subcommand)]
        target: OverlayTarget,
    },
}

/// Arguments shared by every `tarball` leaf.
#[derive(Debug, Args)]
struct TarballCommonArgs {
    /// Full Rust version in X.Y.Z format (e.g. 1.85.0).
    #[arg(short = 'u', long)]
    rust_version: String,

    /// Ubuntu release adjective used for backport-style tarball names
    /// (e.g. noble → '+dfsg~26.04'). Omit for plain update naming ('+dfsg').
    #[arg(long)]
    series: Option<String>,

    /// Path to the root of the Debian source package (defaults to the
    /// current working directory).
    #[arg(short = 'd', long)]
    repo_dir: Option<PathBuf>,
}

/// Download leaves (no `--force`: download reuses what exists, and the
/// working tree is never touched — use `tarball overlay` for that).
#[derive(Debug, Subcommand)]
enum DownloadTarget {
    /// The orig tarball (filtered upstream Rust source).
    Orig(TarballCommonArgs),
    /// The orig-vendor tarball (vendored crate dependencies).
    Vendor(TarballCommonArgs),
    /// Both tarballs, orig first.
    All(TarballCommonArgs),
}

/// Generate leaves (with `--force` to overwrite an existing tarball).
#[derive(Debug, Subcommand)]
enum GenerateTarget {
    /// The orig tarball (filtered upstream Rust source).
    Orig(TarballGenerateArgs),
    /// The orig-vendor tarball (vendored crate dependencies).
    Vendor(TarballGenerateArgs),
    /// Both tarballs, orig first.
    All(TarballGenerateArgs),
}

#[derive(Debug, Args)]
struct TarballGenerateArgs {
    #[command(flatten)]
    common: TarballCommonArgs,

    /// Overwrite the tarball if it already exists in the parent directory.
    #[arg(long)]
    force: bool,
}

/// Overlay leaves: extract a tarball that already exists in the parent
/// directory into the repo dir. No `--force`: overlay never creates tarballs.
#[derive(Debug, Subcommand)]
enum OverlayTarget {
    /// The orig tarball (filtered upstream Rust source), extracted with its
    /// top-level source directory stripped.
    Orig(TarballCommonArgs),
    /// The orig-vendor tarball (vendored crate dependencies).
    Vendor(TarballOverlayVendorArgs),
    /// Both tarballs, orig first.
    All(TarballOverlayVendorArgs),
}

#[derive(Debug, Args)]
struct TarballOverlayVendorArgs {
    #[command(flatten)]
    common: TarballCommonArgs,

    /// Remove the existing vendor/ directory before extracting the vendor
    /// tarball (clean replace) instead of merging over it. Applies to the
    /// vendor tarball only.
    #[arg(long)]
    replace: bool,
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

/// Install the default tracing subscriber writing to stdout.
///
/// The `thermite tui` command installs its own subscriber (output routed into
/// the TUI log pane) instead, so this must not be called for that command.
fn init_stdout_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
}

/// Resolve the repo directory to an absolute canonical path.
fn resolve_repo_dir(repo_dir: Option<PathBuf>) -> Result<PathBuf> {
    // Canonicalize so that `repo_dir.parent().unwrap_or(repo_dir)` in
    // downstream steps resolves to the real parent directory even when a
    // relative path with no parent component (e.g. `.`) is passed:
    // `Path::new(".").parent()` returns `Some("")`, which would otherwise
    // resolve to the process cwd (the source tree itself) and cause
    // logs/tarballs to be written there.
    match repo_dir {
        Some(p) => std::fs::canonicalize(&p).map_err(ThermiteError::Io),
        None => std::env::current_dir().map_err(ThermiteError::Io),
    }
}

fn tarball_download_params(common: &TarballCommonArgs) -> Result<TarballParams> {
    TarballParams::new(
        TarballAction::Download,
        &common.rust_version,
        common.series.as_deref(),
        false,
        false,
    )
}

fn tarball_generate_params(common: &TarballCommonArgs, force: bool) -> Result<TarballParams> {
    TarballParams::new(
        TarballAction::Generate,
        &common.rust_version,
        common.series.as_deref(),
        force,
        false,
    )
}

fn tarball_overlay_params(common: &TarballCommonArgs, replace: bool) -> Result<TarballParams> {
    TarballParams::new(
        TarballAction::Overlay,
        &common.rust_version,
        common.series.as_deref(),
        false,
        replace,
    )
}

async fn run() -> Result<()> {
    let cli = Cli::parse();

    shell::set_verbosity(cli.verbose);
    thermite::ui::set_auto_approve(cli.yes);
    cache::activate(cli.cache);

    // The TUI installs its own tracing subscriber that routes output into the
    // TUI log pane; every other command uses the plain stdout subscriber.
    // (Enabling both would panic — `fmt::init` is once-only.)
    #[cfg(not(feature = "tui"))]
    init_stdout_tracing();
    #[cfg(feature = "tui")]
    if !matches!(cli.command, Commands::Tui { .. }) {
        init_stdout_tracing();
    }

    match cli.command {
        Commands::Update {
            rust_update_version,
            rust_old_version,
            release,
            lpuser,
            lp_bug_number,
            git_remote,
            repo_dir,
        } => {
            let params = UpdateParams::new(
                &rust_update_version,
                &rust_old_version,
                &release,
                &lpuser,
                &git_remote,
                &lp_bug_number,
            )?;

            let repo_path = resolve_repo_dir(repo_dir)?;

            update::run(&params, &repo_path).await?;
        }

        Commands::Backport { command, args } => {
            dispatch_backport(command, args).await?;
        }

        Commands::Build {
            release,
            extra_ppa,
            no_extra_ppas,
            stage0_ppa,
            retry,
            repo_dir,
        } => {
            let repo_path = resolve_repo_dir(repo_dir)?;
            let stage0_ppa = stage0_ppa.or_else(|| {
                backport::session_defaults(&repo_path)
                    .ok()
                    .flatten()
                    .and_then(|d| d.stage0_ppa)
            });
            build::run(
                &build::BuildFlags {
                    release,
                    extra_ppa,
                    no_extra_ppas,
                    stage0_ppa,
                    retry,
                },
                &repo_path,
            )
            .await?;
        }

        Commands::Source { no_clean, repo_dir } => {
            let repo_path = resolve_repo_dir(repo_dir)?;
            build::run_source(&build::SourceFlags { no_clean }, &repo_path).await?;
        }

        Commands::Lintian { repo_dir } => {
            let repo_path = resolve_repo_dir(repo_dir)?;
            lintian::run(&repo_path).await?;
        }

        Commands::Ppa {
            lpuser,
            release,
            ppa_name,
            stage0_ppa,
            dry_run,
            repo_dir,
        } => {
            let repo_path = resolve_repo_dir(repo_dir)?;
            let session = backport::session_defaults(&repo_path)?;
            let lpuser = resolve::resolve_lpuser(lpuser.as_deref(), session.as_ref())?;
            let stage0_ppa = stage0_ppa.or_else(|| session.and_then(|d| d.stage0_ppa));
            ppa::run(
                &ppa::PpaFlags {
                    lpuser,
                    release,
                    ppa_name,
                    dry_run,
                    stage0_ppa,
                },
                &repo_path,
            )
            .await?;
        }

        Commands::Version { subcommand } => {
            dispatch_version(subcommand)?;
        }

        Commands::Tarball { action } => {
            let (params, repo_dir, target) = match action {
                TarballCommands::Download { target } => {
                    let (common, target) = match target {
                        DownloadTarget::Orig(args) => (args, TarballTarget::Orig),
                        DownloadTarget::Vendor(args) => (args, TarballTarget::Vendor),
                        DownloadTarget::All(args) => (args, TarballTarget::All),
                    };
                    (tarball_download_params(&common)?, common.repo_dir, target)
                }
                TarballCommands::Generate { target } => {
                    let (common, force, target) = match target {
                        GenerateTarget::Orig(args) => {
                            (args.common, args.force, TarballTarget::Orig)
                        }
                        GenerateTarget::Vendor(args) => {
                            (args.common, args.force, TarballTarget::Vendor)
                        }
                        GenerateTarget::All(args) => (args.common, args.force, TarballTarget::All),
                    };
                    let params = tarball_generate_params(&common, force)?;
                    (params, common.repo_dir, target)
                }
                TarballCommands::Overlay { target } => {
                    let (common, replace, target) = match target {
                        OverlayTarget::Orig(args) => (args, false, TarballTarget::Orig),
                        OverlayTarget::Vendor(args) => {
                            (args.common, args.replace, TarballTarget::Vendor)
                        }
                        OverlayTarget::All(args) => (args.common, args.replace, TarballTarget::All),
                    };
                    let params = tarball_overlay_params(&common, replace)?;
                    (params, common.repo_dir, target)
                }
            };

            let repo_path = resolve_repo_dir(repo_dir)?;

            tarball::run(&params, &repo_path, target).await?;
        }

        #[cfg(feature = "tui")]
        Commands::Tui { repo_dir, style } => {
            let repo_path = resolve_repo_dir(repo_dir)?;
            tui::run(&repo_path, style.map(TuiStyleArg::into_ui_style)).await?;
        }
    }

    Ok(())
}

/// Dispatch `thermite backport` and its subcommands.
async fn dispatch_backport(
    command: Option<Box<BackportCommands>>,
    args: BackportArgs,
) -> Result<()> {
    let Some(command) = command else {
        // Bare `thermite backport`: the full interactive workflow.
        return run_full(&args).await;
    };
    match *command {
        BackportCommands::Run(args) => run_full(&args).await,
        BackportCommands::Start(args) => {
            let repo = resolve_repo_dir(args.repo_dir.clone())?;
            backport::start(&args.flags(), &repo).await
        }
        BackportCommands::Next {
            until_pause,
            repo_dir,
        } => {
            let repo = resolve_repo_dir(repo_dir)?;
            backport::next(&repo, until_pause).await
        }
        BackportCommands::Status { json, repo_dir } => {
            let repo = resolve_repo_dir(repo_dir)?;
            backport::status(&repo, json)
        }
        BackportCommands::Skip { repo_dir } => {
            let repo = resolve_repo_dir(repo_dir)?;
            backport::skip(&repo)
        }
        BackportCommands::Abort { repo_dir } => {
            let repo = resolve_repo_dir(repo_dir)?;
            backport::abort(&repo)
        }
        BackportCommands::Branch(args) => standalone(BackportStep::Branch, &args).await,
        BackportCommands::Changelog(args) => standalone(BackportStep::Changelog, &args).await,
        BackportCommands::Compat {
            args,
            apply_dh_cargo_fix,
            json,
        } => {
            standalone_with(
                BackportStep::Compat,
                &args,
                backport::StepOptions {
                    json,
                    auto_fix: apply_dh_cargo_fix,
                    no_edit: false,
                },
            )
            .await
        }
        BackportCommands::DisableSelfBuild(args) => {
            standalone(BackportStep::DisableSelfBuild, &args).await
        }
        BackportCommands::Stage0(args) => standalone(BackportStep::Stage0, &args).await,
        BackportCommands::Staging { args, no_edit } => {
            standalone_with(
                BackportStep::Staging,
                &args,
                backport::StepOptions {
                    json: false,
                    auto_fix: false,
                    no_edit,
                },
            )
            .await
        }
        BackportCommands::Autopkgtest(args) => standalone(BackportStep::Autopkgtest, &args).await,
        BackportCommands::Push(args) => standalone(BackportStep::Push, &args).await,
    }
}

/// Run the full continuous workflow.
async fn run_full(args: &BackportArgs) -> Result<()> {
    let repo = resolve_repo_dir(args.repo_dir.clone())?;
    let params = resolve::resolve_backport(&args.flags(), &repo, None)?;
    backport::run(&params, &repo).await
}

/// Run one backport step on its own.
async fn standalone(step: BackportStep, args: &BackportArgs) -> Result<()> {
    standalone_with(step, args, backport::StepOptions::default()).await
}

/// Run one backport step with extra switches.
async fn standalone_with(
    step: BackportStep,
    args: &BackportArgs,
    opts: backport::StepOptions,
) -> Result<()> {
    let repo = resolve_repo_dir(args.repo_dir.clone())?;
    backport::run_standalone_with(step, &args.flags(), &repo, opts).await
}

/// Dispatch the `thermite version` subcommands.
///
/// These are all synchronous (no async I/O needed), so we handle them
/// directly without awaiting.
fn dispatch_version(cmd: VersionCommands) -> Result<()> {
    match cmd {
        VersionCommands::Parse { input, json } => {
            version::run_parse(input.as_deref(), json)?;
        }

        VersionCommands::Explain { input } => {
            version::run_explain(input.as_deref())?;
        }

        VersionCommands::Format {
            upstream,
            repack,
            series,
            release,
            backport_repack,
            stage0,
            ubuntu_revision,
            backport_revision,
            ppa,
        } => {
            version::run_format(&version::FormatParams {
                upstream: &upstream,
                repack_number: repack,
                series: series.as_deref(),
                release: release.as_deref(),
                backport_repack,
                stage0,
                ubuntu_revision,
                backport_revision,
                ppa,
            })?;
        }

        VersionCommands::Bump { operation } => {
            let (input, json, op) = convert_bump_operation(operation);
            version::run_bump(input.as_deref(), &op, json)?;
        }
    }
    Ok(())
}

/// Convert the CLI bump operation enum into the library's `BumpOperation`,
/// also returning the input source and JSON flag extracted from the variant.
fn convert_bump_operation(cmd: BumpOperationCmd) -> (Option<String>, bool, version::BumpOperation) {
    match cmd {
        BumpOperationCmd::PatchRelease {
            upstream,
            input,
            json,
        } => (
            input,
            json,
            version::BumpOperation::PatchRelease { upstream },
        ),
        BumpOperationCmd::UbuntuRevision { input, json } => {
            (input, json, version::BumpOperation::UbuntuRevision)
        }
        BumpOperationCmd::Repack { input, json } => (input, json, version::BumpOperation::Repack),
        BumpOperationCmd::Backport {
            series,
            release,
            input,
            json,
        } => (
            input,
            json,
            version::BumpOperation::Backport { series, release },
        ),
        BumpOperationCmd::BackportRevision { input, json } => {
            (input, json, version::BumpOperation::BackportRevision)
        }
        BumpOperationCmd::BackportRepack { input, json } => {
            (input, json, version::BumpOperation::BackportRepack)
        }
        BumpOperationCmd::Retarget {
            series,
            release,
            input,
            json,
        } => (
            input,
            json,
            version::BumpOperation::Retarget { series, release },
        ),
        BumpOperationCmd::Ppa { input, json } => (input, json, version::BumpOperation::Ppa),
        BumpOperationCmd::ClearPpa { input, json } => {
            (input, json, version::BumpOperation::ClearPpa)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bump_operation_precedes_the_input_argument() {
        // Documented order: `thermite version bump <operation> [INPUT]`.
        assert!(
            Cli::try_parse_from([
                "thermite",
                "version",
                "bump",
                "ubuntu-revision",
                "1.95.0+dfsg-0ubuntu1",
            ])
            .is_ok()
        );
        // The version string is not a subcommand name.
        assert!(
            Cli::try_parse_from([
                "thermite",
                "version",
                "bump",
                "1.95.0+dfsg-0ubuntu1",
                "ubuntu-revision",
            ])
            .is_err()
        );
    }

    #[test]
    fn changelog_input_is_positional_not_a_flag() {
        // INPUT defaults to the current directory; there is no --from-changelog.
        assert!(Cli::try_parse_from(["thermite", "version", "parse"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "version", "parse", "--from-changelog"]).is_err());
        assert!(
            Cli::try_parse_from([
                "thermite",
                "version",
                "bump",
                "ubuntu-revision",
                "--from-changelog",
            ])
            .is_err()
        );
    }

    #[test]
    fn bare_backport_accepts_partial_flags() {
        // Every parameter is optional so progressive prompts can fill them in.
        assert!(Cli::try_parse_from(["thermite", "backport"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "backport", "-u", "1.97.1"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "backport", "run", "-u", "1.97.1"]).is_ok());
    }

    #[test]
    fn backport_stepper_subcommands_parse() {
        assert!(Cli::try_parse_from(["thermite", "backport", "start", "-u", "1.97.1"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "backport", "next"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "backport", "next", "--until-pause"]).is_ok());
        // `continue` is accepted as an alias for `next`.
        assert!(Cli::try_parse_from(["thermite", "backport", "continue"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "backport", "status"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "backport", "status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "backport", "skip"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "backport", "abort"]).is_ok());
    }

    #[test]
    fn backport_standalone_steps_parse() {
        for step in [
            "branch",
            "changelog",
            "disable-self-build",
            "stage0",
            "autopkgtest",
            "push",
        ] {
            assert!(
                Cli::try_parse_from(["thermite", "backport", step]).is_ok(),
                "'{step}' should parse as a backport step"
            );
        }
        assert!(Cli::try_parse_from(["thermite", "backport", "compat", "--json"]).is_ok());
        assert!(
            Cli::try_parse_from(["thermite", "backport", "compat", "--apply-dh-cargo-fix"]).is_ok()
        );
        assert!(Cli::try_parse_from(["thermite", "backport", "staging", "--no-edit"]).is_ok());
        assert!(
            Cli::try_parse_from(["thermite", "backport", "stage0", "--stage0-ppa", "me/seed"])
                .is_ok()
        );
    }

    #[test]
    fn backport_flags_conflict_with_step_subcommands() {
        assert!(Cli::try_parse_from(["thermite", "backport", "next", "-u", "1.97.1"]).is_err());
    }

    #[test]
    fn generic_packaging_commands_parse() {
        assert!(Cli::try_parse_from(["thermite", "build"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "build", "-r", "noble"]).is_ok());
        assert!(
            Cli::try_parse_from(["thermite", "build", "--extra-ppa", "me/other", "--retry"])
                .is_ok()
        );
        assert!(Cli::try_parse_from(["thermite", "build", "--no-extra-ppas"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "source", "--no-clean"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "lintian"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "ppa", "-l", "me"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "ppa", "--dry-run", "-y"]).is_ok());
    }

    #[test]
    fn yes_is_a_global_flag() {
        assert!(Cli::try_parse_from(["thermite", "yes", "build", "--dry-run"]).is_err());
        assert!(Cli::try_parse_from(["thermite", "--yes", "build"]).is_ok());
    }

    #[cfg(feature = "tui")]
    #[test]
    fn tui_style_flag_parses() {
        assert!(Cli::try_parse_from(["thermite", "tui"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "tui", "--style", "accessible"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "tui", "--style", "ascii"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "tui", "--style", "polished"]).is_ok());
        assert!(Cli::try_parse_from(["thermite", "tui", "--style", "bogus"]).is_err());
    }
}
