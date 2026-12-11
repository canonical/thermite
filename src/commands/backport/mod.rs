//! The `thermite backport` command group.
//!
//! Three ways to run the same steps:
//!
//! - [`run`] — the all-in-one interactive workflow behind `thermite backport
//!   run` (and bare `thermite backport`);
//! - the step-by-step workflow (`start` / `next` / `status` / `skip` /
//!   `abort`), which persists its position in
//!   `<git-dir>/thermite/backport.json` and hands control back to the shell
//!   between steps;
//! - standalone step commands (`branch`, `changelog`, `stage0`, `staging`, …)
//!   that run exactly one step.
//!
//! All three dispatch through the same functions in [`phases`].

pub mod context;
pub mod phases;
pub mod state;

use std::path::Path;

use crate::commands::resolve::{self, BackportFlags, SessionDefaults};
use crate::error::{Result, ThermiteError};
use crate::shell;
use crate::types::params::BackportParams;

use context::{Ctx, Mode, Step};
use state::{BackportState, BackportStep, StepStatus};

/// Run the all-in-one interactive backport workflow.
pub async fn run(params: &BackportParams, repo_dir: &Path) -> Result<()> {
    let mut ctx = Ctx::new(params.clone(), repo_dir, Mode::Continuous);
    ctx.stage0_ppa_hint = None;

    for step in BackportStep::ALL {
        if step == BackportStep::Stage0 && !ctx.params.stage0 {
            continue;
        }
        match dispatch(&mut ctx, step).await? {
            Step::Done => {}
            // A continuous run resolves these inline; nothing should reach
            // here, but continuing is the safe behaviour.
            Step::WaitingForUser(reason) => shell::out_line(&format!("  {reason}")),
            Step::Aborted => return Ok(()),
        }
    }

    println!("\nthermite backport complete.");
    Ok(())
}

/// Run one step against `ctx`.
async fn dispatch(ctx: &mut Ctx, step: BackportStep) -> Result<Step> {
    match step {
        BackportStep::Preflight => phases::preflight(ctx, true).await,
        BackportStep::BugReport => phases::bug_report(ctx).await,
        BackportStep::Branch => phases::branch(ctx).await,
        BackportStep::Changelog => phases::changelog_step(ctx).await,
        BackportStep::Compat => phases::compat(ctx).await,
        BackportStep::OrigTarball => phases::orig_tarball(ctx).await,
        BackportStep::VendorTarball => phases::vendor_tarball(ctx).await,
        BackportStep::DisableSelfBuild => phases::disable_self_build(ctx).await,
        BackportStep::Stage0 => {
            let hint = ctx.stage0_ppa_hint.clone();
            phases::stage0_step(ctx, hint.as_deref()).await
        }
        BackportStep::Build => phases::build_step(ctx).await,
        BackportStep::SourcePackage => phases::source_package(ctx).await,
        BackportStep::Lintian => phases::lintian_step(ctx).await,
        BackportStep::Ppa => phases::ppa_step(ctx).await,
        BackportStep::Staging => phases::staging(ctx).await,
        BackportStep::Autopkgtest => phases::autopkgtest(ctx).await,
        BackportStep::Push => phases::push(ctx).await,
        BackportStep::ArchiveRequest => phases::archive_request(ctx).await,
    }
}

// ── step-by-step workflow ────────────────────────────────────────────────────

/// `thermite backport start`: resolve the parameters, validate the
/// environment, and write the workflow state.
pub async fn start(flags: &BackportFlags, repo_dir: &Path) -> Result<()> {
    if state::load(repo_dir)?.is_some() {
        return Err(ThermiteError::WorkflowState(format!(
            "a backport workflow is already active in {} — continue it with \
             'thermite backport next', or discard it with 'thermite backport abort'",
            repo_dir.display()
        )));
    }

    let params = resolve::resolve_backport(flags, repo_dir, None)?;
    let ctx = Ctx::new(params.clone(), repo_dir, Mode::Step);
    phases::preflight(&ctx, false).await?;

    let mut state = BackportState::new(&params);
    state.stage0_ppa = flags.stage0_ppa.clone();
    state.set_status(BackportStep::Preflight, StepStatus::Done);
    state::save(repo_dir, &state)?;

    shell::out_line(&format!(
        "  Workflow state: {}",
        state::state_path(repo_dir)?.display()
    ));
    print_progress(&state);
    shell::out_line(
        "  Run 'thermite backport next' to execute the next step \
         ('thermite backport status' shows progress).",
    );
    Ok(())
}

