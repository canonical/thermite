//! Persistent state for the step-by-step (`git rebase -i`-style) workflow.
//!
//! The state file lives in the repository's git directory
//! (`<git-dir>/thermite/backport.json`), never in the source tree: a
//! `.thermite/` directory inside the package would break `dpkg-source -b`
//! with "unrepresentable changes to source" and show up in `git status`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::commands::resolve::SessionDefaults;
use crate::error::{Result, ThermiteError};

/// One step of the backport workflow, in execution order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackportStep {
    Preflight,
    BugReport,
    Branch,
    Changelog,
    Compat,
    OrigTarball,
    VendorTarball,
    DisableSelfBuild,
    Stage0,
    Build,
    SourcePackage,
    Lintian,
    Ppa,
    Staging,
    Autopkgtest,
    Push,
    ArchiveRequest,
}

impl BackportStep {
    /// Every step, in execution order.
    pub const ALL: [BackportStep; 17] = [
        BackportStep::Preflight,
        BackportStep::BugReport,
        BackportStep::Branch,
        BackportStep::Changelog,
        BackportStep::Compat,
        BackportStep::OrigTarball,
        BackportStep::VendorTarball,
        BackportStep::DisableSelfBuild,
        BackportStep::Stage0,
        BackportStep::Build,
        BackportStep::SourcePackage,
        BackportStep::Lintian,
        BackportStep::Ppa,
        BackportStep::Staging,
        BackportStep::Autopkgtest,
        BackportStep::Push,
        BackportStep::ArchiveRequest,
    ];

    /// Stable machine-readable name, also used by `thermite backport status`.
    pub fn name(self) -> &'static str {
        match self {
            BackportStep::Preflight => "preflight",
            BackportStep::BugReport => "bug-report",
            BackportStep::Branch => "branch",
            BackportStep::Changelog => "changelog",
            BackportStep::Compat => "compat",
            BackportStep::OrigTarball => "orig-tarball",
            BackportStep::VendorTarball => "vendor-tarball",
            BackportStep::DisableSelfBuild => "disable-self-build",
            BackportStep::Stage0 => "stage0",
            BackportStep::Build => "build",
            BackportStep::SourcePackage => "source-package",
            BackportStep::Lintian => "lintian",
            BackportStep::Ppa => "ppa",
            BackportStep::Staging => "staging",
            BackportStep::Autopkgtest => "autopkgtest",
            BackportStep::Push => "push",
            BackportStep::ArchiveRequest => "archive-request",
        }
    }
}

/// How far a step got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum StepStatus {
    Pending,
    /// The step needs the user (or an agent) to act; carries the reason.
    WaitingForUser {
        reason: String,
    },
    Done,
    Skipped,
}

impl StepStatus {
    /// Whether the step counts as finished for progress purposes.
    fn is_finished(&self) -> bool {
        matches!(self, StepStatus::Done | StepStatus::Skipped)
    }
}

/// Serialized workflow state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackportState {
    pub rust_version: String,
    pub source_release: String,
    pub release: String,
    pub lpuser: String,
    pub git_remote: String,
    pub lp_bug_number: Option<String>,
    pub dry_run: bool,
    pub stage0: bool,
    pub stage0_ppa: Option<String>,
    /// Status per step, aligned with [`BackportStep::ALL`].
    pub steps: Vec<StepStatus>,
}

impl BackportState {
    /// Create fresh state for a set of parameters.
    pub fn new(params: &crate::types::params::BackportParams) -> Self {
        Self {
            rust_version: params.rust_version.to_string(),
            source_release: params.source_release.as_str().to_owned(),
            release: params.release.as_str().to_owned(),
            lpuser: params.lpuser.clone(),
            git_remote: params.git_remote.clone(),
            lp_bug_number: params.lp_bug_number.clone(),
            dry_run: params.dry_run,
            stage0: params.stage0,
            stage0_ppa: None,
            steps: vec![StepStatus::Pending; BackportStep::ALL.len()],
        }
    }

    /// The values a later invocation can reuse.
    pub fn defaults(&self) -> SessionDefaults {
        SessionDefaults {
            rust_version: Some(self.rust_version.clone()),
            source_release: Some(self.source_release.clone()),
            release: Some(self.release.clone()),
            lpuser: Some(self.lpuser.clone()),
            git_remote: Some(self.git_remote.clone()),
            lp_bug_number: self.lp_bug_number.clone(),
            stage0: self.stage0,
            stage0_ppa: self.stage0_ppa.clone(),
        }
    }

    fn index(step: BackportStep) -> usize {
        BackportStep::ALL
            .iter()
            .position(|s| *s == step)
            .expect("every step is in BackportStep::ALL")
    }

    pub fn status(&self, step: BackportStep) -> &StepStatus {
        &self.steps[Self::index(step)]
    }

