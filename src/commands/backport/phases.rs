//! One function per backport step.
//!
//! Each step does its work and returns a [`Step`]. Steps never loop on user
//! retries of *another* step; the continuous runner in `mod.rs` owns that
//! ordering, so the same function can also be invoked directly by a standalone
//! command or by `thermite backport next`.

use std::path::Path;

use tracing::info;

use crate::commands::build as build_cmd;
use crate::commands::ppa as ppa_cmd;
use crate::error::{Result, ThermiteError};
use crate::shell;
use crate::steps::{
    build, changelog, compat, git, launchpad, ppa, stage0, tarball_fetch, uscan, vendor,
};
use crate::types::ubuntu::UbuntuRelease;
use crate::ui::{
    confirm_sink, print_info_box, print_phase_banner, print_phase_header, print_tool_checks,
    prompt_input, prompt_select,
};

use super::context::{Ctx, Step};

/// Required external tools for the backport workflow.
const REQUIRED_TOOLS: &[&str] = &[
    "git",
    "dch",
    "uscan",
    "quilt",
    "dpkg-buildpackage",
    "lintian",
    "sbuild",
    "cargo",
    "rustup",
    "dput",
    "ppa",
];

/// The foundations commit that disables dh-cargo (commenting it out of
/// Build-Depends and removing the dh-cargo-vendored-sources invocation from
/// debian/rules), offered as a Phase 4 quick-fix when the dh-cargo gate fails.
const DH_CARGO_FIX_COMMIT: &str = "48d9838aee73b5e49d53d8cf309e9e09da965226";

/// The branch `DH_CARGO_FIX_COMMIT` lives on; display-only (the pick uses the
/// immutable SHA, which is local after Phase 2's `git fetch --all`).
const DH_CARGO_FIX_SOURCE: &str = "foundations/jammy-1.92";

// ── Per-phase documentation ───────────────────────────────────────────────────

/// Base URL for the official backport-rust documentation page.
const DOCS_BASE: &str = "https://documentation.ubuntu.com/project/maintainers/niche-package-maintenance/rustc/backport-rust/";

/// A concise explanation and documentation anchor for a single workflow phase.
///
/// Shown when the user passes `-vv` (`verbosity >= 2`).
struct PhaseDoc {
    /// One-to-three sentence plain-English explanation of what this phase does
    /// and why it exists.
    explanation: &'static str,
    /// Fragment anchor on [`DOCS_BASE`] that points to the relevant section.
    anchor: &'static str,
}

/// Per-phase documentation, indexed by phase number.
const PHASE_DOCS: &[PhaseDoc] = &[
    // Phase 0 — Preflight
    PhaseDoc {
        explanation: "Verifies that every required tool is on PATH and that the working \
            directory is the root of a Debian source package (contains debian/changelog \
            and debian/watch). Failing fast here prevents partial state from being written \
            to the repository.",
        anchor: "#backport-process",
    },
    // Phase 1 — Bug Report
    PhaseDoc {
        explanation: "Backports are either 'priority' (a downstream package such as Firefox \
            or Chromium needs this Rust version in the Ubuntu Archive) or 'proactive' \
            (pre-building the bootstrapping chain for future use). Priority backports \
            require a Launchpad bug targeting every series in the chain so that each \
            intermediate backport can be tracked independently.",
        anchor: "#launchpad-bug-report",
    },
    // Phase 2 — Git Branch
    PhaseDoc {
        explanation: "Creates a local branch '<release>-X.Y' from '<source_release>-X.Y' for \
            stable-to-stable backports. When backporting from the current devel \
            release, the '<source_release>-X.Y' branch does not exist yet — the \
            authoritative source lives on 'merge-X.Y' instead, and thermite \
            probes the Foundations remote to pick the right branch automatically. \
            Backports must go one release at a time (e.g. Noble→Jammy, never \
            Questing→Jammy directly) to isolate release-specific failures and \
            provide stable checkpoints. The branch is not pushed to the \
            Foundations repository until Phase 14, after autopkgtests pass.",
        anchor: "#setup",
    },
    // Phase 3 — Changelog
    PhaseDoc {
        explanation: "The backport version encodes the target release number twice: once in \
            the upstream component (e.g. '+dfsg~22.04') and once in the Debian revision \
            (e.g. '~22.04.1'). This ensures the backport version sorts strictly lower than \
            the same package on any newer Ubuntu release, preventing accidental upgrades \
            across series.",
        anchor: "#changelog-version",
    },
    // Phase 4 — Compatibility Checks
    PhaseDoc {
        explanation: "The target release's archive may have older versions of build \
            dependencies than the source release's packaging assumes. Six compatibility \
            checks are performed in order before tarball generation: \
            (1) LLVM version, (2) libgit2 version, (3) dh-cargo availability, \
            (4) pkgconf availability, (5) cmake version, (6) debhelper-compat level. \
            Each check infers the required version from the source packaging, queries \
            the archive via the Launchpad API, and reports whether action is needed. Fixes are \
            applied before the orig tarball is generated so that vendored sources \
            (e.g. LLVM, libgit2) are included in a single uscan run.",
        anchor: "#common-backporting-changes",
    },
    // Phase 5 — Orig Tarball
    PhaseDoc {
        explanation: "uscan downloads and filters the upstream Rust source according to \
            'Files-Excluded' in debian/copyright. If LLVM or libgit2 vendoring is needed \
            (see the compatibility checks in Phase 4), 'Files-Excluded' must be edited first \
            and the tarball regenerated before running this phase. The tarball is renamed to include \
            '~<series>' so its filename matches the backport version string.",
        anchor: "#generating-the-orig-tarball",
    },
    // Phase 6 — Vendor Tarball
    PhaseDoc {
        explanation: "Generates the orig-vendor tarball containing filtered Cargo crate \
            dependencies. This requires a local Rust toolchain at the exact patch version \
            being packaged (installed via rustup). Only applies to Rust 1.89 and later; \
            earlier versions bundle vendored crates directly in the orig tarball.",
        anchor: "#generating-the-orig-vendor-tarball",
    },
    // Phase 7 — Disable Self-Build Test
    PhaseDoc {
        explanation: "The 'RUST_TEST_SELFBUILD=1' autopkgtest rebuilds the compiler using \
            the just-packaged toolchain. For backports — especially those that vendor LLVM \
            — this test is resource-intensive and routinely times out on the autopkgtest \
            infrastructure. The internal stage1→stage2 bootstrap that happens during the \
            regular build is sufficient validation for backports.",
        anchor: "#disabling-autopkgtest-self-build-test",
    },
    // Phase 8 — Local Build
    PhaseDoc {
        explanation: "Validates the packaging by building it. The default is a local \
            'sbuild' build in a clean chroot on the host architecture ('quilt pop -a' \
            runs first so sbuild applies patches from scratch); most compatibility \
            failures surface here and can be fixed iteratively. Alternatively the \
            personal PPA itself can serve as the build environment: thermite appends \
            a '~ppaN' suffix to the version, builds the source package, and uploads \
            it to 'ppa:<lpuser>/<ppa-name>' — fixes are re-uploaded with an \
            automatically incremented '~ppaN', and PPA-specific changes are never \
            committed to the branch.",
        anchor: "#local-build-and-bugfixing",
    },
    // Phase 9 — Build Source Package
    PhaseDoc {
        explanation: "Prepares the installable source package (.dsc + tarballs) in the \
            parent directory by resetting quilt state, cleaning prior build artifacts, \
            and running 'dpkg-buildpackage -S'. The resulting .dsc is the input for \
            Phase 10 (lintian) and all subsequent upload steps.",
        anchor: "#local-build-and-bugfixing",
    },
    // Phase 10 — Lintian
    PhaseDoc {
        explanation: "Lintian checks the source package for Debian policy compliance \
            before spending build time on a full multi-architecture PPA build. Several tags \
            are expected for versioned rustc packages (e.g. 'field-too-long \
            Vendored-Sources-Rust') and can be safely ignored; all others must be fixed \
            or overridden with a justifying comment.",
        anchor: "#lintian",
    },
    // Phase 11 — PPA Build
    PhaseDoc {
        explanation: "A personal Launchpad PPA validates all supported architectures, \
            including riscv64 which runs under emulation (expect 5–10× slower builds than \
            on native architectures). PPA Ubuntu-dependencies must be set to 'Security' \
            (not 'Proposed') because backports target the security pocket. If the bootstrap \
            compiler is only in the staging PPA, add ppa:rust-toolchain/staging as an \
            explicit PPA dependency.",
        anchor: "#ppa-build",
    },
    // Phase 12 — Staging PPA Upload
    PhaseDoc {
        explanation: "ppa:rust-toolchain/staging is the integration point for the entire \
            bootstrapping chain — every subsequent backport in the chain depends on what is \
            published here. The ~ppa<N> suffix is removed and the changelog entry must \
            enumerate every change made during the backport; a description of \
            'Backport to <release>' alone is not sufficient for reviewers.",
        anchor: "#uploading-the-backport-to-the-staging-ppa",
    },
    // Phase 13 — Autopkgtests
    PhaseDoc {
        explanation: "Triggers autopkgtest runs for all architectures against the staging \
            PPA using the 'ppa tests' command. Every test except the disabled self-build \
            test must pass on every architecture before proceeding. Do not push the branch \
            or request an archive upload until this phase is green.",
        anchor: "#autopkgtests",
    },
    // Phase 14 — Push Branch
    PhaseDoc {
        explanation: "The completed branch is pushed to the Foundations repository only \
            after autopkgtests pass. This ordering guarantees that the branch on 'origin' \
            always represents a verified, shippable state. The branch is the authoritative \
            record of what was done and must be referenced in any Archive upload request.",
        anchor: "#backport-process",
    },
    // Phase 15 — Archive Upload
    PhaseDoc {
        explanation: "Archive upload is only required for priority backports where a \
            downstream package (Firefox, Chromium, etc.) needs this Rust version in the \
            Ubuntu Archive. For proactive backports that are simply pre-building the \
            bootstrapping chain, publishing to the staging PPA is sufficient. Contact the \
            Ubuntu Security team with the bug link, staging PPA link, and package version.",
        anchor: "#uploading-the-backport-to-the-archive-optional",
    },
];

