//! Generic build commands: `thermite build` (sbuild) and `thermite source`
//! (source package). Both work in update and backport trees.

use std::path::Path;

use crate::commands::ppa::{ppa_extra_repository, staging_ppa_extra_repository};
use crate::commands::resolve::RepoInfo;
use crate::error::{Result, ThermiteError};
use crate::shell;
use crate::steps::build;
use crate::types::ubuntu::UbuntuRelease;
use crate::ui::{is_interactive, print_info_box, prompt_select};

/// Flags for `thermite build`.
#[derive(Debug, Default)]
pub struct BuildFlags {
    pub release: Option<String>,
    /// Extra PPAs to add as sbuild repositories (`owner/name`).
    pub extra_ppa: Vec<String>,
    /// Do not add the default backport repositories (staging + `--stage0-ppa`).
    pub no_extra_ppas: bool,
    /// Stage0 seed PPA providing the bootstrap compiler.
    pub stage0_ppa: Option<String>,
    /// Rebuild after an interactive failure.
    pub retry: bool,
}

/// Flags for `thermite source`.
#[derive(Debug, Default)]
pub struct SourceFlags {
    /// Skip the quilt/artifact cleanup before `dpkg-buildpackage -S`.
    pub no_clean: bool,
}

/// Resolve the target release from a flag or the repository.
pub fn resolve_release(flag: Option<&str>, repo_dir: &Path) -> Result<String> {
    if let Some(r) = flag {
        return Ok(UbuntuRelease::parse(r)?.as_str().to_owned());
    }
    let info = RepoInfo::inspect(repo_dir);
    if let Some(series) = info.series.as_deref()
        && let Some(release) = UbuntuRelease::release_from_series(series)
    {
        shell::out_line(&format!(
            "  Using target release '{release}' from debian/changelog."
        ));
        return Ok(release.to_owned());
    }
    if let Some(d) = info.distribution {
        return Ok(d);
    }
    Err(ThermiteError::MissingParameter {
        name: "-r/--release".to_owned(),
        hint: "\n  debian/changelog does not name a Ubuntu release".to_owned(),
    })
}

/// The sbuild `--extra-repository` arguments for this invocation.
fn extra_repositories(flags: &BuildFlags, release: &str) -> Vec<String> {
    let mut repos: Vec<String> = flags
        .extra_ppa
        .iter()
        .map(|p| ppa_extra_repository(p, release))
        .collect();
    if !flags.no_extra_ppas {
        repos.push(staging_ppa_extra_repository(release));
        if let Some(seed) = &flags.stage0_ppa {
            repos.push(ppa_extra_repository(seed, release));
        }
    }
    repos
}

/// Print the standard diagnostics shown after a failed sbuild run.
pub fn print_sbuild_failure(log_path: Option<&Path>, stdout: &str, stderr: &str) {
    let log_line = match log_path.and_then(|p| std::fs::canonicalize(p).ok()) {
        Some(abs) => format!("Build log: {}", abs.display()),
        None => {
            let snippet = if !stderr.trim().is_empty() {
                stderr.trim()
            } else {
                stdout.trim()
            };
            let snippet: String = snippet.chars().take(400).collect();
            format!("sbuild failed before producing a build log. Captured output:\n{snippet}")
        }
    };
    print_info_box(
        "Build failed — common backporting fixes",
        &[
            &log_line,
            "",
            "Consult the backporting guide for common fixes:",
            "  https://documentation.ubuntu.com/project/maintainers/niche-package-maintenance/rustc/backport-rust/",
            "",
            "Quick reference:",
            "  LLVM too old       → vendor LLVM from src/llvm-project",
            "  libgit2 too old    → downgrade or vendor libgit2",
            "  dh-cargo missing   → comment out from Build-Depends",
            "  pkgconf missing    → replace with pkg-config",
            "  cmake too old      → add cmake-mozilla fallback",
            "  debhelper-compat   → downgrade compat level",
            "",
            "For rustdoc-ui test failures (make < 4.4 jobserver warnings), proceed to PPA build — Launchpad builders do not trigger them.",
            "",
            "The extra repositories are already included via --extra-repository. If the bootstrap compiler is still not found, verify that the bootstrap rustc/cargo binaries are published there for this release.",
        ],
    );
}