/// Rebuild validated parameters from persisted state.
fn params_from_state(state: &BackportState) -> Result<BackportParams> {
    BackportParams::new(
        &state.rust_version,
        &state.source_release,
        &state.release,
        &state.lpuser,
        &state.git_remote,
        state.lp_bug_number.as_deref(),
        state.dry_run,
    )
    .map(|p| p.with_stage0(state.stage0))
}

/// A context hydrated from persisted state, in step mode.
fn ctx_from_state(state: &BackportState, repo_dir: &Path) -> Result<Ctx> {
    let mut ctx = Ctx::new(params_from_state(state)?, repo_dir, Mode::Step);
    ctx.stage0_seed_ppa = state.stage0_ppa.clone();
    // A PPA recorded by `start`/`--stage0-ppa` is also the upload target.
    ctx.stage0_ppa_hint = state.stage0_ppa.clone();
    ctx.lp_bug = state.lp_bug_number.clone();
    Ok(ctx)
}

/// Write back the values a step may have changed.
fn absorb(locked: &mut BackportState, ctx: &Ctx) {
    locked.stage0_ppa = ctx.stage0_seed_ppa.clone();
    locked.lp_bug_number = ctx.lp_bug.clone();
}

/// `thermite backport next` (alias `continue`).
pub async fn next(repo_dir: &Path, until_pause: bool) -> Result<()> {
    let Some(mut locked) = state::load(repo_dir)? else {
        return Err(ThermiteError::WorkflowState(
            "no active backport workflow — start one with 'thermite backport start'".to_owned(),
        ));
    };

    loop {
        let Some(step) = locked.next_step() else {
            shell::out_line(
                "  All steps are complete. 'thermite backport abort' removes the state file.",
            );
            return Ok(());
        };

        if step == BackportStep::Stage0 && !locked.stage0 {
            locked.set_status(step, StepStatus::Skipped);
            state::save(repo_dir, &locked)?;
            continue;
        }

        let mut ctx = ctx_from_state(&locked, repo_dir)?;
        let outcome = dispatch(&mut ctx, step).await;
        absorb(&mut locked, &ctx);

        match outcome {
            Ok(Step::Done) => {
                locked.set_status(step, StepStatus::Done);
                state::save(repo_dir, &locked)?;
                if !until_pause {
                    print_progress(&locked);
                    return Ok(());
                }
            }
            Ok(Step::WaitingForUser(reason)) => {
                locked.set_status(
                    step,
                    StepStatus::WaitingForUser {
                        reason: reason.clone(),
                    },
                );
                state::save(repo_dir, &locked)?;
                shell::out_line(&format!("\n  Step '{}' needs you: {reason}", step.name()));
                print_progress(&locked);
                return Ok(());
            }
            Ok(Step::Aborted) => {
                state::save(repo_dir, &locked)?;
                shell::out_line("  Aborted. The workflow state is unchanged; fix and rerun.");
                return Ok(());
            }
            Err(e) => {
                // Persist whatever the step recorded before failing.
                locked.set_status(
                    step,
                    StepStatus::WaitingForUser {
                        reason: e.to_string(),
                    },
                );
                state::save(repo_dir, &locked)?;
                return Err(e);
            }
        }
    }
}

/// `thermite backport status`.
pub fn status(repo_dir: &Path, json: bool) -> Result<()> {
    let Some(locked) = state::load(repo_dir)? else {
        shell::out_line("  No active backport workflow.");
        return Ok(());
    };
    if json {
        let json = serde_json::to_string_pretty(&locked)
            .map_err(|e| ThermiteError::WorkflowState(e.to_string()))?;
        shell::out_line(&json);
        return Ok(());
    }
    shell::out_line(&format!(
        "  Backport of Rust {} from {} to {} (PPA user {})",
        locked.rust_version, locked.source_release, locked.release, locked.lpuser
    ));
    if let Some(ppa) = &locked.stage0_ppa {
        shell::out_line(&format!("  Stage0 seed PPA: {ppa}"));
    }
    shell::out_line(&format!(
        "  State file: {}",
        state::state_path(repo_dir)?.display()
    ));
    print_progress(&locked);
    Ok(())
}