/// Print per-phase documentation when verbosity is >= 2 (`-vv`).
pub fn print_phase_explanation(phase: usize) {
    if crate::shell::verbosity() < 2 {
        return;
    }
    let Some(doc) = PHASE_DOCS.get(phase) else {
        return;
    };
    print_info_box(
        "About this phase",
        &[
            doc.explanation,
            "",
            &format!("Documentation: {DOCS_BASE}{}", doc.anchor),
        ],
    );
}

// ── Phase 0: preflight ────────────────────────────────────────────────────────

/// Verify tools and package layout, then show the parameters.
///
/// `confirm` makes the step ask "Proceed with these parameters?"; `start`
/// passes `false` because it only wants the validation.
pub async fn preflight(ctx: &Ctx, confirm: bool) -> Result<Step> {
    print_phase_header(0, "Preflight Checks");
    print_phase_explanation(0);

    let tool_checks: Vec<(&str, bool)> = REQUIRED_TOOLS
        .iter()
        .map(|t| (*t, shell::which(t).is_ok()))
        .collect();
    print_tool_checks(&tool_checks);
    let missing_tools: Vec<&str> = tool_checks
        .iter()
        .filter(|(_, found)| !found)
        .map(|(name, _)| *name)
        .collect();
    if !missing_tools.is_empty() {
        eprintln!("The following required tools were not found on PATH:");
        for t in &missing_tools {
            eprintln!("  \u{2717} {t}");
        }
        return Err(ThermiteError::CommandNotFound(missing_tools.join(", ")));
    }

    if !ctx.changelog_path().exists() || !ctx.repo_dir.join("debian/watch").exists() {
        return Err(ThermiteError::NotADebianPackageRoot(
            ctx.repo_dir.display().to_string(),
        ));
    }

    println!();

    let pkg_name = ctx.pkg_name();
    let bugs_url = format!("https://bugs.launchpad.net/ubuntu/+source/{pkg_name}");
    let bug_display = ctx
        .lp_bug
        .as_deref()
        .map(|b| format!("#{b}"))
        .unwrap_or_else(|| "(none — proactive backport)".to_owned());

    print_info_box(
        "Backport Parameters",
        &[
            &format!("  Rust version     : {} ({pkg_name})", ctx.rust_ver()),
            &format!(
                "  Source release   : {} (series {})",
                ctx.source_release(),
                ctx.source_series()
            ),
            &format!(
                "  Target release   : {} (series {})",
                ctx.release(),
                ctx.target_series()
            ),
            &format!("  Launchpad user   : {}", ctx.lpuser()),
            &format!("  Git remote       : {}", ctx.git_remote()),
            &format!("  LP bug number    : {bug_display}"),
            &format!("  Open bugs        : {bugs_url}"),
            &format!("  Repo dir         : {}", ctx.repo_dir.display()),
        ],
    );

    if ctx.params.source_release_is_devel_alias {
        println!(
            "  Note: --source-release 'devel' resolved to '{}' \
             (current Ubuntu development release).",
            ctx.source_release()
        );
    }

    // ── One-release-at-a-time adjacency check ─────────────────────────────
    let source_pos = ctx.params.source_release.chain_position();
    let target_pos = ctx.target_release().chain_position();
    let proceed_prompt = match (source_pos, target_pos) {
        (Some(sp), Some(tp)) => {
            let distance = sp.abs_diff(tp);
            if distance <= 1 {
                "Proceed with these parameters?"
            } else {
                let (upper, lower) = if sp > tp { (sp, tp) } else { (tp, sp) };
                let chain = UbuntuRelease::backport_chain();
                let skipped: Vec<String> = chain[lower + 1..upper]
                    .iter()
                    .map(|info| {
                        let kind = if info.code_name_short == UbuntuRelease::devel() {
                            "devel"
                        } else {
                            "LTS"
                        };
                        format!(
                            "  - {} (series {}, {kind})",
                            info.code_name_short, info.version
                        )
                    })
                    .collect();
                let skipped_block = skipped.join("\n");
                print_info_box(
                    "Multi-step backport detected",
                    &[
                        &format!(
                            "  Source : {} (series {}, {})",
                            ctx.source_release(),
                            ctx.source_series(),
                            if ctx.params.source_release.is_devel() {
                                "devel"
                            } else {
                                "LTS"
                            }
                        ),
                        &format!(
                            "  Target : {} (series {}, {})",
                            ctx.release(),
                            ctx.target_series(),
                            if ctx.target_release().is_devel() {
                                "devel"
                            } else {
                                "LTS"
                            }
                        ),
                        "",
                        "This backport spans more than one release on the LTS+devel chain:",
                        &skipped_block,
                        "",
                        "Backporting one release at a time is recommended so that \
                         release-specific failures are isolated and each step has a \
                         stable checkpoint. Backport through each skipped release \
                         in turn before attempting this longer hop.",
                    ],
                );
                "Proceed with this multi-step backport anyway?"
            }
        }
        _ => {
            let non_lts: Vec<String> = [
                (&ctx.params.source_release, "source"),
                (&ctx.params.release, "target"),
            ]
            .iter()
            .filter(|(r, _)| r.chain_position().is_none())
            .map(|(r, role)| {
                format!(
                    "  - {role}: {} (series {}, non-LTS, non-devel)",
                    r.as_str(),
                    r.series_number()
                )
            })
            .collect();
            print_info_box(
                "Non-LTS release in backport",
                &[
                    "Backports normally target Ubuntu LTS releases. The following \
                     release(s) in this backport are not LTS and not the current \
                     devel release:",
                    &non_lts.join("\n"),
                    "",
                    "The one-release-at-a-time check only applies to the LTS+devel \
                     chain and is skipped here. Proceed with caution — non-LTS \
                     releases may not have the full bootstrapping chain available.",
                ],
            );
            "Proceed with these parameters?"
        }
    };

    if confirm && prompt_select(proceed_prompt, &["Proceed", "Abort"], 0) != 0 {
        println!("Aborted.");
        return Ok(Step::Aborted);
    }
    Ok(Step::Done)
}

// ── Phase 1: bug report ───────────────────────────────────────────────────────

pub async fn bug_report(ctx: &mut Ctx) -> Result<Step> {
    print_phase_header(1, "Create a Bug Report");
    print_phase_explanation(1);

    let pkg_name = ctx.pkg_name();
    let bugs_url = format!("https://bugs.launchpad.net/ubuntu/+source/{pkg_name}");
    let filebug_url = format!("{bugs_url}/+filebug");

    match ctx.lp_bug.clone() {
        Some(bug) => {
            print_info_box(
                "Launchpad bug",
                &[
                    &format!("LP bug #{bug} has been provided on the command line."),
                    "",
                    &format!("Check for existing open bugs against {pkg_name} first:"),
                    &format!("  {bugs_url}"),
                    "",
                    "If no suitable bug exists yet, file one at:",
                    &format!("  {filebug_url}"),
                    "",
                    "If backporting across multiple releases, target the bug to all affected series so each intermediate backport can be tracked.",
                ],
            );
            if prompt_select(
                "Confirm bug status, then continue.",
                &["Continue", "Abort"],
                0,
            ) != 0
            {
                println!("Aborted.");
                return Ok(Step::Aborted);
            }
        }
        None => {
            print_info_box(
                "Proactive backport — bug report optional",
                &[
                    "No LP bug number was provided. This is fine for proactive backports.",
                    "",
                    &format!(
                        "First, check whether there are already open bugs against {pkg_name}:"
                    ),
                    &format!("  {bugs_url}"),
                    "",
                    "If this backport is for a specific reason (e.g. a package that needs a newer Rust to build), file a Launchpad bug:",
                    &format!("  {filebug_url}"),
                    "",
                    "All backports (with or without a bug) are uploaded to the staging PPA:",
                    "  https://launchpad.net/~rust-toolchain/+archive/ubuntu/staging/",
                ],
            );
            match prompt_select(
                "How would you like to proceed with bug tracking?",
                &[
                    "Continue without a bug report (proactive backport)",
                    "Enter a Launchpad bug number",
                    "Abort",
                ],
                0,
            ) {
                0 => { /* continue with lp_bug = None */ }
                1 => loop {
                    let input = prompt_input("LP bug number (digits only):");
                    if input.is_empty() {
                        println!("  Bug number cannot be empty. Please try again.");
                        continue;
                    }
                    if !input.chars().all(|c| c.is_ascii_digit()) {
                        println!("  Bug number must contain only digits. Please try again.");
                        continue;
                    }
                    println!(
                        "  LP bug: https://bugs.launchpad.net/ubuntu/+source/rustc/+bug/{input}"
                    );
                    ctx.lp_bug = Some(input);
                    break;
                },
                _ => {
                    println!("\n  Aborted.");
                    return Ok(Step::Aborted);
                }
            }
        }
    }
    Ok(Step::Done)
}

// ── Phase 2: git branch ───────────────────────────────────────────────────────

/// Pure decision logic for the source-branch resolver used in Phase 2.
///
/// Given the two candidate branch names (`primary` = `<source_release>-X.Y`,
/// `fallback` = `merge-X.Y`) and whether each exists on the remote, return the
/// branch name to check out, or `None` if neither exists (in which case the
/// caller prompts the user for a branch name interactively).
fn resolve_source_branch_name<'a>(
    primary: &'a str,
    fallback: &'a str,
    has_primary: bool,
    has_fallback: bool,
) -> Option<&'a str> {
    if has_primary {
        Some(primary)
    } else if has_fallback {
        Some(fallback)
    } else {
        None
    }
}

