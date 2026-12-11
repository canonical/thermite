//! Progressive ("do what I mean") parameter resolution.
//!
//! Every parameter is resolved in the same priority order:
//!
//! 1. an explicit CLI flag,
//! 2. a value stored in the active workflow session,
//! 3. an inference from the repository (`debian/changelog`, the git branch)
//!    or the environment (`LPUSER`),
//! 4. an interactive prompt — only when the terminal can answer it,
//!
//! and otherwise a [`ThermiteError::MissingParameter`] naming the flag, so an
//! agent or CI pipeline gets an actionable error instead of a silent default.

use std::path::Path;

use crate::error::{Result, ThermiteError};
use crate::types::package_version::RustcPackageVersion;
use crate::types::params::BackportParams;
use crate::types::ubuntu::UbuntuRelease;
use crate::types::versions::RustVersion;
use crate::ui;

/// Values already decided by a previous `thermite backport start` invocation.
///
/// Kept separate from the on-disk state so this module has no dependency on
/// the state-file implementation.
#[derive(Debug, Default, Clone)]
pub struct SessionDefaults {
    pub rust_version: Option<String>,
    pub source_release: Option<String>,
    pub release: Option<String>,
    pub lpuser: Option<String>,
    pub git_remote: Option<String>,
    pub lp_bug_number: Option<String>,
    pub stage0: bool,
    pub stage0_ppa: Option<String>,
}

/// The raw, possibly incomplete values a `thermite backport` invocation
/// provides. Everything is optional so a bare invocation can prompt.
#[derive(Debug, Default, Clone)]
pub struct BackportFlags {
    pub rust_version: Option<String>,
    pub source_release: Option<String>,
    pub release: Option<String>,
    pub lpuser: Option<String>,
    pub git_remote: Option<String>,
    pub lp_bug_number: Option<String>,
    pub stage0: bool,
    pub stage0_ppa: Option<String>,
    pub dry_run: bool,
}

/// What the current directory says about the package being backported.
#[derive(Debug, Default, Clone)]
pub struct RepoInfo {
    /// Upstream Rust version from `debian/changelog`, when it parses.
    pub rust_version: Option<RustVersion>,
    /// Backport series from `debian/changelog` (e.g. `"24.04"`), when present.
    pub series: Option<String>,
    /// Release adjective from the first changelog line (e.g. `"noble"`),
    /// `None` for `UNRELEASED` or an unknown value.
    pub distribution: Option<String>,
    /// Current git branch name.
    pub branch: Option<String>,
}

impl RepoInfo {
    /// Inspect `repo_dir`. Never fails: missing or unparsable files simply
    /// leave the corresponding field empty.
    pub fn inspect(repo_dir: &Path) -> Self {
        let mut info = Self::default();
        let changelog = repo_dir.join("debian/changelog");
        if let Some(first_line) = std::fs::read_to_string(&changelog)
            .ok()
            .and_then(|c| c.lines().next().map(str::to_owned))
            && let Some(raw_version) = first_line
                .split_once('(')
                .and_then(|(_, rest)| rest.split_once(')'))
                .map(|(v, _)| v.trim())
        {
            if let Ok(parsed) = RustcPackageVersion::parse(raw_version) {
                info.rust_version = Some(parsed.upstream);
                info.series = parsed.series;
            }
            info.distribution = first_line
                .split_once(") ")
                .map(|(_, rest)| rest.split(';').next().unwrap_or("").trim().to_owned())
                .and_then(|d| UbuntuRelease::parse(&d).ok())
                .map(|r| r.as_str().to_owned());
        }
        info.branch = current_branch(repo_dir);
        info
    }

    /// The `<adjective>-X.Y` prefix of the current branch, if it has one.
    fn branch_release(&self) -> Option<String> {
        self.branch
            .as_deref()
            .and_then(|b| b.rsplit_once('-'))
            .map(|(prefix, _)| prefix.to_owned())
            .filter(|p| UbuntuRelease::parse(p).is_ok())
    }
}

