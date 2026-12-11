//! Shared state for the backport steps.
//!
//! Every phase receives a [`Ctx`]; the workflow's cross-step values live here
//! instead of in locals of one long function, which is what lets the same
//! steps run standalone or one at a time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::steps::changelog;
use crate::types::params::BackportParams;
use crate::types::ubuntu::UbuntuRelease;
use crate::types::versions::{RustVersion, ShortRustVersion};

/// How the workflow is being driven.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The all-in-one `thermite backport run` workflow: steps may prompt the
    /// user to retry or continue.
    Continuous,
    /// A single step invoked directly, or the step-by-step workflow: a step
    /// that would otherwise wait on the user returns
    /// [`Step::WaitingForUser`] instead.
    Step,
}

/// What a step decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// The step ran to completion.
    Done,
    /// The user (or an agent) must act before this step can succeed.
    WaitingForUser(String),
    /// The user aborted.
    Aborted,
}

/// Everything the backport steps need to know.
#[derive(Debug)]
pub struct Ctx {
    pub params: BackportParams,
    pub repo_dir: PathBuf,
    pub mode: Mode,
    /// Launchpad bug number; may be filled in interactively by the
    /// bug-report step when it was not given on the command line.
    pub lp_bug: Option<String>,
    /// The seed PPA (`user/name`) selected by the stage0 step.
    pub stage0_seed_ppa: Option<String>,
    /// A seed PPA name chosen up front (`--stage0-ppa`), used as the upload
    /// target by the stage0 step instead of the derived name.
    pub stage0_ppa_hint: Option<String>,
    /// `~ppaN` numbers used earlier in this run, keyed by base version.
    pub ppa_uploads: HashMap<String, u32>,
    /// Whether the personal PPA build was confirmed complete, so the PPA step
    /// can offer to skip a duplicate upload.
    pub personal_ppa_built: bool,
    /// Print machine-readable output where a step supports it.
    pub json: bool,
    /// Apply the dh-cargo compatibility quick-fix automatically.
    pub auto_fix: bool,
    /// Skip the `dch -r` editor in the staging step (the changelog is assumed
    /// final).
    pub no_edit: bool,
}

impl Ctx {
    /// Build a context for one workflow.
    pub fn new(params: BackportParams, repo_dir: &Path, mode: Mode) -> Self {
        let lp_bug = params.lp_bug_number.clone();
        let stage0_seed_ppa = None;
        Self {
            params,
            repo_dir: repo_dir.to_path_buf(),
            mode,
            lp_bug,
            stage0_seed_ppa,
            stage0_ppa_hint: None,
            ppa_uploads: HashMap::new(),
            personal_ppa_built: false,
            json: false,
            auto_fix: false,
            no_edit: false,
        }
    }

    /// Whether steps should return [`Step::WaitingForUser`] instead of
    /// prompting to continue.
    pub fn is_step_mode(&self) -> bool {
        self.mode == Mode::Step
    }

    pub fn rust_ver(&self) -> &RustVersion {
        &self.params.rust_version
    }

    pub fn rust_short(&self) -> ShortRustVersion {
        self.params.rust_version.short()
    }

    /// `rustc-X.Y`.
    pub fn pkg_name(&self) -> String {
        format!("rustc-{}", self.rust_short())
    }

    pub fn source_release(&self) -> &'static str {
        self.params.source_release.as_str()
    }

    pub fn source_series(&self) -> &'static str {
        self.params.source_release.series_number()
    }

    pub fn release(&self) -> &'static str {
        self.params.release.as_str()
    }

    pub fn target_series(&self) -> &'static str {
        self.params.release.series_number()
    }

    pub fn lpuser(&self) -> &str {
        &self.params.lpuser
    }

    pub fn git_remote(&self) -> &str {
        &self.params.git_remote
    }

    pub fn dry_run(&self) -> bool {
        self.params.dry_run
    }

    /// `<release>-X.Y`, the branch this backport is committed on.
    pub fn target_branch(&self) -> String {
        format!("{}-{}", self.release(), self.rust_short())
    }

    /// `<source_release>-X.Y`, the usual source branch.
    pub fn primary_source_branch(&self) -> String {
        format!("{}-{}", self.source_release(), self.rust_short())
    }

    /// `merge-X.Y`, the fallback source branch for a devel source release.
    pub fn fallback_source_branch(&self) -> String {
        format!("merge-{}", self.rust_short())
    }

    /// `rustc-X.Y-<release>`, the personal PPA name.
    pub fn ppa_name(&self) -> String {
        format!("{}-{}", self.pkg_name(), self.release())
    }

    pub fn changelog_path(&self) -> PathBuf {
        self.repo_dir.join("debian/changelog")
    }

    /// The package's parent directory (where tarballs and `.changes` files
    /// live).
    pub fn parent_dir(&self) -> PathBuf {
        self.repo_dir
            .parent()
            .unwrap_or(&self.repo_dir)
            .to_path_buf()
    }

    /// The version currently recorded in `debian/changelog`.
    pub fn current_version(&self) -> Result<String> {
        changelog::read_current_version(&self.changelog_path())
    }

    /// The target release as a validated [`UbuntuRelease`].
    pub fn target_release(&self) -> &UbuntuRelease {
        &self.params.release
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Ctx {
        let params = BackportParams::new(
            "1.92.1",
            "noble",
            "jammy",
            "jdoe",
            "foundations",
            Some("123"),
            false,
        )
        .unwrap();
        Ctx::new(params, Path::new("/tmp/rustc"), Mode::Step)
    }

    #[test]
    fn derived_names_match_the_workflow_conventions() {
        let c = ctx();
        assert_eq!(c.pkg_name(), "rustc-1.92");
        assert_eq!(c.target_branch(), "jammy-1.92");
        assert_eq!(c.primary_source_branch(), "noble-1.92");
        assert_eq!(c.fallback_source_branch(), "merge-1.92");
        assert_eq!(c.ppa_name(), "rustc-1.92-jammy");
        assert_eq!(c.target_series(), "22.04");
        assert_eq!(c.source_series(), "24.04");
        assert_eq!(c.parent_dir(), Path::new("/tmp"));
    }

    #[test]
    fn bug_number_is_carried_into_the_context() {
        assert_eq!(ctx().lp_bug.as_deref(), Some("123"));
    }
}