pub async fn branch(ctx: &Ctx) -> Result<Step> {
    print_phase_header(2, "Set Up Git Branch");
    print_phase_explanation(2);

    let repo_dir = ctx.repo_dir.as_path();
    let target_branch = ctx.target_branch();

    if git::branch_exists(repo_dir, &target_branch).await? {
        if git::current_branch(repo_dir).await? == target_branch {
            println!("  Branch '{target_branch}' already exists and is checked out; continuing.");
        } else {
            print_info_box(
                &format!("Branch '{target_branch}' already exists"),
                &[
                    "A previous run may have been interrupted after this branch was created.",
                    "",
                    &format!(
                        "Switching to '{target_branch}' and continuing from where it left off."
                    ),
                    "Skipping 'git fetch --all' since the branch is already local.",
                    &format!("To start fresh instead, exit and run: git branch -D {target_branch}"),
                ],
            );
            if prompt_select(
                &format!("Switch to '{target_branch}' and continue?"),
                &["Switch and continue", "Abort"],
                0,
            ) != 0
            {
                println!(
                    "\n  Aborted. Delete the branch with \
                     'git branch -D {target_branch}' then rerun."
                );
                return Ok(Step::Aborted);
            }
            info!("switching to existing branch {target_branch}");
            git::checkout_branch(repo_dir, &target_branch).await?;
            println!("  Switched to existing branch '{target_branch}'.");
        }
    } else {
        info!("fetching all remotes");
        git::fetch_all(repo_dir).await?;

        let git_remote = ctx.git_remote();
        let primary_source_branch = ctx.primary_source_branch();
        let fallback_source_branch = ctx.fallback_source_branch();
        let is_devel_source = ctx.params.source_release.is_devel();
        let has_primary =
            git::remote_branch_exists(repo_dir, git_remote, &primary_source_branch).await?;
        let has_fallback =
            git::remote_branch_exists(repo_dir, git_remote, &fallback_source_branch).await?;

        let mut source_from_remote = false;
        let resolved_source_branch: String = match resolve_source_branch_name(
            &primary_source_branch,
            &fallback_source_branch,
            has_primary,
            has_fallback,
        ) {
            Some(branch) => {
                source_from_remote = true;
                if branch == fallback_source_branch {
                    if is_devel_source {
                        print_info_box(
                            "Backporting from the current devel release",
                            &[
                                &format!(
                                    "  {} is the current Ubuntu development release.",
                                    ctx.source_release()
                                ),
                                &format!(
                                    "  No '{primary_source_branch}' branch exists yet on '{git_remote}';"
                                ),
                                &format!(
                                    "  using the authoritative development branch '{fallback_source_branch}' instead."
                                ),
                                "",
                                &format!(
                                    "  Once {} is released, a '{primary_source_branch}' branch",
                                    ctx.source_release()
                                ),
                                "  will be created and this fallback will no longer be needed.",
                            ],
                        );
                    } else {
                        print_info_box(
                            "Source branch fallback",
                            &[
                                &format!(
                                    "  No '{primary_source_branch}' branch found on '{git_remote}'."
                                ),
                                &format!(
                                    "  Falling back to '{fallback_source_branch}' as the source branch."
                                ),
                            ],
                        );
                    }
                }
                branch.to_owned()
            }
            None => {
                print_info_box(
                    "Source branch not found",
                    &[
                        &format!(
                            "Neither '{primary_source_branch}' nor '{fallback_source_branch}' exists on '{git_remote}'."
                        ),
                        "",
                        "This may mean:",
                        &format!(
                            "  - the source release backport has not been pushed to '{git_remote}' yet, or"
                        ),
                        "  - the source release uses a non-standard branch naming convention.",
                        "",
                        "Enter the name of the branch to use as the backport source,",
                        "or leave blank to abort.",
                    ],
                );
                let input = prompt_input("Source branch name:");
                if input.is_empty() {
                    println!("\n  Aborted.");
                    return Ok(Step::Aborted);
                }
                input
            }
        };

        info!("checking out {resolved_source_branch}");
        if source_from_remote {
            git::checkout_remote_branch(repo_dir, git_remote, &resolved_source_branch).await?;
        } else {
            git::checkout_branch(repo_dir, &resolved_source_branch).await?;
        }

        info!("creating branch {target_branch}");
        shell::run_command("git", &["checkout", "-b", &target_branch], repo_dir, &[]).await?;
        println!("  Branch '{target_branch}' created from '{resolved_source_branch}'.");
    }
    Ok(Step::Done)
}

// ── Phase 3: changelog ────────────────────────────────────────────────────────

pub async fn changelog_step(ctx: &mut Ctx) -> Result<Step> {
    print_phase_header(3, "Update Changelog");
    print_phase_explanation(3);

    let repo_dir = ctx.repo_dir.as_path();
    let changelog_path = ctx.changelog_path();

    info!("reading current version from debian/changelog");
    let current_version = changelog::read_current_version(&changelog_path)?;
    println!("  Current version  : {current_version}");

    let computed_version =
        changelog::compute_backport_version(&current_version, ctx.target_series());
    println!("  Computed version : {computed_version}");

    if computed_version == current_version {
        println!(
            "  Note: changelog already at the computed version — selecting it will keep \
             the existing entry (no new dch entry created)."
        );
    }

    let new_version = match prompt_select(
        "How would you like to set the changelog version?",
        &[
            &format!("Use computed version ({computed_version})"),
            "Enter a custom version",
            "Abort",
        ],
        0,
    ) {
        0 => computed_version,
        1 => {
            let input = prompt_input("Enter the desired version:");
            if input.is_empty() {
                println!(concat!(
                    "\n  Aborted. Update debian/changelog manually with",
                    " 'dch -v <version>' to set the correct version,",
                    " then rerun thermite backport."
                ));
                return Ok(Step::Aborted);
            }
            input
        }
        _ => {
            println!(concat!(
                "\n  Aborted. Update debian/changelog manually with",
                " 'dch -v <version>' to set the correct version,",
                " then rerun thermite backport."
            ));
            return Ok(Step::Aborted);
        }
    };

    if new_version != current_version {
        info!("running dch with version {new_version}");
        changelog::run_dch(repo_dir, &new_version).await?;
    } else {
        println!("  Changelog already at version {new_version} — no new entry created.");
    }

    info!("updating changelog entry distribution and description");
    changelog::update_backport_changelog_entry(
        &changelog_path,
        ctx.release(),
        ctx.lp_bug.as_deref(),
    )?;

    let first_lines: String = std::fs::read_to_string(&changelog_path)?
        .lines()
        .take(6)
        .map(|l| format!("    {l}\n"))
        .collect();
    println!("  Changelog updated. First entry now:\n{first_lines}");

    let changelog_status = shell::run_command(
        "git",
        &["status", "--porcelain", "debian/changelog"],
        repo_dir,
        &[],
    )
    .await?;
    if !changelog_status.stdout.trim().is_empty() {
        git::add_and_commit(
            repo_dir,
            &["debian/changelog"],
            "Add backport changelog entry",
        )
        .await?;
        println!("  Backport changelog entry committed.");
    } else {
        println!("  Backport changelog entry already committed — nothing to commit.");
    }
    Ok(Step::Done)
}

// ── Phase 4: compatibility checks ─────────────────────────────────────────────

/// Probe whether the dh-cargo quick-fix commit can be applied to the current
/// tree, and whether the Phase 4 menu should offer it.
async fn probe_dh_cargo_quick_fix(repo_dir: &Path, results: &mut [compat::CheckResult]) -> bool {
    let Some(dh_cargo) = results
        .iter_mut()
        .find(|r| r.name == "dh-cargo" && r.outcome.kind == compat::OutcomeKind::NeedsAttention)
    else {
        return false;
    };
    match git::cherry_pick_applies_cleanly(repo_dir, DH_CARGO_FIX_COMMIT).await {
        Ok(true) => true,
        Ok(false) => {
            dh_cargo.outcome.evidence.push(format!(
                "Quick-fix unavailable: cherry-picking {DH_CARGO_FIX_COMMIT} (Disable \
                 dh-cargo, from {DH_CARGO_FIX_SOURCE}) would conflict with the current tree"
            ));
            false
        }
        Err(e) => {
            dh_cargo.outcome.evidence.push(format!(
                "Quick-fix unavailable: could not verify that {DH_CARGO_FIX_COMMIT} \
                 (Disable dh-cargo, from {DH_CARGO_FIX_SOURCE}) applies cleanly: {e}"
            ));
            false
        }
    }
}

/// Print the compatibility report and return whether any check still needs
/// attention (or could not be decided).
fn report_compat_results(check_results: &[compat::CheckResult]) -> bool {
    let mut satisfied_archive = 0usize;
    let mut satisfied_packaging = 0usize;
    let mut attention_count = 0usize;
    let mut unknown_count = 0usize;
    let mut archive_check_failed_count = 0usize;

    for result in check_results {
        println!("\n  {}", result.name);
        let outcome = &result.outcome;
        match outcome.kind {
            compat::OutcomeKind::SatisfiedFromArchive => {
                println!("    Archive: \u{2714} {}", outcome.summary);
                satisfied_archive += 1;
            }
            compat::OutcomeKind::SatisfiedByPackaging => {
                println!("    \u{2714} {}", outcome.summary);
                satisfied_packaging += 1;
            }
            compat::OutcomeKind::NeedsAttention => {
                println!("    \u{2717} {}", outcome.summary);
                attention_count += 1;
            }
            compat::OutcomeKind::Unknown => {
                println!("    Could not infer automatically — {}", outcome.summary);
                unknown_count += 1;
            }
            compat::OutcomeKind::ArchiveCheckFailed => {
                println!("    Archive: could not check ({})", outcome.summary);
                archive_check_failed_count += 1;
            }
        }
        for line in &outcome.evidence {
            println!("      - {line}");
        }

        if result.outcome.kind == compat::OutcomeKind::NeedsAttention && !result.guidance.is_empty()
        {
            println!("    Action needed: {}", result.guidance);
        }
        if !result.is_ok() && !result.url.is_empty() {
            println!("    Reference: {}", result.url);
        }
    }

    println!();
    let total = check_results.len();
    let satisfied = satisfied_archive + satisfied_packaging;
    let split = if satisfied_packaging > 0 {
        format!(
            " ({satisfied_archive} from the archive, {satisfied_packaging} already handled by the packaging)"
        )
    } else {
        String::new()
    };
    let mut issues: Vec<String> = Vec::new();
    if attention_count > 0 {
        issues.push(format!("{attention_count} need attention"));
    }
    if unknown_count > 0 {
        issues.push(format!("{unknown_count} could not infer"));
    }
    if archive_check_failed_count > 0 {
        issues.push(format!(
            "{archive_check_failed_count} archive checks failed"
        ));
    }

    if issues.is_empty() {
        println!("  Summary: {satisfied}/{total} checks satisfied{split} — no action needed.");
        return false;
    }
    println!(
        "  Summary: {satisfied}/{total} checks satisfied{split}; {}.",
        issues.join(", ")
    );

    let needs_tarball_regen = check_results.iter().any(|r| r.needs_tarball_regen);
    let mut box_lines: Vec<&str> = vec![
        "Apply all needed changes to debian/control, debian/control.in,",
        "debian/copyright, debian/rules, and the bootstrap config template",
        "(debian/config.toml.in or debian/bootstrap.toml.in) as described",
        "above. Commit them together before continuing.",
        "",
    ];
    if needs_tarball_regen {
        box_lines.extend([
            "If vendoring LLVM or libgit2 is still needed, the orig tarball",
            "(Phase 5) must be regenerated after editing Files-Excluded in",
            "debian/copyright.",
            "",
        ]);
    }
    box_lines.extend([
        "Full documentation:",
        "  https://documentation.ubuntu.com/project/maintainers/niche-package-maintenance/rustc/backport-rust/",
    ]);
    print_info_box("Guidance for checks needing attention", &box_lines);
    true
}