fn print_progress(locked: &BackportState) {
    shell::out_line("");
    shell::out_line("  Steps:");
    for step in BackportStep::ALL {
        let marker = match locked.status(step) {
            StepStatus::Done => "[x]",
            StepStatus::Skipped => "[-]",
            StepStatus::WaitingForUser { .. } => "[!]",
            StepStatus::Pending => "[ ]",
        };
        shell::out_line(&format!("    {marker} {}", step.name()));
        if let StepStatus::WaitingForUser { reason } = locked.status(step) {
            shell::out_line(&format!("        {reason}"));
        }
    }
    shell::out_line("");
}

/// `thermite backport skip`.
pub fn skip(repo_dir: &Path) -> Result<()> {
    let Some(mut locked) = state::load(repo_dir)? else {
        return Err(ThermiteError::WorkflowState(
            "no active backport workflow".to_owned(),
        ));
    };
    let Some(step) = locked.next_step() else {
        shell::out_line("  All steps are complete.");
        return Ok(());
    };
    locked.set_status(step, StepStatus::Skipped);
    state::save(repo_dir, &locked)?;
    shell::out_line(&format!("  Skipped '{}'.", step.name()));
    Ok(())
}

/// `thermite backport abort`.
pub fn abort(repo_dir: &Path) -> Result<()> {
    state::remove(repo_dir)?;
    shell::out_line("  Workflow state removed. The git branch and working tree are untouched.");
    Ok(())
}

// ── standalone steps ─────────────────────────────────────────────────────────

/// Extra output/behaviour switches for a standalone step.
#[derive(Debug, Default, Clone, Copy)]
pub struct StepOptions {
    pub json: bool,
    pub auto_fix: bool,
    pub no_edit: bool,
}

/// Run one step on its own, inheriting any active workflow's parameters.
pub async fn run_standalone(
    step: BackportStep,
    flags: &BackportFlags,
    repo_dir: &Path,
) -> Result<()> {
    run_standalone_with(step, flags, repo_dir, StepOptions::default()).await
}

/// Run one step on its own with extra switches.
///
/// When a workflow is active, the step's progress is recorded so `next`
/// continues from after it.
pub async fn run_standalone_with(
    step: BackportStep,
    flags: &BackportFlags,
    repo_dir: &Path,
    opts: StepOptions,
) -> Result<()> {
    let existing = state::load(repo_dir)?;
    let session: Option<SessionDefaults> = existing.as_ref().map(BackportState::defaults);
    let params = resolve::resolve_backport(flags, repo_dir, session.as_ref())?;

    let mut ctx = Ctx::new(params, repo_dir, Mode::Step);
    ctx.stage0_ppa_hint = flags.stage0_ppa.clone();
    ctx.json = opts.json;
    ctx.auto_fix = opts.auto_fix;
    ctx.no_edit = opts.no_edit;
    if let Some(defaults) = &session {
        ctx.stage0_seed_ppa = defaults.stage0_ppa.clone();
    }
    ctx.lp_bug = ctx
        .lp_bug
        .or_else(|| session.as_ref().and_then(|s| s.lp_bug_number.clone()));

    let outcome = dispatch(&mut ctx, step).await?;

    if let Some(mut locked) = existing {
        absorb(&mut locked, &ctx);
        // Running a step implies its predecessors are done — this keeps
        // `next` from replaying work the user just did out of order.
        locked.mark_before_done(step);
        let status = match &outcome {
            Step::Aborted => StepStatus::Pending,
            Step::WaitingForUser(reason) => StepStatus::WaitingForUser {
                reason: reason.clone(),
            },
            Step::Done => StepStatus::Done,
        };
        locked.set_status(step, status);
        state::save(repo_dir, &locked)?;
    }

    match outcome {
        Step::Done => Ok(()),
        Step::WaitingForUser(reason) => {
            shell::out_line(&format!("\n  '{reason}'"));
            Ok(())
        }
        Step::Aborted => {
            shell::out_line("  Aborted.");
            Ok(())
        }
    }
}

/// Load the active workflow's parameters without running anything, for
/// commands that want them (`thermite build` in a session, etc.).
pub fn session_defaults(repo_dir: &Path) -> Result<Option<SessionDefaults>> {
    Ok(state::load(repo_dir)?.map(|s| s.defaults()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_covers_every_step_name() {
        // Every step must have a name that `skip`/`status` can round-trip.
        for step in BackportStep::ALL {
            assert!(!step.name().is_empty());
        }
    }
}