/// `git branch --show-current`, ignoring any failure.
fn current_branch(repo_dir: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(repo_dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!name.is_empty()).then_some(name)
}

/// Prompt for a required value, or fail with a flag-naming error.
fn prompt_required(prompt: &str, flag: &str, hint: &str) -> Result<String> {
    if !ui::is_interactive() {
        return Err(ThermiteError::MissingParameter {
            name: flag.to_owned(),
            hint: if hint.is_empty() {
                String::new()
            } else {
                format!("\n  {hint}")
            },
        });
    }
    loop {
        let value = ui::prompt_input(prompt);
        if !value.is_empty() {
            return Ok(value);
        }
        println!("  A value is required — press Ctrl+C to abort.");
    }
}

/// Resolve a Launchpad username from a flag, `$LPUSER`, or an interactive
/// prompt.
pub fn resolve_lpuser(flag: Option<&str>, session: Option<&SessionDefaults>) -> Result<String> {
    if let Some(user) = flag {
        return Ok(user.to_owned());
    }
    if let Some(user) = session.and_then(|s| s.lpuser.clone()) {
        return Ok(user);
    }
    if let Ok(user) = std::env::var("LPUSER")
        && !user.trim().is_empty()
    {
        return Ok(user);
    }
    prompt_required(
        "What is your Launchpad username?",
        "-l/--lpuser",
        "set $LPUSER to skip this prompt",
    )
}