/// Serialize compatibility results as a JSON array for agents and CI.
fn compat_json(results: &[compat::CheckResult]) -> String {
    let checks: Vec<serde_json::Value> = results
        .iter()
        .map(|r| {
            serde_json::json!({
                "name": r.name,
                "ok": r.is_ok(),
                "state": match r.outcome.kind {
                    compat::OutcomeKind::SatisfiedFromArchive => "satisfied-from-archive",
                    compat::OutcomeKind::SatisfiedByPackaging => "satisfied-by-packaging",
                    compat::OutcomeKind::NeedsAttention => "needs-attention",
                    compat::OutcomeKind::Unknown => "unknown",
                    compat::OutcomeKind::ArchiveCheckFailed => "archive-check-failed",
                },
                "summary": r.outcome.summary,
                "evidence": r.outcome.evidence,
                "guidance": r.guidance,
                "url": r.url,
            })
        })
        .collect();
    serde_json::json!({ "checks": checks }).to_string()
}

pub async fn compat(ctx: &Ctx) -> Result<Step> {
    print_phase_header(4, "Compatibility Checks");
    print_phase_explanation(4);

    let repo_dir = ctx.repo_dir.as_path();
    let release = ctx.release();

    if ctx.is_step_mode() {
        info!("running compatibility checks for target release {release}");
        let mut check_results = compat::run_all_checks(repo_dir, release).await;
        let quick_fix = probe_dh_cargo_quick_fix(repo_dir, &mut check_results).await;

        if ctx.auto_fix && quick_fix {
            println!(
                "  Applying the dh-cargo quick-fix (cherry-pick {}) with --apply-dh-cargo-fix.",
                &DH_CARGO_FIX_COMMIT[..8]
            );
            git::cherry_pick(repo_dir, DH_CARGO_FIX_COMMIT).await?;
            check_results = compat::run_all_checks(repo_dir, release).await;
        }

        if ctx.json {
            println!("{}", compat_json(&check_results));
        } else {
            let _ = report_compat_results(&check_results);
        }
        if check_results.iter().any(|r| !r.is_ok()) {
            return Ok(Step::WaitingForUser(
                "compatibility checks need attention — fix them, commit, then run \
                 'thermite backport next'"
                    .to_owned(),
            ));
        }
        return Ok(Step::Done);
    }

    // The loop re-runs the checks after the dh-cargo quick-fix applies.
    loop {
        info!("running compatibility checks for target release {release}");
        let mut check_results = compat::run_all_checks(repo_dir, release).await;
        let dh_cargo_quick_fix = probe_dh_cargo_quick_fix(repo_dir, &mut check_results).await;
        report_compat_results(&check_results);

        let quick_fix_label = format!(
            "Quick-fix: cherry-pick the dh-cargo fix from {DH_CARGO_FIX_SOURCE} and re-run the checks"
        );
        let mut options: Vec<&str> = vec!["Continue"];
        if dh_cargo_quick_fix {
            options.push(&quick_fix_label);
        }
        options.push("Abort");
        let choice = prompt_select(
            "All applicable compatibility changes worked through and committed?",
            &options,
            0,
        );
        if choice == options.len() - 1 {
            println!("Aborted.");
            return Ok(Step::Aborted);
        }
        if choice == 1 {
            match git::cherry_pick(repo_dir, DH_CARGO_FIX_COMMIT).await {
                Ok(()) => {
                    println!(
                        "  Quick-fix applied: cherry-picked {} (Disable dh-cargo) from \
                         {DH_CARGO_FIX_SOURCE} — re-running the compatibility checks.",
                        &DH_CARGO_FIX_COMMIT[..8]
                    );
                    continue;
                }
                Err(e) => {
                    git::abort_cherry_pick(repo_dir).await;
                    let err_line = format!("Error: {e}");
                    print_info_box(
                        "Quick-fix failed",
                        &[
                            "The cherry-pick of the dh-cargo fix did not apply. The working",
                            "tree has been restored to its previous state (cherry-pick aborted).",
                            "",
                            &err_line,
                            "",
                            "Apply the fix manually as described in the guidance above, then",
                            "choose Continue or Abort below.",
                        ],
                    );
                    continue;
                }
            }
        }
        break;
    }
    Ok(Step::Done)
}

// ── Phase 5: orig tarball ─────────────────────────────────────────────────────

pub async fn orig_tarball(ctx: &Ctx) -> Result<Step> {
    print_phase_header(5, "Generate Orig Tarball");
    print_phase_explanation(5);

    let repo_dir = ctx.repo_dir.as_path();
    let parent_dir = ctx.parent_dir();
    let rust_short = ctx.rust_short();
    let rust_ver = ctx.rust_ver();
    let target_series = ctx.target_series();

    let expected_tarball_name =
        format!("rustc-{rust_short}_{rust_ver}+dfsg~{target_series}.orig.tar.xz");
    let expected_tarball = parent_dir.join(&expected_tarball_name);

    let reuse_header = if expected_tarball.exists() {
        "  REUSE      — No Files-Excluded change; tarball already exists at:"
    } else {
        "  REUSE      — No Files-Excluded change; tarball NOT detected at the path below — Reuse will fail until it exists:"
    };

    print_info_box(
        "Tarball decision",
        &[
            "Choose how to provide the orig tarball for this backport:",
            "",
            reuse_header,
            &format!("               {}", expected_tarball.display()),
            "",
            "  DOWNLOAD   — No Files-Excluded change; tarball not yet local. Fetch automatically from the staging PPA or Ubuntu archive (falls back to manual placement, file named exactly):",
            &expected_tarball_name,
            &format!("               and place it in: {}", parent_dir.display()),
            "",
            "  REGENERATE — Files-Excluded in debian/copyright was changed (e.g. LLVM or libgit2 vendoring — see Phase 4). uscan will run now; takes 20–60 minutes.",
        ],
    );

    let reuse_label = if expected_tarball.exists() {
        "Reuse      — tarball already exists in the parent directory"
    } else {
        "Reuse      — tarball NOT detected in the parent directory — will fail unless you place it there first"
    };

    let tarball = match prompt_select(
        "How would you like to provide the orig tarball?",
        &[
            reuse_label,
            "Download   — fetch automatically from the staging PPA / Ubuntu archive (falls back to manual placement)",
            "Regenerate — run uscan now (20–60 min; required if Files-Excluded changed)",
            "Abort",
        ],
        0,
    ) {
        0 => {
            if !expected_tarball.exists() {
                return Err(ThermiteError::CommandFailed {
                    cmd: "reuse orig tarball".to_owned(),
                    code: 0,
                    stdout: String::new(),
                    stderr: format!(
                        "tarball not found: {}\n\
                         Select 'Download' or 'Regenerate' to obtain it first.",
                        expected_tarball.display(),
                    ),
                });
            }
            expected_tarball
        }
        1 => {
            let fetched = tarball_fetch::fetch_tarball(
                &rust_short,
                rust_ver,
                &format!("~{target_series}"),
                &parent_dir,
                tarball_fetch::TarballKind::Orig,
            )
            .await?;
            if fetched.is_none() {
                println!("  Automated download unavailable — place the tarball manually.");
                if prompt_select(
                    "Place the tarball at the path shown above, then continue.",
                    &["I've placed the tarball — continue", "Abort"],
                    0,
                ) != 0
                {
                    println!("Aborted.");
                    return Ok(Step::Aborted);
                }
            }
            if !expected_tarball.exists() {
                return Err(ThermiteError::CommandFailed {
                    cmd: "download orig tarball".to_owned(),
                    code: 0,
                    stdout: String::new(),
                    stderr: format!(
                        "tarball not found: {}\n\
                         Ensure the file is named exactly '{}' and placed in '{}'.",
                        expected_tarball.display(),
                        expected_tarball_name,
                        parent_dir.display(),
                    ),
                });
            }
            expected_tarball
        }
        2 => {
            let uscan_log = parent_dir.join(format!("uscan-{rust_ver}-backport.log"));
            info!("running uscan --download-version {rust_ver}");
            uscan::run_uscan(repo_dir, rust_ver, &format!("~{target_series}"), &uscan_log).await?
        }
        _ => {
            println!("\n  Aborted at Phase 5. Re-run when ready to provide the orig tarball.");
            return Ok(Step::Aborted);
        }
    };

    println!("  Orig tarball: {}", tarball.display());
    Ok(Step::Done)
}

// ── Phase 6: vendor tarball ───────────────────────────────────────────────────