    pub fn set_status(&mut self, step: BackportStep, status: StepStatus) {
        let i = Self::index(step);
        self.steps[i] = status;
    }

    /// The first step that is neither done nor skipped.
    pub fn next_step(&self) -> Option<BackportStep> {
        BackportStep::ALL
            .iter()
            .zip(&self.steps)
            .find(|(_, status)| !status.is_finished())
            .map(|(step, _)| *step)
    }

    /// Mark every step before `step` as done (used when a standalone command
    /// performs work out of order).
    pub fn mark_before_done(&mut self, step: BackportStep) {
        let upto = Self::index(step);
        for status in &mut self.steps[..upto] {
            if !status.is_finished() {
                *status = StepStatus::Done;
            }
        }
    }

    /// Whether the workflow is complete.
    pub fn is_complete(&self) -> bool {
        self.steps.iter().all(StepStatus::is_finished)
    }
}

/// `<git-dir>/thermite/backport.json` for `repo_dir`.
pub fn state_path(repo_dir: &Path) -> Result<PathBuf> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--absolute-git-dir"])
        .current_dir(repo_dir)
        .output()
        .map_err(ThermiteError::Io)?;
    if !output.status.success() {
        return Err(ThermiteError::WorkflowState(format!(
            "{} is not a git repository: {}",
            repo_dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let git_dir = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok(PathBuf::from(git_dir)
        .join("thermite")
        .join("backport.json"))
}

/// Load the active state, if any.
pub fn load(repo_dir: &Path) -> Result<Option<BackportState>> {
    let path = state_path(repo_dir)?;
    match std::fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content)
            .map(Some)
            .map_err(|e| ThermiteError::WorkflowState(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Save the state, atomically (write a temporary file, then rename).
pub fn save(repo_dir: &Path, state: &BackportState) -> Result<()> {
    let path = state_path(repo_dir)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| ThermiteError::WorkflowState(e.to_string()))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Delete the state file (no-op when absent).
pub fn remove(repo_dir: &Path) -> Result<()> {
    let path = state_path(repo_dir)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::params::BackportParams;

    fn scratch_repo(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "thermite-state-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .unwrap();
        dir
    }

    fn params() -> BackportParams {
        BackportParams::new(
            "1.92.1",
            "noble",
            "jammy",
            "jdoe",
            "foundations",
            None,
            false,
        )
        .unwrap()
    }

    #[test]
    fn step_names_are_unique_and_match_all() {
        assert_eq!(BackportStep::ALL.len(), 17);
        let mut names: Vec<&str> = BackportStep::ALL.iter().map(|s| s.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), BackportStep::ALL.len());
    }

    #[test]
    fn next_step_skips_finished_steps() {
        let mut state = BackportState::new(&params());
        assert_eq!(state.next_step(), Some(BackportStep::Preflight));
        state.set_status(BackportStep::Preflight, StepStatus::Done);
        state.set_status(BackportStep::BugReport, StepStatus::Skipped);
        assert_eq!(state.next_step(), Some(BackportStep::Branch));
    }

    #[test]
    fn waiting_for_user_counts_as_unfinished() {
        let mut state = BackportState::new(&params());
        state.set_status(
            BackportStep::Preflight,
            StepStatus::WaitingForUser {
                reason: "fix it".to_owned(),
            },
        );
        assert_eq!(state.next_step(), Some(BackportStep::Preflight));
        assert!(!state.is_complete());
    }

    #[test]
    fn state_roundtrips_through_disk() {
        let dir = scratch_repo("roundtrip");
        let mut state = BackportState::new(&params());
        state.set_status(BackportStep::Preflight, StepStatus::Done);
        state.stage0_ppa = Some("jdoe/seed".to_owned());
        save(&dir, &state).unwrap();

        let loaded = load(&dir).unwrap().expect("state file must exist");
        assert_eq!(loaded.rust_version, "1.92.1");
        assert_eq!(loaded.stage0_ppa.as_deref(), Some("jdoe/seed"));
        assert_eq!(loaded.status(BackportStep::Preflight), &StepStatus::Done);

        remove(&dir).unwrap();
        assert!(load(&dir).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn defaults_carry_the_parameters() {
        let state = BackportState::new(&params().with_stage0(true));
        let defaults = state.defaults();
        assert_eq!(defaults.lpuser.as_deref(), Some("jdoe"));
        assert!(defaults.stage0);
    }

    #[test]
    fn state_path_is_inside_the_git_dir() {
        let dir = scratch_repo("path");
        let path = state_path(&dir).unwrap();
        assert!(path.starts_with(std::fs::canonicalize(&dir).unwrap_or(dir.clone())));
        assert!(path.ends_with("thermite/backport.json"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