/// Run one sbuild attempt: quilt pop, clean artifacts, then `sbuild`.
///
/// Returns `true` on success. On failure the diagnostics are printed and an
/// `Err` is returned.
pub async fn sbuild_once(repo_dir: &Path, release: &str, extra_repos: &[String]) -> Result<bool> {
    let parent_dir = repo_dir.parent().unwrap_or(repo_dir).to_path_buf();
    build::quilt_pop_all(repo_dir).await?;
    build::clean_build_artifacts(&parent_dir, repo_dir).await?;
    match build::run_sbuild(repo_dir, release, extra_repos).await? {
        build::SbuildResult::Success => Ok(true),
        build::SbuildResult::Failure {
            log_path,
            stdout,
            stderr,
        } => {
            print_sbuild_failure(log_path.as_deref(), &stdout, &stderr);
            Err(ThermiteError::CommandFailed {
                cmd: format!("sbuild ({release})"),
                code: 1,
                stdout: String::new(),
                stderr: "sbuild failed — see the log above".to_owned(),
            })
        }
    }
}

/// Implement `thermite build`.
pub async fn run(flags: &BuildFlags, repo_dir: &Path) -> Result<()> {
    if !repo_dir.join("debian/changelog").exists() {
        return Err(ThermiteError::NotADebianPackageRoot(
            repo_dir.display().to_string(),
        ));
    }
    let release = resolve_release(flags.release.as_deref(), repo_dir)?;
    let repos = extra_repositories(flags, &release);
    for repo in &repos {
        shell::out_line(&format!("  {repo}"));
    }

    loop {
        match sbuild_once(repo_dir, &release, &repos).await {
            Ok(true) => {
                shell::out_line("  sbuild succeeded.");
                return Ok(());
            }
            Ok(false) => return Ok(()),
            Err(e) => {
                if !is_interactive() || !flags.retry {
                    return Err(e);
                }
                if prompt_select(
                    "Build failed. What would you like to do?",
                    &["Fix failure and retry", "Abort"],
                    0,
                ) != 0
                {
                    return Err(e);
                }
            }
        }
    }
}

/// Implement `thermite source`: build the installable source package.
pub async fn run_source(flags: &SourceFlags, repo_dir: &Path) -> Result<()> {
    if !repo_dir.join("debian/changelog").exists() {
        return Err(ThermiteError::NotADebianPackageRoot(
            repo_dir.display().to_string(),
        ));
    }
    let parent_dir = repo_dir.parent().unwrap_or(repo_dir).to_path_buf();
    if !flags.no_clean {
        build::quilt_pop_all(repo_dir).await?;
        build::clean_build_artifacts(&parent_dir, repo_dir).await?;
    }
    build::run_dpkg_buildpackage_source(repo_dir).await?;
    shell::out_line("  Source package built.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_repositories_default_to_staging() {
        let flags = BuildFlags::default();
        assert_eq!(
            extra_repositories(&flags, "noble"),
            vec![staging_ppa_extra_repository("noble")]
        );
    }

    #[test]
    fn extra_repositories_include_stage0_and_explicit_ppas() {
        let flags = BuildFlags {
            extra_ppa: vec!["jdoe/other".to_owned()],
            stage0_ppa: Some("jdoe/seed".to_owned()),
            ..Default::default()
        };
        let repos = extra_repositories(&flags, "jammy");
        assert_eq!(repos.len(), 3);
        assert!(repos[0].contains("jdoe/other"));
        assert!(repos[1].contains("rust-toolchain/staging"));
        assert!(repos[2].contains("jdoe/seed"));
    }

    #[test]
    fn no_extra_ppas_drops_the_defaults() {
        let flags = BuildFlags {
            no_extra_ppas: true,
            stage0_ppa: Some("jdoe/seed".to_owned()),
            ..Default::default()
        };
        assert!(extra_repositories(&flags, "jammy").is_empty());
    }

    #[test]
    fn resolve_release_prefers_the_flag() {
        assert_eq!(
            resolve_release(Some("Noble"), Path::new("/nonexistent")).unwrap(),
            "noble"
        );
    }

    #[test]
    fn resolve_release_reads_the_changelog() {
        let dir =
            std::env::temp_dir().join(format!("thermite-build-release-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("debian")).unwrap();
        std::fs::write(
            dir.join("debian/changelog"),
            "rustc-1.92 (1.92.0+dfsg~24.04-0ubuntu1~24.04.1) noble; urgency=medium\n",
        )
        .unwrap();
        assert_eq!(resolve_release(None, &dir).unwrap(), "noble");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_release_errors_when_nothing_is_known() {
        let err = resolve_release(None, Path::new("/nonexistent")).unwrap_err();
        assert!(matches!(err, ThermiteError::MissingParameter { .. }));
    }
}