pub async fn vendor_tarball(ctx: &Ctx) -> Result<Step> {
    print_phase_header(6, "Generate Orig-Vendor Tarball");
    print_phase_explanation(6);

    let repo_dir = ctx.repo_dir.as_path();
    let parent_dir = ctx.parent_dir();
    let rust_short = ctx.rust_short();
    let rust_ver = ctx.rust_ver();
    let target_series = ctx.target_series();

    let vendor_tarball_name =
        format!("rustc-{rust_short}_{rust_ver}+dfsg~{target_series}.orig-vendor.tar.xz");
    let expected_vendor_tarball = parent_dir.join(&vendor_tarball_name);

    let vendor_reuse_header = if expected_vendor_tarball.exists() {
        "  REUSE      — vendor tarball already exists at:"
    } else {
        "  REUSE      — vendor tarball NOT detected at the path below — Reuse will fail until it exists:"
    };

    print_info_box(
        "Vendor tarball decision",
        &[
            "Choose how to provide the orig-vendor tarball for this backport:",
            "",
            vendor_reuse_header,
            &format!("               {}", expected_vendor_tarball.display()),
            "",
            "  DOWNLOAD   — Vendor tarball not yet local. Fetch automatically from the staging PPA or Ubuntu archive (e.g. from a previous build attempt; falls back to manual placement, file named exactly):",
            &vendor_tarball_name,
            &format!("               and place it in: {}", parent_dir.display()),
            "",
            "  REGENERATE — Files-Excluded in debian/copyright was changed (e.g. LLVM or libgit2 vendoring — see Phase 4). Installs the matching Rust toolchain via rustup, then runs `debian/rules vendor-tarball`; takes several minutes.",
        ],
    );

    let vendor_reuse_label = if expected_vendor_tarball.exists() {
        "Reuse      — vendor tarball already exists in the parent directory"
    } else {
        "Reuse      — vendor tarball NOT detected in the parent directory — will fail unless you place it there first"
    };

    let vendor_tarball = match prompt_select(
        "How would you like to provide the orig-vendor tarball?",
        &[
            vendor_reuse_label,
            "Download   — fetch automatically from the staging PPA / Ubuntu archive (falls back to manual placement)",
            "Regenerate — build it now (installs the Rust toolchain via rustup; slow)",
            "Abort",
        ],
        0,
    ) {
        0 => {
            if !expected_vendor_tarball.exists() {
                return Err(ThermiteError::CommandFailed {
                    cmd: "reuse orig-vendor tarball".to_owned(),
                    code: 0,
                    stdout: String::new(),
                    stderr: format!(
                        "vendor tarball not found: {}\n\
                         Select 'Download' or 'Regenerate' to obtain it first.",
                        expected_vendor_tarball.display(),
                    ),
                });
            }
            expected_vendor_tarball
        }
        1 => {
            let fetched = tarball_fetch::fetch_tarball(
                &rust_short,
                rust_ver,
                &format!("~{target_series}"),
                &parent_dir,
                tarball_fetch::TarballKind::OrigVendor,
            )
            .await?;
            if fetched.is_none() {
                println!("  Automated download unavailable — place the vendor tarball manually.");
                if prompt_select(
                    "Place the vendor tarball at the path shown above, then continue.",
                    &["I've placed the vendor tarball — continue", "Abort"],
                    0,
                ) != 0
                {
                    println!("Aborted.");
                    return Ok(Step::Aborted);
                }
            }
            if !expected_vendor_tarball.exists() {
                return Err(ThermiteError::CommandFailed {
                    cmd: "download orig-vendor tarball".to_owned(),
                    code: 0,
                    stdout: String::new(),
                    stderr: format!(
                        "vendor tarball not found: {}\n\
                         Ensure the file is named exactly '{}' and placed in '{}'.",
                        expected_vendor_tarball.display(),
                        vendor_tarball_name,
                        parent_dir.display(),
                    ),
                });
            }
            expected_vendor_tarball
        }
        2 => {
            if expected_vendor_tarball.exists() {
                std::fs::remove_file(&expected_vendor_tarball).map_err(ThermiteError::Io)?;
            }
            info!("installing Rust toolchain {rust_ver}");
            let rust_bootstrap_dir = vendor::rustup_install_toolchain(rust_ver).await?;
            vendor::generate_vendor_tarball_clean(
                repo_dir,
                &rust_bootstrap_dir,
                rust_ver,
                &format!("~{target_series}"),
            )
            .await?
        }
        _ => {
            println!(
                "\n  Aborted at Phase 6. Re-run when ready to provide the orig-vendor tarball."
            );
            return Ok(Step::Aborted);
        }
    };
    println!("  Vendor tarball: {}", vendor_tarball.display());
    Ok(Step::Done)
}

// ── Phase 7: disable the self-build autopkgtest ───────────────────────────────

/// Handle the case where the self-build test stanza in `debian/tests/control`
/// does not match any shape that thermite knows how to remove automatically.
async fn handle_manual_self_build_removal() {
    let docs_url = format!("{DOCS_BASE}#disabling-autopkgtest-self-build-test");
    print_info_box(
        "Self-build test stanza not recognised",
        &[
            "thermite found the 'RUST_TEST_SELFBUILD=1' marker in debian/tests/control \
             but the surrounding stanza does not match any known shape, so it has \
             been left untouched to avoid leaving the file in a broken state.",
            "",
            "Open debian/tests/control and delete the entire self-build test stanza \
             (the Test-Command line plus its Depends, Restrictions, comment, and \
             Architecture lines), then commit the change.",
            "",
            &format!("Documentation: {docs_url}"),
        ],
    );
    let options = [
        "I've removed and committed the stanza — continue",
        "Skip this removal (leave the self-build test active)",
    ];
    let choice = prompt_select("How would you like to proceed?", &options, 0);
    match choice {
        0 => println!("  Continuing after manual self-build test removal."),
        _ => println!(
            "  WARNING: the self-build autopkgtest remains enabled and will \
             likely time out on the autopkgtest infrastructure. If this \
             backport vendors LLVM, consider disabling it before uploading."
        ),
    }
}

pub async fn disable_self_build(ctx: &Ctx) -> Result<Step> {
    print_phase_header(7, "Disable Autopkgtest Self-Build Test");
    print_phase_explanation(7);

    let repo_dir = ctx.repo_dir.as_path();
    info!("removing self-build test from debian/tests/control");
    let outcome = build::disable_self_build_test(repo_dir)?;

    match outcome {
        build::SelfBuildTestOutcome::Removed => {
            let status_output = shell::run_command(
                "git",
                &["status", "--porcelain", "debian/tests/control"],
                repo_dir,
                &[],
            )
            .await?;
            if !status_output.stdout.trim().is_empty() {
                git::add_and_commit(
                    repo_dir,
                    &["debian/tests/control"],
                    "Disable autopkgtest self-build test for backport",
                )
                .await?;
                println!("  Self-build test block removed and committed.");
            } else {
                println!("  Self-build test block was already absent — nothing to commit.");
            }
        }
        build::SelfBuildTestOutcome::AlreadyAbsent => {
            println!("  Self-build test block was already absent — nothing to commit.");
        }
        build::SelfBuildTestOutcome::NeedsManualIntervention => {
            handle_manual_self_build_removal().await;
        }
    }
    Ok(Step::Done)
}

// ── Phase 7.5: stage0 seed build ──────────────────────────────────────────────

/// Run the stage0 bootstrap seed build (runbook Appendix D).
///
/// Prepares a throwaway copy of the prepared source tree, retags its top
/// changelog entry with the `~stage0` version, places the ordinary
/// orig/orig-vendor tarballs under the stage0 upstream-version filenames,
/// bundles the upstream pre-built stage0 binaries via
/// `debian/rules source_orig-stage0`, applies the temporary
/// `debian/control`/`debian/rules` edits, builds the seed source package and
/// uploads it to a dedicated personal PPA. Returns `Some` with the seed PPA
/// reference (`user/name`), or `None` when the user aborts.
async fn run_stage0_seed_build(ctx: &Ctx, ppa_name_hint: Option<&str>) -> Result<Option<String>> {
    stage0::verify_seed_prerequisites(&ctx.repo_dir)?;

    let repo_dir = ctx.repo_dir.as_path();
    let parent_dir = ctx.parent_dir();
    let lpuser = ctx.lpuser();
    let rust_ver = ctx.rust_ver();
    let release = ctx.release();
    let rust_short = rust_ver.short().to_string();
    let pkg_name = format!("rustc-{rust_short}");
    let new_version = ctx.current_version()?;

    // `--stage0-ppa` names the PPA explicitly; otherwise derive the
    // conventional name.
    let seed_ppa_name = match ppa_name_hint {
        Some(name) => name
            .rsplit_once('/')
            .map(|(_, n)| n.to_owned())
            .unwrap_or_else(|| name.to_owned()),
        None => format!("rustc-{rust_short}-{release}-stage0"),
    };
    let stage0_ver = stage0::stage0_version(&new_version)?;
    let seed_parent = parent_dir.join(format!("rustc-{rust_short}-stage0-seed"));
    let seed_repo_name = repo_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "rustc".to_owned());
    let seed_repo = seed_parent.join(&seed_repo_name);

    println!("  Seed version : {stage0_ver}");
    println!("  Seed tree    : {}", seed_repo.display());
    println!("  The prepared source tree is copied (can be several GB) — this takes a moment.");
    std::fs::create_dir_all(&seed_parent)?;
    info!("copying prepared source tree to {}", seed_repo.display());
    stage0::copy_tree(repo_dir, &seed_repo).await?;

    let seed_n = match launchpad::ppa_source_versions(lpuser, &seed_ppa_name, &pkg_name).await {
        Ok(existing) => {
            let n = ppa::next_ppa_upload_number(&stage0_ver, &existing, None);
            println!("  Using version {stage0_ver}~ppa{n}.");
            n
        }
        Err(e) => {
            println!("  Could not query versions in {lpuser}/{seed_ppa_name} on Launchpad: {e}");
            let input = prompt_input("Seed PPA upload number? [1]");
            input.parse().unwrap_or(1)
        }
    };
    let seed_version = format!("{stage0_ver}~ppa{seed_n}");
    changelog::set_changelog_version(&seed_repo.join("debian/changelog"), &seed_version)?;
    println!("  Seed changelog version: {seed_version}");

    stage0::place_base_tarballs(
        &parent_dir,
        &seed_parent,
        &rust_short,
        &new_version,
        &stage0_ver,
    )
    .await?;

    info!("installing Rust toolchain {rust_ver} for the stage0 rule");
    let rust_bootstrap_dir = vendor::rustup_install_toolchain(rust_ver).await?;
    let stage0_tarball =
        stage0::generate_stage0_tarball(&seed_repo, &rust_bootstrap_dir, &rust_short, &stage0_ver)
            .await?;
    println!("  Stage0 tarball: {}", stage0_tarball.display());

    stage0::clean_rule_artifacts(&seed_repo)?;
    stage0::restore_dh_clean_deletions(repo_dir, &seed_repo).await?;
    stage0::apply_seed_edits(&seed_repo).await?;

    build::quilt_pop_all(&seed_repo).await?;
    build::clean_build_artifacts(&seed_parent, &seed_repo).await?;
    info!("building stage0 seed source package");
    build::run_dpkg_buildpackage_source(&seed_repo).await?;

    let seed_changes = ppa_cmd::find_changes_file_for(
        &seed_parent,
        &format!("rustc-{rust_short}_{seed_version}"),
    )?;
    let seed_changes_name = seed_changes
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Upload, falling back to the next seed PPA when Launchpad rejects the
    // upload: tarball filenames come from the version string, so a regenerated
    // stage0 tarball (same name, different contents) can never re-enter a PPA
    // that already received the previous contents.
    let mut upload_ppa_name = seed_ppa_name.clone();
    let mut create_confirmed = false;
    let uploaded_ppa_name = loop {
        ensure_seed_ppa_exists(ctx, &upload_ppa_name, create_confirmed).await?;
        let upload_ppa_ref = format!("{lpuser}/{upload_ppa_name}");
        if !confirm_sink(
            ctx.dry_run(),
            "Upload stage0 seed source package",
            &[
                &format!("  PPA    : {upload_ppa_ref}"),
                &format!("  Package: {seed_changes_name}"),
            ],
        ) {
            break upload_ppa_name;
        }
        ppa::remove_dput_marker(&seed_changes)?;
        let mut outcome = ppa::dput_to_ppa(&upload_ppa_ref, &seed_changes).await;
        if outcome.is_ok() {
            let published = ppa_cmd::wait_for_ppa_publication(
                lpuser,
                &upload_ppa_name,
                &pkg_name,
                &seed_version,
            )
            .await?;
            if !published {
                outcome = Err(ThermiteError::CommandFailed {
                    cmd: "seed upload verification".to_owned(),
                    code: 0,
                    stdout: String::new(),
                    stderr: format!(
                        "Rejected: {seed_version} was not published to {upload_ppa_ref} \
                         within 600 s — Launchpad's upload processor most likely rejected \
                         the upload (check the rejection email)."
                    ),
                });
            }
        }
        match outcome {
            Ok(()) => {
                println!("  Uploaded stage0 seed to {upload_ppa_ref}.");
                break upload_ppa_name;
            }
            Err(ThermiteError::CommandFailed { stdout, stderr, .. })
                if ppa::is_rejection(&stdout, &stderr) =>
            {
                println!("  Launchpad rejected the seed upload.");
                let Some(next) = stage0::next_seed_ppa_name(&upload_ppa_name) else {
                    return Err(ThermiteError::CommandFailed {
                        cmd: "stage0 seed upload".to_owned(),
                        code: 0,
                        stdout,
                        stderr,
                    });
                };
                if prompt_select(
                    "Launchpad rejected the seed upload — a common cause is a same-named \
                     tarball with different contents already existing in this PPA (tarball \
                     names come from the version string, so a regenerated stage0 tarball \
                     cannot re-enter it). Create the next seed PPA and upload there?",
                    &[
                        &format!("Create ppa:{lpuser}/{next} and upload there"),
                        "Abort",
                    ],
                    0,
                ) != 0
                {
                    println!("Aborted.");
                    return Ok(None);
                }
                upload_ppa_name = next;
                create_confirmed = true;
            }
            Err(e) => return Err(e),
        }
    };
    let seed_ppa_name = uploaded_ppa_name;
    let seed_ppa_ref = format!("{lpuser}/{seed_ppa_name}");

    print_info_box(
        "Monitor the stage0 seed PPA build",
        &[
            &format!("  https://launchpad.net/~{lpuser}/+archive/ubuntu/{seed_ppa_name}/+builds"),
            "",
            "The stage0 tarball is large — expect upload and build times significantly",
            "longer than a normal build.",
            "",
            "Before continuing, confirm on the PPA page that BOTH binary packages",
            &format!("  rustc-{rust_short} and cargo-{rust_short}"),
            &format!("are published for {release} on every architecture."),
            "",
            "The seed PPA is created with Ubuntu dependencies 'Security' and all",
            "processors enabled (the ppa create defaults) — verify on the PPA page",
            "if the creation step was skipped or failed.",
            "",
            "Disk usage: the seed tree and its tarballs stay on disk —",
            &format!("  {}", seed_parent.display()),
            "The tree is reused for seed re-uploads; delete it and the tarballs",
            "once the backport is complete.",
        ],
    );
    if prompt_select(
        "Confirm stage0 seed build status.",
        &[
            "rustc and cargo published on all architectures — continue",
            "Abort",
        ],
        0,
    ) != 0
    {
        println!("Aborted.");
        return Ok(None);
    }
    Ok(Some(seed_ppa_ref))
}