/// Resolve all `thermite backport` parameters.
///
/// `session` supplies values recorded by an earlier invocation (for the
/// step-by-step workflow); `repo_dir` is used for inference only.
pub fn resolve_backport(
    flags: &BackportFlags,
    repo_dir: &Path,
    session: Option<&SessionDefaults>,
) -> Result<BackportParams> {
    let empty = SessionDefaults::default();
    let session = session.unwrap_or(&empty);
    let repo = RepoInfo::inspect(repo_dir);

    let rust_version = match flags
        .rust_version
        .clone()
        .or_else(|| session.rust_version.clone())
    {
        Some(v) => v,
        None => match repo.rust_version.clone() {
            Some(v) => {
                println!("  Using Rust version {v} from debian/changelog.");
                v.to_string()
            }
            None => prompt_required(
                "Which Rust version do you want to backport? (X.Y.Z)",
                "-u/--rust-version",
                "debian/changelog did not name a rustc-X.Y version",
            )?,
        },
    };

    let release = match flags.release.clone().or_else(|| session.release.clone()) {
        Some(r) => r,
        None => {
            let inferred = repo
                .series
                .as_deref()
                .and_then(UbuntuRelease::release_from_series)
                .map(str::to_owned)
                .or_else(|| repo.branch_release());
            match inferred {
                Some(r) => {
                    println!("  Using target release '{r}' inferred from the repository.");
                    r
                }
                None => prompt_required(
                    "Which Ubuntu release are you backporting TO? (e.g. jammy)",
                    "-r/--release",
                    "debian/changelog and the current branch do not name a release",
                )?,
            }
        }
    };

    let source_release = match flags
        .source_release
        .clone()
        .or_else(|| session.source_release.clone())
    {
        Some(s) => s,
        None => {
            let inferred = repo
                .distribution
                .clone()
                .filter(|d| !d.eq_ignore_ascii_case(&release))
                .or_else(|| {
                    // The next newer release on the LTS+devel chain.
                    let chain = UbuntuRelease::backport_chain();
                    let target = UbuntuRelease::parse(&release).ok()?;
                    let pos = target.chain_position()?;
                    (pos > 0).then(|| chain[pos - 1].code_name_short.to_owned())
                });
            match inferred {
                Some(s) => {
                    println!("  Using source release '{s}' inferred from the repository.");
                    s
                }
                None => prompt_required(
                    "Which Ubuntu release are you backporting FROM? (e.g. noble, or 'devel')",
                    "-s/--source-release",
                    "no newer release is adjacent to the target on the LTS+devel chain",
                )?,
            }
        }
    };

    let lpuser = match flags.lpuser.clone().or_else(|| session.lpuser.clone()) {
        Some(u) => u,
        None => match std::env::var("LPUSER")
            .ok()
            .filter(|u| !u.trim().is_empty())
        {
            Some(u) => {
                println!("  Using Launchpad user '{u}' from $LPUSER.");
                u
            }
            None => prompt_required(
                "What is your Launchpad username?",
                "-l/--lpuser",
                "set $LPUSER to skip this prompt",
            )?,
        },
    };

    let git_remote = flags
        .git_remote
        .clone()
        .or_else(|| session.git_remote.clone())
        .unwrap_or_else(|| "foundations".to_owned());

    let lp_bug_number = flags
        .lp_bug_number
        .clone()
        .or_else(|| session.lp_bug_number.clone());

    let params = BackportParams::new(
        &rust_version,
        &source_release,
        &release,
        &lpuser,
        &git_remote,
        lp_bug_number.as_deref(),
        flags.dry_run,
    )?
    .with_stage0(flags.stage0 || session.stage0);

    Ok(params)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_repo(label: &str, changelog: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("thermite-resolve-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("debian")).unwrap();
        std::fs::write(dir.join("debian/changelog"), changelog).unwrap();
        dir
    }

    #[test]
    fn inspect_reads_version_series_and_distribution() {
        let dir = scratch_repo(
            "inspect",
            "rustc-1.92 (1.92.0+dfsg~24.04-0ubuntu1~24.04.1) noble; urgency=medium\n\n  * x\n",
        );
        let info = RepoInfo::inspect(&dir);
        assert_eq!(info.rust_version.unwrap().to_string(), "1.92.0");
        assert_eq!(info.series.as_deref(), Some("24.04"));
        assert_eq!(info.distribution.as_deref(), Some("noble"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_tolerates_missing_changelog() {
        let info = RepoInfo::inspect(Path::new("/nonexistent"));
        assert!(info.rust_version.is_none());
        assert!(info.distribution.is_none());
    }

    #[test]
    fn explicit_flags_win_over_repo_inference() {
        let dir = scratch_repo(
            "flags",
            "rustc-1.92 (1.92.0+dfsg-0ubuntu1) noble; urgency=medium\n\n  * x\n",
        );
        let flags = BackportFlags {
            rust_version: Some("1.97.0".to_owned()),
            source_release: Some("resolute".to_owned()),
            release: Some("jammy".to_owned()),
            lpuser: Some("jdoe".to_owned()),
            ..Default::default()
        };
        let params = resolve_backport(&flags, &dir, None).unwrap();
        assert_eq!(params.rust_version.to_string(), "1.97.0");
        assert_eq!(params.release.as_str(), "jammy");
        assert_eq!(params.source_release.as_str(), "resolute");
        assert_eq!(params.lpuser, "jdoe");
        assert_eq!(params.git_remote, "foundations");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_values_fill_missing_flags() {
        let dir = scratch_repo(
            "session",
            "rustc-1.92 (1.92.0+dfsg-0ubuntu1) noble; urgency=medium\n\n  * x\n",
        );
        let session = SessionDefaults {
            rust_version: Some("1.92.0".to_owned()),
            source_release: Some("noble".to_owned()),
            release: Some("jammy".to_owned()),
            lpuser: Some("jdoe".to_owned()),
            ..Default::default()
        };
        let params = resolve_backport(&BackportFlags::default(), &dir, Some(&session)).unwrap();
        assert_eq!(params.rust_version.to_string(), "1.92.0");
        assert_eq!(params.release.as_str(), "jammy");
    }

    #[test]
    fn non_interactive_missing_parameter_names_the_flag() {
        // This test runs without a TTY, so the prompt path cannot trigger.
        let dir = scratch_repo("missing", "not a changelog\n");
        let err = resolve_backport(&BackportFlags::default(), &dir, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("--rust-version"), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