/// Ensure the seed PPA exists, creating it (with the security pocket) when it
/// does not. A failed existence check or creation does not abort: the upload
/// is the real gate. `create_confirmed` skips the creation confirmation for a
/// PPA the user already approved in a fallback prompt (dry-run still skips).
async fn ensure_seed_ppa_exists(ctx: &Ctx, ppa_name: &str, create_confirmed: bool) -> Result<()> {
    let lpuser = ctx.lpuser();
    let ppa_ref = format!("{lpuser}/{ppa_name}");
    let exists = match launchpad::ppa_exists(lpuser, ppa_name).await {
        Ok(found) => found,
        Err(e) => {
            println!("  Could not check Launchpad for seed PPA {ppa_ref}: {e}");
            false
        }
    };
    if exists {
        println!("  Seed PPA {ppa_ref} already exists on Launchpad.");
        return Ok(());
    }
    if (create_confirmed && !ctx.dry_run())
        || confirm_sink(
            ctx.dry_run(),
            "Create stage0 seed PPA",
            &[&format!(" PPA: {ppa_ref}")],
        )
    {
        match ppa::create_ppa(ppa_name, &[], Some("security")).await {
            Ok(ppa_url) => {
                if !ppa_url.is_empty() {
                    println!("  PPA created: {ppa_url}");
                }
            }
            // A private PPA is invisible to anonymous API queries, so the
            // existence check can report "missing" for a PPA that is there;
            // the upload is the real gate.
            Err(e) => println!(
                "  ppa create failed: {e} — continuing; the upload fails if the PPA is missing."
            ),
        }
    }
    Ok(())
}

pub async fn stage0_step(ctx: &mut Ctx, ppa_hint: Option<&str>) -> Result<Step> {
    let lpuser = ctx.lpuser();
    let ppa_name = ctx.ppa_name();
    let seed_ppa_name = format!("{ppa_name}-stage0");
    let seed_ppa_ref = format!("{lpuser}/{seed_ppa_name}");

    print_phase_banner("Phase 7.5: Stage0 Bootstrap Seed Build");
    print_info_box(
        "Stage0 bootstrap — two-build procedure",
        &[
            "The target release has no packaged Rust toolchain to bootstrap from, so the",
            "bootstrapping chain has no starting point. The upstream Rust project provides",
            "pre-built stage0 compilers for exactly this case (runbook Appendix D):",
            "",
            "  1. SEED BUILD — this package is built once with the upstream stage0 binaries",
            "     bundled as an orig-stage0 tarball (version marked ~stage0) and uploaded to",
            &format!("     a dedicated personal PPA: {seed_ppa_ref}"),
            "  2. REAL BUILD — the ordinary workflow continues from Phase 8, with the seed",
            "     PPA supplying the rustc/cargo bootstrap compiler.",
            "",
            "The seed build lives only in the personal PPA: it must NEVER be uploaded to",
            "the staging PPA or the Archive (it contains pre-built binaries).",
            "",
            &format!("Documentation: {DOCS_BASE}#using-an-upstream-stage0-bootstrap-toolchain"),
        ],
    );

    if ctx.is_step_mode() {
        match run_stage0_seed_build(ctx, ppa_hint).await? {
            Some(ppa_ref) => {
                ctx.stage0_seed_ppa = Some(ppa_ref);
                Ok(Step::Done)
            }
            None => Ok(Step::Aborted),
        }
    } else {
        match prompt_select(
            "How would you like to proceed?",
            &[
                "Prepare and upload the stage0 seed build",
                "Skip — the seed PPA already has a published build (resume)",
                "Abort",
            ],
            0,
        ) {
            0 => match run_stage0_seed_build(ctx, ppa_hint).await? {
                Some(ppa_ref) => {
                    ctx.stage0_seed_ppa = Some(ppa_ref);
                    Ok(Step::Done)
                }
                None => Ok(Step::Aborted),
            },
            1 => {
                ctx.stage0_seed_ppa =
                    Some(select_existing_seed_ppa(ctx, &seed_ppa_name, &seed_ppa_ref).await?);
                Ok(Step::Done)
            }
            _ => {
                println!("Aborted.");
                Ok(Step::Aborted)
            }
        }
    }
}

/// Interactive seed-PPA selection when resuming a stage0 backport.
async fn select_existing_seed_ppa(
    ctx: &Ctx,
    seed_ppa_name: &str,
    seed_ppa_ref: &str,
) -> Result<String> {
    let lpuser = ctx.lpuser();
    let mut candidates: Vec<String> = Vec::new();
    let mut candidate = seed_ppa_name.to_owned();
    for _ in 0..3 {
        if launchpad::ppa_exists(lpuser, &candidate)
            .await
            .unwrap_or(false)
        {
            candidates.push(candidate.clone());
        }
        match stage0::next_seed_ppa_name(&candidate) {
            Some(next) => candidate = next,
            None => break,
        }
    }
    if candidates.is_empty() {
        println!(
            "  WARNING: no seed PPA ({seed_ppa_name}, {seed_ppa_name}-2, ...) \
             exists on Launchpad."
        );
        match prompt_select(
            "The real build cannot resolve its bootstrap compiler without it.",
            &["Continue anyway", "Abort"],
            0,
        ) {
            0 => Ok(seed_ppa_ref.to_owned()),
            _ => {
                println!("Aborted.");
                Err(ThermiteError::Cancelled)
            }
        }
    } else {
        let mut options: Vec<String> = candidates
            .iter()
            .map(|c| format!("Use ppa:{lpuser}/{c}"))
            .collect();
        options.push("Enter a different seed PPA name".to_owned());
        options.push("Abort".to_owned());
        let option_refs: Vec<&str> = options.iter().map(String::as_str).collect();
        let choice = prompt_select(
            "Which PPA holds the published stage0 seed build?",
            &option_refs,
            0,
        );
        if choice == options.len() - 1 {
            println!("Aborted.");
            return Err(ThermiteError::Cancelled);
        }
        let picked = if choice < candidates.len() {
            candidates[choice].clone()
        } else {
            let input = prompt_input("Seed PPA name (under your Launchpad user):");
            if input.is_empty() {
                println!("Aborted.");
                return Err(ThermiteError::Cancelled);
            }
            input
        };
        println!("  Continuing with existing seed PPA: {lpuser}/{picked}");
        Ok(format!("{lpuser}/{picked}"))
    }
}

// ── Phase 8: build ────────────────────────────────────────────────────────────

/// Validate the build: local sbuild (default) or a personal-PPA build.
pub async fn build_step(ctx: &mut Ctx) -> Result<Step> {
    print_phase_header(8, "Local Build and Bug Fixing");
    print_phase_explanation(8);

    let repo_dir = ctx.repo_dir.as_path();
    let lpuser = ctx.lpuser().to_owned();
    let release = ctx.release().to_owned();
    let ppa_name = ctx.ppa_name();
    let rust_short = ctx.rust_short().to_string();
    let pkg_name = ctx.pkg_name();

    let mut extra_repositories = vec![ppa_cmd::staging_ppa_extra_repository(&release)];
    if let Some(seed_ppa) = &ctx.stage0_seed_ppa {
        extra_repositories.push(ppa_cmd::ppa_extra_repository(seed_ppa, &release));
    }

    let mut options: Vec<&str> = vec![
        "Local sbuild build in a clean chroot",
        "Build in the personal PPA instead of sbuild",
        "Skip — already built locally",
        "Abort",
    ];
    if ctx.is_step_mode() {
        options.truncate(2);
        options.push("Skip — already built");
    }

    match prompt_select("How would you like to validate the build?", &options, 0) {
        0 => {
            let mut sbuild_box: Vec<String> = vec![
                "The local build may fail if the target Ubuntu release has older versions of certain dependencies. Use the Phase 4 compatibility guidance to diagnose failures.".to_owned(),
                String::new(),
                "Consult the backporting guide for detailed diagnostics:".to_owned(),
                "  https://documentation.ubuntu.com/project/maintainers/niche-package-maintenance/rustc/backport-rust/".to_owned(),
                String::new(),
            ];
            if let Some(seed_ppa) = &ctx.stage0_seed_ppa {
                sbuild_box.push(format!(
                    "sbuild will use ppa:rust-toolchain/staging and the stage0 seed PPA ppa:{seed_ppa} as extra repositories so the bootstrap compiler is available."
                ));
            } else {
                sbuild_box.push(
                    "sbuild will use ppa:rust-toolchain/staging as an extra repository so the bootstrap compiler is available.".to_owned(),
                );
            }
            let sbuild_box_refs: Vec<&str> = sbuild_box.iter().map(|s| s.as_str()).collect();
            print_info_box("About to run sbuild", &sbuild_box_refs);

            loop {
                match build_cmd::sbuild_once(repo_dir, &release, &extra_repositories).await {
                    Ok(true) => {
                        println!("  sbuild succeeded.");
                        break;
                    }
                    Ok(false) => break,
                    Err(e) => {
                        if ctx.is_step_mode() || !crate::ui::is_interactive() {
                            return Ok(Step::WaitingForUser(format!(
                                "sbuild failed ({e}); fix the failure, then run \
                                 'thermite backport next'"
                            )));
                        }
                        match prompt_select(
                            "Build failed. What would you like to do?",
                            &[
                                "Fix failure and retry",
                                "Skip — proceed despite failure",
                                "Abort",
                            ],
                            0,
                        ) {
                            0 => continue,
                            1 => {
                                println!(
                                    "  Warning: skipping failed local build. \
                                     Proceeding to source package build."
                                );
                                break;
                            }
                            _ => return Ok(Step::Aborted),
                        }
                    }
                }
            }
            Ok(Step::Done)
        }
        1 => {
            println!("  Building in the personal PPA instead of locally with sbuild.");
            if !ppa_cmd::ensure_personal_ppa(
                &lpuser,
                &ppa_name,
                &rust_short,
                ctx.stage0_seed_ppa.as_deref(),
                ctx.dry_run(),
            )
            .await?
            {
                println!("Aborted.");
                return Ok(Step::Aborted);
            }
            let mut ppa_build_complete = false;
            loop {
                match ppa_cmd::upload_to_personal_ppa(
                    repo_dir,
                    &pkg_name,
                    &lpuser,
                    &ppa_name,
                    &release,
                    ctx.dry_run(),
                    &mut ctx.ppa_uploads,
                )
                .await
                {
                    Ok(()) => {}
                    Err(e) => {
                        println!("  PPA source build or upload failed: {e}");
                        if ctx.is_step_mode() {
                            return Ok(Step::WaitingForUser(format!(
                                "personal PPA build failed ({e}); fix it, then run \
                                 'thermite backport next'"
                            )));
                        }
                        match prompt_select(
                            "PPA build failed. What would you like to do?",
                            &[
                                "Fix failure and re-upload (~ppaN bumped automatically)",
                                "Skip — proceed despite failure",
                                "Abort",
                            ],
                            0,
                        ) {
                            0 => continue,
                            1 => {
                                println!(
                                    "  Warning: skipping the failed PPA build and \
                                     proceeding to the source package build."
                                );
                                break;
                            }
                            _ => return Ok(Step::Aborted),
                        }
                    }
                }
                ppa_cmd::print_personal_ppa_monitor_box(&lpuser, &ppa_name);
                let choice = if ctx.is_step_mode() {
                    return Ok(Step::WaitingForUser(format!(
                        "wait for ppa:{lpuser}/{ppa_name} to build on all \
                         architectures, then run 'thermite backport next'"
                    )));
                } else {
                    prompt_select(
                        "Confirm personal PPA build status.",
                        &[
                            "Build complete on all architectures — continue",
                            "Build failed on Launchpad — fix and re-upload (~ppaN bumped automatically)",
                            "Abort",
                        ],
                        0,
                    )
                };
                match choice {
                    0 => {
                        ppa_build_complete = true;
                        break;
                    }
                    1 => continue,
                    _ => return Ok(Step::Aborted),
                }
            }
            if ppa_build_complete {
                ctx.personal_ppa_built = true;
            }
            Ok(Step::Done)
        }
        2 => {
            println!("  Local build skipped.");
            Ok(Step::Done)
        }
        _ => {
            println!("Aborted.");
            Ok(Step::Aborted)
        }
    }
}

// ── Phase 9: source package ───────────────────────────────────────────────────

pub async fn source_package(ctx: &Ctx) -> Result<Step> {
    print_phase_header(9, "Build Source Package");
    print_phase_explanation(9);

    let repo_dir = ctx.repo_dir.as_path();
    let parent_dir = ctx.parent_dir();
    let pkg_name = ctx.pkg_name();
    let new_version = ctx.current_version()?;
    let dsc_path = parent_dir.join(format!("{pkg_name}_{new_version}.dsc"));

    let build_source = match prompt_select(
        "Build the source package now?",
        &[
            "Build source package",
            "Skip — .dsc already exists in parent directory",
            "Abort",
        ],
        0,
    ) {
        0 => true,
        1 => {
            if dsc_path.exists() {
                println!("  Found: {}", dsc_path.display());
                false
            } else {
                print_info_box(
                    "Source package not found",
                    &[
                        &format!("Expected: {}", dsc_path.display()),
                        "",
                        "Phase 10 (lintian) requires this file. If you also intend to skip lintian, you may continue without it.",
                    ],
                );
                match prompt_select(
                    "How would you like to proceed?",
                    &[
                        "Build source package now",
                        "Continue without it (only safe if also skipping Phase 10)",
                        "Abort",
                    ],
                    0,
                ) {
                    0 => true,
                    1 => false,
                    _ => {
                        println!("Aborted.");
                        return Ok(Step::Aborted);
                    }
                }
            }
        }
        _ => {
            println!("Aborted.");
            return Ok(Step::Aborted);
        }
    };

    if build_source {
        info!("cleaning build artifacts before source package build");
        build::quilt_pop_all(repo_dir).await?;
        build::clean_build_artifacts(&parent_dir, repo_dir).await?;

        info!("building source package");
        build::run_dpkg_buildpackage_source(repo_dir).await?;
        println!("  Source package: {}", dsc_path.display());
    }
    Ok(Step::Done)
}

// ── Phase 10: lintian ─────────────────────────────────────────────────────────

pub async fn lintian_step(ctx: &Ctx) -> Result<Step> {
    print_phase_header(10, "Lintian Checks");
    print_phase_explanation(10);

    match prompt_select(
        "Run lintian checks for this backport?",
        &["Run lintian checks", "Skip lintian", "Abort"],
        0,
    ) {
        1 => {
            println!("  Lintian skipped.");
            return Ok(Step::Done);
        }
        2 => {
            println!("Aborted.");
            return Ok(Step::Aborted);
        }
        _ => {}
    }

    crate::commands::lintian::run(&ctx.repo_dir).await?;

    if prompt_select(
        "Review lintian output, then continue.",
        &["Issues fixed or overridden — continue", "Abort"],
        0,
    ) != 0
    {
        println!("Aborted.");
        return Ok(Step::Aborted);
    }
    Ok(Step::Done)
}

// ── Phase 11: personal PPA build ─────────────────────────────────────────────

pub async fn ppa_step(ctx: &mut Ctx) -> Result<Step> {
    print_phase_header(11, "PPA Build");
    print_phase_explanation(11);

    let repo_dir = ctx.repo_dir.as_path();
    let lpuser = ctx.lpuser().to_owned();
    let release = ctx.release().to_owned();
    let ppa_name = ctx.ppa_name();
    let rust_short = ctx.rust_short().to_string();
    let pkg_name = ctx.pkg_name();

    let mut skip_ppa_build = false;
    if ctx.personal_ppa_built {
        print_info_box(
            "Personal PPA build",
            &[
                &format!(
                    "The build already ran in ppa:{lpuser}/{ppa_name} earlier in this workflow."
                ),
                "",
                "If you fixed packaging issues since (e.g. after lintian), re-uploading \
                 bumps the ~ppaN version automatically; PPA-specific changes are never \
                 committed to the branch.",
            ],
        );
        match prompt_select(
            "How would you like to proceed?",
            &[
                "Skip — already built in the personal PPA",
                "Re-upload to the personal PPA (~ppaN bumped automatically)",
                "Abort",
            ],
            0,
        ) {
            0 => {
                println!("  PPA build skipped — already completed.");
                skip_ppa_build = true;
            }
            1 => {}
            _ => {
                println!("Aborted.");
                return Ok(Step::Aborted);
            }
        }
    }
    if !skip_ppa_build {
        if !ppa_cmd::ensure_personal_ppa(
            &lpuser,
            &ppa_name,
            &rust_short,
            ctx.stage0_seed_ppa.as_deref(),
            ctx.dry_run(),
        )
        .await?
        {
            println!("Aborted.");
            return Ok(Step::Aborted);
        }
        ppa_cmd::upload_to_personal_ppa(
            repo_dir,
            &pkg_name,
            &lpuser,
            &ppa_name,
            &release,
            ctx.dry_run(),
            &mut ctx.ppa_uploads,
        )
        .await?;

        ppa_cmd::print_personal_ppa_monitor_box(&lpuser, &ppa_name);
        if ctx.is_step_mode() {
            return Ok(Step::WaitingForUser(format!(
                "wait for ppa:{lpuser}/{ppa_name} to build on all architectures, \
                 then run 'thermite backport next'"
            )));
        }
        if prompt_select(
            "Confirm personal PPA build status.",
            &["Build complete on all architectures — continue", "Abort"],
            0,
        ) != 0
        {
            println!("Aborted.");
            return Ok(Step::Aborted);
        }
        ctx.personal_ppa_built = true;
    }
    Ok(Step::Done)
}

// ── Phase 12: staging PPA upload ─────────────────────────────────────────────

pub async fn staging(ctx: &mut Ctx) -> Result<Step> {
    print_phase_header(12, "Staging PPA Upload");
    print_phase_explanation(12);

    let repo_dir = ctx.repo_dir.as_path();
    let parent_dir = ctx.parent_dir();
    let pkg_name = ctx.pkg_name();
    let release = ctx.release();

    if let Some(seed_ppa) = &ctx.stage0_seed_ppa {
        print_info_box(
            "Stage0 bootstrap — staging handoff",
            &[
                &format!(
                    "  The stage0 seed PPA ppa:{seed_ppa} provided the bootstrap compiler for the personal PPA build."
                ),
                "",
                "The staging PPA builds this source package again and must be able to resolve",
                &format!("a bootstrap compiler for {release} on every architecture."),
                "",
                "Before uploading, confirm the arrangement with the team, for example:",
                &format!(
                    "  - add ppa:{seed_ppa} as a ppa:rust-toolchain/staging PPA dependency, or"
                ),
                "  - a maintainer makes the bootstrap compiler available in staging directly, or",
                "  - staging already resolves a bootstrap compiler another way.",
                "",
                "NEVER upload the ~stage0 seed source package to staging: it bundles",
                "pre-built upstream binaries, which the Archive does not permit.",
            ],
        );
        if prompt_select(
            "Staging bootstrap compiler arrangement confirmed?",
            &["Arrangement in place — continue", "Abort"],
            0,
        ) != 0
        {
            println!("Aborted.");
            return Ok(Step::Aborted);
        }
    }

    if ctx.no_edit {
        println!(
            "  --no-edit: skipping the changelog editor; the current top entry is uploaded as is."
        );
    } else {
        print_info_box(
            "Prepare the final changelog entry",
            &[
                "Edit the top changelog entry to:",
                "  1. Remove the ~ppa<N> suffix from the version string (reverted automatically \
             after each personal-PPA upload — verify the version looks correct; the staging \
             upload uses the version as saved here).",
                "  2. Replace the placeholder description with a complete list of every change made during this backport, for example:",
                "",
                "       * Backport Rust X.Y to <release>",
                "         - Replace system LLVM dependencies with vendored version",
                "         - Downgrade libgit2 to <version>",
                "         - Replace pkgconf with pkg-config",
                "",
                "An editor will open via 'dch -r'. Save and close to proceed.",
                "After saving, the source package will be built and uploaded to:",
                "  ppa:rust-toolchain/staging",
            ],
        );
        if prompt_select(
            "Ready to open the changelog editor?",
            &["Open changelog editor", "Abort"],
            0,
        ) != 0
        {
            println!("Aborted.");
            return Ok(Step::Aborted);
        }
        shell::run_interactive_command("dch", &["-r", "--no-auto-nmu"], repo_dir, &[]).await?;
    }

    info!("cleaning build artifacts before staging source build");
    build::quilt_pop_all(repo_dir).await?;
    build::clean_build_artifacts(&parent_dir, repo_dir).await?;
    build::run_dpkg_buildpackage_source(repo_dir).await?;

    let staging_version = ctx.current_version()?;
    let staging_changes =
        ppa_cmd::find_changes_file_for(&parent_dir, &format!("{pkg_name}_{staging_version}"))?;
    let staging_name = staging_changes
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if confirm_sink(
        ctx.dry_run(),
        "Upload to SHARED TEAM staging PPA",
        &[
            "  PPA    : rust-toolchain/staging",
            "  This is a shared PPA — uploads affect the entire bootstrapping chain.",
            &format!("  Package: {staging_name}"),
        ],
    ) {
        ppa::dput_to_ppa("rust-toolchain/staging", &staging_changes).await?;
        println!("  Uploaded to ppa:rust-toolchain/staging.");
    }

    print_info_box(
        "Monitor staging PPA build",
        &[
            "  https://launchpad.net/~rust-toolchain/+archive/ubuntu/staging/+builds",
            "",
            "Wait for the build to succeed on all architectures before running autopkgtests.",
        ],
    );
    if ctx.is_step_mode() {
        return Ok(Step::WaitingForUser(format!(
            "wait for ppa:rust-toolchain/staging to build {pkg_name} for {release}, \
             then run 'thermite backport next'"
        )));
    }
    if prompt_select(
        "Confirm staging PPA build status.",
        &["Build complete on all architectures — continue", "Abort"],
        0,
    ) != 0
    {
        println!("Aborted.");
        return Ok(Step::Aborted);
    }
    Ok(Step::Done)
}

// ── Phase 13: autopkgtests ───────────────────────────────────────────────────

pub async fn autopkgtest(ctx: &Ctx) -> Result<Step> {
    print_phase_header(13, "Autopkgtests");
    print_phase_explanation(13);

    let pkg_name = ctx.pkg_name();
    let release = ctx.release();

    let test_urls = ppa::get_staging_ppa_test_urls(&pkg_name, release).await?;
    if test_urls.is_empty() {
        print_info_box(
            "Trigger autopkgtests manually",
            &[
                "No URLs were returned by 'ppa tests'. Trigger tests manually:",
                &format!(
                    "  ppa tests ppa:rust-toolchain/staging -p {pkg_name} --release {release} --show-url"
                ),
            ],
        );
    } else {
        let mut lines = vec![
            "Click each URL to trigger an autopkgtest run for that architecture.".to_owned(),
            "Re-run the command to check status after a few minutes.".to_owned(),
            String::new(),
        ];
        lines.extend(test_urls.iter().cloned());
        lines.push(String::new());
        lines.push("Note: the self-build test has been disabled for this backport.".to_owned());
        lines.push("All other tests must pass before requesting archive upload.".to_owned());
        let line_refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        print_info_box("Staging PPA autopkgtest URLs", &line_refs);
    }
    if ctx.is_step_mode() {
        return Ok(Step::WaitingForUser(
            "confirm the staging-PPA autopkgtests pass, then run \
             'thermite backport next'"
                .to_owned(),
        ));
    }
    if prompt_select(
        "Confirm autopkgtest results.",
        &["All autopkgtests passed — continue", "Abort"],
        0,
    ) != 0
    {
        println!("Aborted.");
        return Ok(Step::Aborted);
    }
    Ok(Step::Done)
}

// ── Phase 14: push branch ────────────────────────────────────────────────────

pub async fn push(ctx: &Ctx) -> Result<Step> {
    print_phase_header(14, "Push Branch to Foundations Repository");
    print_phase_explanation(14);

    let target_branch = ctx.target_branch();
    let git_remote = ctx.git_remote();
    info!("pushing {target_branch} to {git_remote}");
    if confirm_sink(
        ctx.dry_run(),
        "Push branch to Foundations repository",
        &[
            &format!("  Branch : {target_branch}"),
            &format!("  Remote : {git_remote}"),
        ],
    ) {
        git::push_branch(&ctx.repo_dir, git_remote, &target_branch).await?;
        println!("  Branch '{target_branch}' pushed to '{git_remote}'.");
        print_info_box(
            "Branch pushed",
            &[
                &format!("  Branch : {target_branch}"),
                &format!("  Remote : {git_remote}"),
                "",
                "The branch is now the authoritative record of this backport and must be referenced in any Archive upload request.",
            ],
        );
    }
    Ok(Step::Done)
}

// ── Phase 15: archive upload ────────────────────────────────────────────────

pub async fn archive_request(ctx: &Ctx) -> Result<Step> {
    print_phase_header(15, "Archive Upload (optional)");
    print_phase_explanation(15);

    let pkg_name = ctx.pkg_name();
    let version = ctx.current_version()?;
    print_info_box(
        "Requesting archive upload",
        &[
            "Archive upload is only needed if the backport is specifically required in the Ubuntu Archive. For bootstrapping future Rust versions, the staging PPA is sufficient.",
            "",
            "If archive upload is needed, contact the Ubuntu Security team with:",
            &format!(
                "  • Bug link      : https://bugs.launchpad.net/ubuntu/+bug/{}",
                ctx.lp_bug.as_deref().unwrap_or("<no bug>")
            ),
            "  • Staging PPA   : https://launchpad.net/~rust-toolchain/+archive/ubuntu/staging/",
            &format!("  • Package       : {pkg_name} ({version})"),
            "",
            "Monitor upload progress:",
            "  https://launchpad.net/~ubuntu-security-proposed/+archive/ubuntu/ppa/+packages",
        ],
    );
    prompt_select("Backport workflow complete.", &["Finish"], 0);
    Ok(Step::Done)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All workflow-critical tools must appear in REQUIRED_TOOLS.
    #[test]
    fn required_tools_contains_workflow_dependencies() {
        for tool in &[
            "git",
            "dch",
            "uscan",
            "quilt",
            "dpkg-buildpackage",
            "lintian",
            "sbuild",
            "dput",
            "ppa",
        ] {
            assert!(
                REQUIRED_TOOLS.contains(tool),
                "REQUIRED_TOOLS is missing '{tool}'"
            );
        }
    }

    #[test]
    fn resolve_source_branch_name_prefers_primary_when_present() {
        assert_eq!(
            resolve_source_branch_name("resolute-1.85", "merge-1.85", true, true),
            Some("resolute-1.85")
        );
    }

    #[test]
    fn resolve_source_branch_name_falls_back_to_merge_when_primary_absent() {
        assert_eq!(
            resolve_source_branch_name("stonking-1.85", "merge-1.85", false, true),
            Some("merge-1.85")
        );
    }

    #[test]
    fn resolve_source_branch_name_returns_none_when_both_absent() {
        assert_eq!(
            resolve_source_branch_name("stonking-1.85", "merge-1.85", false, false),
            None
        );
    }
}
