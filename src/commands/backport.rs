use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tracing::info;

use crate::error::{Result, ThermiteError};
use crate::shell;
use crate::steps::{
    build, changelog, compat, git, launchpad, lintian, ppa, stage0, tarball_fetch, uscan, vendor,
};
use crate::types::package_version::strip_ppa_suffix;
use crate::types::params::{BackportParams, Stage0Ppa};
use crate::types::versions::RustVersion;
use crate::ui::{
    confirm_sink, print_info_box, print_phase_banner, print_phase_header, print_tool_checks,
    prompt_input, prompt_select,
};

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
///
/// Called immediately after [`print_phase_header`] for every phase.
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

/// Handle the case where the self-build test stanza in `debian/tests/control`
/// does not match any shape that thermite knows how to remove automatically.
///
/// Prints the relevant documentation link and prompts the user to either
/// confirm they have manually removed and committed the stanza, or skip the
/// removal (leaving the self-build autopkgtest active, which is likely to time
/// out on the autopkgtest infrastructure).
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
        0 => {
            println!("  Continuing after manual self-build test removal.");
        }
        _ => {
            println!(
                "  WARNING: the self-build autopkgtest remains enabled and will \
                 likely time out on the autopkgtest infrastructure. If this \
                 backport vendors LLVM, consider disabling it before uploading."
            );
        }
    }
}

/// Pure decision logic for the source-branch resolver used in Phase 2.
///
/// Given the two candidate branch names (`primary` = `<source_release>-X.Y`,
/// `fallback` = `merge-X.Y`) and whether each exists on the remote, return the
/// branch name to check out, or `None` if neither exists (in which case the
/// caller prompts the user for a branch name interactively).
///
/// Extracted as a free function so it can be unit-tested without touching git.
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

/// Probe whether the dh-cargo quick-fix commit (`DH_CARGO_FIX_COMMIT`) can be
/// applied to the current tree, and whether the Phase 4 menu should offer it.
///
/// The probe only runs when the dh-cargo check needs attention. The fix is
/// offered when it simulates cleanly; any other outcome appends a cause line
/// to the dh-cargo check's evidence so the failure list explains why the
/// quick-fix is unavailable.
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

/// Run the full `thermite backport` workflow.
pub async fn run(params: &BackportParams, repo_dir: &Path) -> Result<()> {
    let rust_ver = &params.rust_version;
    let rust_short = rust_ver.short();
    let source_release = params.source_release.as_str();
    let source_series = params.source_release.series_number();
    let release = params.release.as_str();
    let target_series = params.release.series_number();
    let lpuser = &params.lpuser;
    let git_remote = &params.git_remote;
    let mut lp_bug: Option<String> = params.lp_bug_number.clone();

    // Derived names used throughout.
    let pkg_name = format!("rustc-{rust_short}");
    let bugs_url = format!("https://bugs.launchpad.net/ubuntu/+source/{pkg_name}");
    let filebug_url = format!("{bugs_url}/+filebug");
    // Primary candidate for the source branch. When the source release is a
    // stable release, this branch exists on the Foundations remote. When the
    // source release is the current devel release, this branch does not exist
    // yet — the authoritative source lives on `merge-X.Y` instead. Phase 2
    // resolves the actual branch to use by probing the remote.
    let primary_source_branch = format!("{source_release}-{rust_short}");
    let fallback_source_branch = format!("merge-{rust_short}");
    let target_branch = format!("{release}-{rust_short}");
    let ppa_name = format!("rustc-{rust_short}-{release}");
    let parent_dir = repo_dir.parent().unwrap_or(repo_dir).to_path_buf();

    let bug_display = lp_bug
        .as_deref()
        .map(|b| format!("#{b}"))
        .unwrap_or_else(|| "(none — proactive backport)".to_owned());

    // ── Phase 0: Preflight Checks ─────────────────────────────────────────
    print_phase_header(0, "Preflight Checks");
    print_phase_explanation(0);

    // Verify required tools are on PATH.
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

    // Verify the working directory is a Debian package root.
    if !repo_dir.join("debian/changelog").exists() || !repo_dir.join("debian/watch").exists() {
        return Err(ThermiteError::NotADebianPackageRoot(
            repo_dir.display().to_string(),
        ));
    }

    println!();

    print_info_box(
        "Backport Parameters",
        &[
            &format!("  Rust version     : {rust_ver} (rustc-{rust_short})"),
            &format!("  Source release   : {source_release} (series {source_series})"),
            &format!("  Target release   : {release} (series {target_series})"),
            &format!("  Launchpad user   : {lpuser}"),
            &format!("  Git remote       : {git_remote}"),
            &format!("  LP bug number    : {bug_display}"),
            &format!("  Open bugs        : {bugs_url}"),
            &format!("  Repo dir         : {}", repo_dir.display()),
        ],
    );

    // If the user passed `--source-release devel`, surface the resolved
    // concrete adjective before any further processing so that the rest of
    // the output (and the adjacency check) is unambiguous.
    if params.source_release_is_devel_alias {
        println!(
            "  Note: --source-release 'devel' resolved to '{source_release}' \
             (current Ubuntu development release)."
        );
    }

    // ── One-release-at-a-time adjacency check ─────────────────────────────
    //
    // Backports should go one release at a time along the LTS+devel chain
    // (e.g. devel→resolute→noble→jammy→focal) so that release-specific
    // failures are isolated and each step has a stable checkpoint. When the
    // source and target span more than one step on that chain, warn the user
    // and list the skipped intermediate releases before proceeding.
    let source_pos = params.source_release.chain_position();
    let target_pos = params.release.chain_position();
    let proceed_prompt = match (source_pos, target_pos) {
        (Some(sp), Some(tp)) => {
            let distance = sp.abs_diff(tp);
            if distance <= 1 {
                // Adjacent (or the same release, which params validation
                // already rejects) — no warning.
                "Proceed with these parameters?"
            } else {
                // Both in the chain but not adjacent — multi-step backport.
                let (upper, lower) = if sp > tp { (sp, tp) } else { (tp, sp) };
                let chain = crate::types::ubuntu::UbuntuRelease::backport_chain();
                let skipped: Vec<String> = chain[lower + 1..upper]
                    .iter()
                    .map(|info| {
                        let kind = if info.code_name_short
                            == crate::types::ubuntu::UbuntuRelease::devel()
                        {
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
                let source_kind = if params.source_release.is_devel() {
                    "devel"
                } else {
                    "LTS"
                };
                let target_kind = if params.release.is_devel() {
                    "devel"
                } else {
                    "LTS"
                };
                print_info_box(
                    "Multi-step backport detected",
                    &[
                        &format!(
                            "  Source : {source_release} (series {source_series}, {source_kind})"
                        ),
                        &format!("  Target : {release} (series {target_series}, {target_kind})"),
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
            // At least one release is not in the LTS+devel chain (a non-LTS,
            // non-devel release such as `oracular` or `questing`).
            let non_lts: Vec<String> = [
                (&params.source_release, "source"),
                (&params.release, "target"),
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

    if prompt_select(proceed_prompt, &["Proceed", "Abort"], 0) != 0 {
        println!("Aborted.");
        return Ok(());
    }

    // ── Phase 1: Create a Bug Report ─────────────────────────────────────────
    print_phase_header(1, "Create a Bug Report");
    print_phase_explanation(1);

    match lp_bug.as_deref() {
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
                return Ok(());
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
                    lp_bug = Some(input);
                    break;
                },
                _ => {
                    println!("\n  Aborted.");
                    return Ok(());
                }
            }
        }
    }

    // ── Phase 2: Set Up Git Branch ───────────────────────────────────────────
    print_phase_header(2, "Set Up Git Branch");
    print_phase_explanation(2);

    // For backports we create the branch locally; it will be pushed to the
    // remote only once autopkgtests pass (Phase 14).
    //
    // When the target branch already exists (a previous run was aborted after
    // the branch was created), `git fetch --all` and the source-branch checkout
    // add no value — the branch is already local and we just need to switch to
    // it to resume. The fetch can be slow on poor connections, so it is
    // skipped in this case. When the branch is also the current one there is
    // nothing to do at all: continue without prompting.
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
                return Ok(());
            }
            info!("switching to existing branch {target_branch}");
            git::checkout_branch(repo_dir, &target_branch).await?;
            println!("  Switched to existing branch '{target_branch}'.");
        }
    } else {
        // Target branch does not exist — fetch the latest state and create it
        // from the source branch.
        info!("fetching all remotes");
        git::fetch_all(repo_dir).await?;

        // Resolve the source branch to check out from. The primary candidate
        // is `<source_release>-X.Y` (used for stable-to-stable backports). When
        // the source release is the current devel release, that branch does not
        // exist yet — the authoritative source lives on `merge-X.Y` instead.
        // Probe the Foundations remote to decide which to use.
        let is_devel_source = params.source_release.is_devel();
        let has_primary =
            git::remote_branch_exists(repo_dir, git_remote, &primary_source_branch).await?;
        let has_fallback =
            git::remote_branch_exists(repo_dir, git_remote, &fallback_source_branch).await?;

        // Whether the branch was resolved from `git_remote` (as opposed to
        // entered manually, which may name a purely local branch).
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
                    // We're falling back to `merge-X.Y`. Explain why.
                    if is_devel_source {
                        print_info_box(
                            "Backporting from the current devel release",
                            &[
                                &format!(
                                    "  {source_release} is the current Ubuntu development release."
                                ),
                                &format!(
                                    "  No '{primary_source_branch}' branch exists yet on '{git_remote}';"
                                ),
                                &format!(
                                    "  using the authoritative development branch '{fallback_source_branch}' instead."
                                ),
                                "",
                                &format!(
                                    "  Once {source_release} is released, a '{primary_source_branch}' branch"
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
                // Neither candidate exists — prompt the user for the branch.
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
                    return Ok(());
                }
                input
            }
        };

        info!("checking out {resolved_source_branch}");
        if source_from_remote {
            // The branch was probed on `git_remote`; name it explicitly so the
            // checkout stays unambiguous when another remote (e.g. the user's
            // Launchpad fork) carries a branch of the same name.
            git::checkout_remote_branch(repo_dir, git_remote, &resolved_source_branch).await?;
        } else {
            git::checkout_branch(repo_dir, &resolved_source_branch).await?;
        }

        info!("creating branch {target_branch}");
        crate::shell::run_command("git", &["checkout", "-b", &target_branch], repo_dir, &[])
            .await?;
        println!("  Branch '{target_branch}' created from '{resolved_source_branch}'.");
    }

    // ── Phase 3: Update Changelog ────────────────────────────────────────────
    print_phase_header(3, "Update Changelog");
    print_phase_explanation(3);

    let changelog_path = repo_dir.join("debian/changelog");

    info!("reading current version from debian/changelog");
    let current_version = changelog::read_current_version(&changelog_path)?;
    println!("  Current version  : {current_version}");

    let computed_version = changelog::compute_backport_version(&current_version, target_series);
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
                return Ok(());
            }
            input
        }
        _ => {
            println!(concat!(
                "\n  Aborted. Update debian/changelog manually with",
                " 'dch -v <version>' to set the correct version,",
                " then rerun thermite backport."
            ));
            return Ok(());
        }
    };

    // Only create a new changelog entry when the chosen version actually
    // differs from the current top-of-changelog version.  On re-runs (where
    // Phase 3 already wrote the backport version) the computed version is
    // idempotent, so skipping dch prevents creating a duplicate entry.
    // `update_backport_changelog_entry` below still runs unconditionally to
    // fix up the distribution and bullet text on the top entry.
    if new_version != current_version {
        info!("running dch with version {new_version}");
        changelog::run_dch(repo_dir, &new_version).await?;
    } else {
        println!("  Changelog already at version {new_version} — no new entry created.");
    }

    info!("updating changelog entry distribution and description");
    changelog::update_backport_changelog_entry(&changelog_path, release, lp_bug.as_deref())?;

    let first_lines: String = std::fs::read_to_string(&changelog_path)?
        .lines()
        .take(6)
        .map(|l| format!("    {l}\n"))
        .collect();
    println!("  Changelog updated. First entry now:\n{first_lines}");

    // Commit the backport changelog entry so later phases (Phase 11) can use
    // `git restore debian/changelog` to revert only the temporary ~ppa<N>
    // entry without discarding this Phase 3 entry.  Skip the commit when the
    // working tree already matches HEAD (re-run after a prior successful run).
    let changelog_status = crate::shell::run_command(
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

    // ── Phase 4: Compatibility Checks ────────────────────────────────────────
    print_phase_header(4, "Compatibility Checks");
    print_phase_explanation(4);

    // The loop re-runs the checks after the dh-cargo quick-fix applies.
    loop {
        info!(
            "running compatibility checks for target release {}",
            release
        );
        let mut check_results = compat::run_all_checks(repo_dir, release).await;
        let dh_cargo_quick_fix = probe_dh_cargo_quick_fix(repo_dir, &mut check_results).await;

        // Track how each check concluded so the summary line is accurate.
        let mut satisfied_archive = 0usize;
        let mut satisfied_packaging = 0usize;
        let mut attention_count = 0usize;
        let mut unknown_count = 0usize;
        let mut archive_check_failed_count = 0usize;

        for result in &check_results {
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

            if result.outcome.kind == compat::OutcomeKind::NeedsAttention
                && !result.guidance.is_empty()
            {
                println!("    Action needed: {}", result.guidance);
            }
            if !result.is_ok() && !result.url.is_empty() {
                println!("    Reference: {}", result.url);
            }
        }

        // Print a summary line.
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
        } else {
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
        }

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
            return Ok(());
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

    // ── Phase 5: Generate Orig Tarball ───────────────────────────────────────
    print_phase_header(5, "Generate Orig Tarball");
    print_phase_explanation(5);

    // The expected final tarball name encodes the target series suffix so that
    // the filename matches the backport version string (e.g. ~20.04).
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
            &format!("               {expected_tarball_name}"),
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
            // Reuse: verify the tarball is present locally.
            if !expected_tarball.exists() {
                return Err(crate::error::ThermiteError::CommandFailed {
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
            // Download: try to fetch automatically from the staging PPA or the
            // Ubuntu archive; fall back to manual placement.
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
                    return Ok(());
                }
            }
            if !expected_tarball.exists() {
                return Err(crate::error::ThermiteError::CommandFailed {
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
            // Regenerate: run uscan with the series suffix baked into the name.
            let uscan_log = parent_dir.join(format!("uscan-{rust_ver}-backport.log"));
            info!("running uscan --download-version {rust_ver}");
            uscan::run_uscan(repo_dir, rust_ver, &format!("~{target_series}"), &uscan_log).await?
        }
        _ => {
            // Abort
            println!("\n  Aborted at Phase 5. Re-run when ready to provide the orig tarball.");
            return Ok(());
        }
    };
    println!("  Orig tarball: {}", tarball.display());

    // ── Phase 6: Generate Orig-Vendor Tarball ────────────────────────────────
    print_phase_header(6, "Generate Orig-Vendor Tarball");
    print_phase_explanation(6);

    // The vendor tarball name encodes the same series suffix as the orig
    // tarball so it matches the backport changelog version.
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
            &format!("               {vendor_tarball_name}"),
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
            // Reuse: verify the vendor tarball is present locally.
            if !expected_vendor_tarball.exists() {
                return Err(crate::error::ThermiteError::CommandFailed {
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
            // Download: try to fetch automatically from the staging PPA or the
            // Ubuntu archive; fall back to manual placement.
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
                    return Ok(());
                }
            }
            if !expected_vendor_tarball.exists() {
                return Err(crate::error::ThermiteError::CommandFailed {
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
            // Regenerate: install the Rust toolchain (deferred until needed),
            // prune any stale series tarballs, and rebuild from scratch.
            if expected_vendor_tarball.exists() {
                std::fs::remove_file(&expected_vendor_tarball)
                    .map_err(crate::error::ThermiteError::Io)?;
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
            // Abort
            println!(
                "\n  Aborted at Phase 6. Re-run when ready to provide the orig-vendor tarball."
            );
            return Ok(());
        }
    };
    println!("  Vendor tarball: {}", vendor_tarball.display());

    // ── Phase 7: Disable Autopkgtest Self-Build Test ─────────────────────────
    // H2 fix: this phase is now before the local build.
    print_phase_header(7, "Disable Autopkgtest Self-Build Test");
    print_phase_explanation(7);

    info!("removing self-build test from debian/tests/control");
    let outcome = build::disable_self_build_test(repo_dir)?;

    match outcome {
        build::SelfBuildTestOutcome::Removed => {
            let status_output = crate::shell::run_command(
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

    // ── Phase 7.5: Stage0 Bootstrap Seed Build (--stage0 only) ───────────────
    //
    // When no packaged rustc-(N-1) exists for the target release, the
    // bootstrapping chain has no starting point. The seed build packages this
    // same source with the upstream pre-built stage0 binaries bundled, uploads
    // it to a dedicated personal PPA, and lets the real build (Phase 8
    // onwards) bootstrap from the seed's rustc-N / cargo-N binaries.
    // Implemented per the backport runbook Appendix D. All seed edits happen
    // in a throwaway copy of the tree; the branch is never touched.
    let mut stage0_seed_ppa: Option<String> = None;
    if params.stage0 {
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
        // Seed-PPA selection (`--stage0-ppa`): `Auto` prepares and uploads
        // without prompts, continuing in the next PPA of the sequence on a
        // rejection; `Named` uploads to a single dedicated PPA; `Ask` (the
        // default) probes the sequence and prompts once — reuse an existing
        // seed PPA (resume) or create the next free one.
        match &params.stage0_ppa {
            Stage0Ppa::Auto | Stage0Ppa::Named(_) => {
                let initial_ppa_name = match &params.stage0_ppa {
                    Stage0Ppa::Named(name) => name.clone(),
                    _ => seed_ppa_name.clone(),
                };
                stage0_seed_ppa = run_stage0_seed_build(
                    params,
                    repo_dir,
                    &parent_dir,
                    rust_ver,
                    release,
                    &new_version,
                    &initial_ppa_name,
                )
                .await?;
                if stage0_seed_ppa.is_none() {
                    println!("\n  Aborted.");
                    return Ok(());
                }
            }
            Stage0Ppa::Ask => {
                // Probe the fallback sequence and list every PPA that exists;
                // stop at the first gap (the sequence only matters as a
                // resume/fallback chain, so gaps are not worth probing past).
                let mut candidates: Vec<String> = Vec::new();
                let mut candidate = seed_ppa_name.clone();
                loop {
                    if !launchpad::ppa_exists(lpuser, &candidate)
                        .await
                        .unwrap_or(false)
                    {
                        break;
                    }
                    candidates.push(candidate.clone());
                    match stage0::next_seed_ppa_name(&candidate) {
                        Some(next) => candidate = next,
                        None => break,
                    }
                }
                let mut options: Vec<String> = candidates
                    .iter()
                    .map(|c| format!("Use ppa:{lpuser}/{c} (resume)"))
                    .collect();
                let create_name = match candidates.last() {
                    Some(last) => stage0::next_seed_ppa_name(last),
                    None => Some(seed_ppa_name.clone()),
                };
                if let Some(next) = &create_name {
                    options.push(format!(
                        "Create ppa:{lpuser}/{next} and upload the seed build"
                    ));
                }
                options.push("Abort".to_owned());
                let option_refs: Vec<&str> = options.iter().map(String::as_str).collect();
                let choice = prompt_select(
                    "Which PPA should hold the stage0 seed build?",
                    &option_refs,
                    0,
                );
                if choice == options.len() - 1 {
                    println!("\n  Aborted.");
                    return Ok(());
                }
                if choice < candidates.len() {
                    let picked = &candidates[choice];
                    stage0_seed_ppa = Some(format!("{lpuser}/{picked}"));
                    println!("  Continuing with existing seed PPA: {lpuser}/{picked}");
                } else {
                    let next = create_name.expect("create option is offered whenever it is chosen");
                    stage0_seed_ppa = run_stage0_seed_build(
                        params,
                        repo_dir,
                        &parent_dir,
                        rust_ver,
                        release,
                        &new_version,
                        &next,
                    )
                    .await?;
                    if stage0_seed_ppa.is_none() {
                        println!("\n  Aborted.");
                        return Ok(());
                    }
                }
            }
        }
    }

    // ── Phase 8: Local Build and Bug Fixing ──────────────────────────────────
    print_phase_header(8, "Local Build and Bug Fixing");
    print_phase_explanation(8);

    // ~ppaN numbers already used in this run, keyed by base version. An
    // upload made minutes ago may not be indexed by Launchpad yet, so this
    // map keeps the counter monotonic across immediate re-uploads.
    let mut ppa_uploads: HashMap<String, u32> = HashMap::new();
    // Set when Phase 8 validated the build in the personal PPA instead of
    // with sbuild, so Phase 11 can offer to skip the duplicate upload.
    let mut phase8_ppa_build = false;

    // The bootstrap compiler comes from the staging PPA, or additionally from
    // the stage0 seed PPA when this backport used --stage0 (no packaged
    // rustc-(N-1) exists for the target release).
    let mut extra_repositories = vec![staging_ppa_extra_repository(release)];
    if let Some(seed_ppa) = &stage0_seed_ppa {
        extra_repositories.push(ppa_extra_repository(seed_ppa, release));
    }

    match prompt_select(
        "How would you like to validate the build?",
        &[
            "Local sbuild build in a clean chroot",
            "Build in the personal PPA instead of sbuild",
            "Skip — already built locally",
            "Abort",
        ],
        0,
    ) {
        0 => {
            let mut sbuild_box: Vec<String> = vec![
                "The local build may fail if the target Ubuntu release has older versions of certain dependencies. Use the Phase 4 compatibility guidance to diagnose failures.".to_owned(),
                String::new(),
                "Consult the backporting guide for detailed diagnostics:".to_owned(),
                "  https://documentation.ubuntu.com/project/maintainers/niche-package-maintenance/rustc/backport-rust/".to_owned(),
                String::new(),
            ];
            if let Some(seed_ppa) = &stage0_seed_ppa {
                sbuild_box.push(
                    format!("sbuild will use ppa:rust-toolchain/staging and the stage0 seed PPA ppa:{seed_ppa} as extra repositories so the bootstrap compiler is available."),
                );
            } else {
                sbuild_box.push(
                    "sbuild will use ppa:rust-toolchain/staging as an extra repository so the bootstrap compiler is available.".to_owned(),
                );
            }
            let sbuild_box_refs: Vec<&str> = sbuild_box.iter().map(|s| s.as_str()).collect();
            print_info_box("About to run sbuild", &sbuild_box_refs);
            if !run_interactive_local_build(repo_dir, &parent_dir, release, &extra_repositories)
                .await?
            {
                println!("Aborted.");
                return Ok(());
            }
        }
        1 => {
            println!("  Building in the personal PPA instead of locally with sbuild.");
            if !ensure_personal_ppa(
                params,
                lpuser,
                &ppa_name,
                &rust_short.to_string(),
                stage0_seed_ppa.as_deref(),
            )
            .await?
            {
                println!("Aborted.");
                return Ok(());
            }
            let mut ppa_build_complete = false;
            'ppa_build: loop {
                match upload_to_personal_ppa(
                    params,
                    repo_dir,
                    &parent_dir,
                    &pkg_name,
                    lpuser,
                    &ppa_name,
                    release,
                    &mut ppa_uploads,
                )
                .await
                {
                    Ok(()) => {}
                    Err(e) => {
                        println!("  PPA source build or upload failed: {e}");
                        match prompt_select(
                            "PPA build failed. What would you like to do?",
                            &[
                                "Fix failure and re-upload (~ppaN bumped automatically)",
                                "Skip — proceed despite failure",
                                "Abort",
                            ],
                            0,
                        ) {
                            0 => continue 'ppa_build,
                            1 => {
                                println!(
                                    "  Warning: skipping the failed PPA build and \
                                     proceeding to the source package build."
                                );
                                break 'ppa_build;
                            }
                            _ => {
                                println!("Aborted.");
                                return Ok(());
                            }
                        }
                    }
                }
                print_personal_ppa_monitor_box(lpuser, &ppa_name);
                match prompt_select(
                    "Confirm personal PPA build status.",
                    &[
                        "Build complete on all architectures — continue",
                        "Build failed on Launchpad — fix and re-upload (~ppaN bumped automatically)",
                        "Abort",
                    ],
                    0,
                ) {
                    0 => {
                        ppa_build_complete = true;
                        break 'ppa_build;
                    }
                    1 => continue 'ppa_build,
                    _ => {
                        println!("Aborted.");
                        return Ok(());
                    }
                }
            }
            // Only a confirmed-complete PPA build lets Phase 11 skip its own:
            // a skipped-despite-failure run must still upload and verify there.
            if ppa_build_complete {
                phase8_ppa_build = true;
            }
        }
        2 => {
            println!("  Local build skipped.");
        }
        _ => {
            println!("Aborted.");
            return Ok(());
        }
    }

    // ── Phase 9: Build Source Package ────────────────────────────────────────
    print_phase_header(9, "Build Source Package");
    print_phase_explanation(9);

    // The expected .dsc path is deterministic from the package name and version.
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
                        return Ok(());
                    }
                }
            }
        }
        _ => {
            println!("Aborted.");
            return Ok(());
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

    // ── Phase 10: Lintian Checks ──────────────────────────────────────────────
    print_phase_header(10, "Lintian Checks");
    print_phase_explanation(10);

    'lintian: {
        match prompt_select(
            "Run lintian checks for this backport?",
            &["Run lintian checks", "Skip lintian", "Abort"],
            0,
        ) {
            1 => {
                println!("  Lintian skipped.");
                break 'lintian;
            }
            2 => {
                println!("Aborted.");
                return Ok(());
            }
            _ => {}
        }

        let lintian_log = parent_dir.join(format!("lintian-{rust_short}-{release}.log"));
        info!("running lintian");
        let lintian_output =
            lintian::run_lintian(repo_dir, &["-i", "--tag-display-limit", "0"], &lintian_log)
                .await?;

        println!("  Lintian log: {}", lintian_log.display());
        println!(
            "  Errors: {}  Warnings: {}",
            lintian_output.errors.len(),
            lintian_output.warnings.len()
        );

        print_info_box(
            "Expected (ignorable) Lintian tags for rustc backports",
            &[
                "The following tags are expected and can be ignored:",
                "",
                "  E: field-too-long Vendored-Sources-Rust",
                "     (field length is unavoidable; upstream dh-cargo fix needed)",
                "  E: unknown-file-in-debian-source [lintian-overrides.in]",
                "     (intentional — generates per-version overrides)",
                "  E: version-substvar-for-external-package Depends ${binary:Version}",
                "     (deliberate fallback, not an error)",
                "  W: unknown-field Vendored-Sources-Rust",
                "     (custom field, not a typo)",
                "  Various warnings in src/llvm-project/ (only when LLVM is vendored)",
                "     (test-suite binaries in upstream LLVM source)",
                "",
                "All other errors and warnings must be fixed or overridden with a justifying comment in debian/source/lintian-overrides{,.in}.",
            ],
        );

        if !lintian_output.errors.is_empty() || !lintian_output.warnings.is_empty() {
            if prompt_select(
                "Review lintian output, then continue.",
                &["Issues fixed or overridden — continue", "Abort"],
                0,
            ) != 0
            {
                println!("Aborted.");
                return Ok(());
            }
        } else {
            println!("  Lintian clean.");
        }
    } // end 'lintian

    // ── Phase 11: PPA Build ──────────────────────────────────────────────────
    print_phase_header(11, "PPA Build");
    print_phase_explanation(11);

    let mut skip_ppa_build = false;
    if phase8_ppa_build {
        print_info_box(
            "Personal PPA build",
            &[
                &format!(
                    "Phase 8 already built and uploaded {pkg_name} to ppa:{lpuser}/{ppa_name}."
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
                "Skip — already built in the personal PPA (Phase 8)",
                "Re-upload to the personal PPA (~ppaN bumped automatically)",
                "Abort",
            ],
            0,
        ) {
            0 => {
                println!("  PPA build skipped — completed in Phase 8.");
                skip_ppa_build = true;
            }
            1 => {}
            _ => {
                println!("Aborted.");
                return Ok(());
            }
        }
    }
    if !skip_ppa_build {
        if !ensure_personal_ppa(
            params,
            lpuser,
            &ppa_name,
            &rust_short.to_string(),
            stage0_seed_ppa.as_deref(),
        )
        .await?
        {
            println!("Aborted.");
            return Ok(());
        }
        upload_to_personal_ppa(
            params,
            repo_dir,
            &parent_dir,
            &pkg_name,
            lpuser,
            &ppa_name,
            release,
            &mut ppa_uploads,
        )
        .await?;

        print_personal_ppa_monitor_box(lpuser, &ppa_name);
        if prompt_select(
            "Confirm personal PPA build status.",
            &["Build complete on all architectures — continue", "Abort"],
            0,
        ) != 0
        {
            println!("Aborted.");
            return Ok(());
        }
    }

    // ── Phase 12: Staging PPA Upload ─────────────────────────────────────────
    print_phase_header(12, "Staging PPA Upload");
    print_phase_explanation(12);

    // Stage0 handoff: the staging PPA rebuilds this source package and needs
    // a bootstrap compiler the staging PPA can resolve. This is a human
    // coordination step — the seed PPA holds the binaries, but arranging the
    // dependency is the team's call.
    if let Some(seed_ppa) = &stage0_seed_ppa {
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
            return Ok(());
        }
    }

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
        return Ok(());
    }

    // Open dch -r with the user's configured editor (TTY-inherited).
    crate::shell::run_interactive_command("dch", &["-r", "--no-auto-nmu"], repo_dir, &[]).await?;

    // M6: clean before staging dpkg-buildpackage -S.
    info!("cleaning build artifacts before staging source build");
    build::quilt_pop_all(repo_dir).await?;
    build::clean_build_artifacts(&parent_dir, repo_dir).await?;

    build::run_dpkg_buildpackage_source(repo_dir).await?;

    // The staging upload must match what the changelog actually says: the
    // user may have edited the version string in the dch -r editor above.
    let staging_version = changelog::read_current_version(&changelog_path)?;
    let staging_changes =
        find_changes_file_for(&parent_dir, &format!("{pkg_name}_{staging_version}"))?;
    let staging_name = staging_changes
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if confirm_sink(
        params.dry_run,
        "Upload to SHARED TEAM staging PPA",
        &[
            "  PPA    : rust-toolchain/staging",
            "  This is a shared PPA \u{2014} uploads affect the entire bootstrapping chain.",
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
    if prompt_select(
        "Confirm staging PPA build status.",
        &["Build complete on all architectures — continue", "Abort"],
        0,
    ) != 0
    {
        println!("Aborted.");
        return Ok(());
    }

    // ── Phase 13: Autopkgtests ────────────────────────────────────────────────
    print_phase_header(13, "Autopkgtests");
    print_phase_explanation(13);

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
    if prompt_select(
        "Confirm autopkgtest results.",
        &["All autopkgtests passed — continue", "Abort"],
        0,
    ) != 0
    {
        println!("Aborted.");
        return Ok(());
    }

    // ── Phase 14: Push Branch to Foundations Repository ──────────────────────
    // H3 fix: branch is pushed only after autopkgtests pass.
    print_phase_header(14, "Push Branch to Foundations Repository");
    print_phase_explanation(14);

    info!("pushing {target_branch} to {git_remote}");
    if confirm_sink(
        params.dry_run,
        "Push branch to Foundations repository",
        &[
            &format!("  Branch : {target_branch}"),
            &format!("  Remote : {git_remote}"),
        ],
    ) {
        git::push_branch(repo_dir, git_remote, &target_branch).await?;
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

    // ── Phase 15: Archive Upload (optional) ──────────────────────────────────
    print_phase_header(15, "Archive Upload (optional)");
    print_phase_explanation(15);

    print_info_box(
        "Requesting archive upload",
        &[
            "Archive upload is only needed if the backport is specifically required in the Ubuntu Archive. For bootstrapping future Rust versions, the staging PPA is sufficient.",
            "",
            "If archive upload is needed, contact the Ubuntu Security team with:",
            &format!(
                "  • Bug link      : https://bugs.launchpad.net/ubuntu/+bug/{}",
                lp_bug.as_deref().unwrap_or("<no bug>")
            ),
            "  • Staging PPA   : https://launchpad.net/~rust-toolchain/+archive/ubuntu/staging/",
            &format!("  • Package       : {pkg_name} ({new_version})"),
            "",
            "Monitor upload progress:",
            "  https://launchpad.net/~ubuntu-security-proposed/+archive/ubuntu/ppa/+packages",
        ],
    );
    prompt_select("Backport workflow complete.", &["Finish"], 0);

    println!("\nthermite backport complete.");
    Ok(())
}

// ── interactive helper loops ──────────────────────────────────────────────────

/// Build the `--extra-repository` argument for a Launchpad PPA.
///
/// `ppa_ref` is the `user/name` PPA path (e.g. `rust-toolchain/staging`).
fn ppa_extra_repository(ppa_ref: &str, release: &str) -> String {
    format!(
        "--extra-repository=deb [trusted=yes] http://ppa.launchpad.net/{ppa_ref}/ubuntu/ {release} main"
    )
}

/// Build the `--extra-repository` argument for `ppa:rust-toolchain/staging`.
///
/// The staging PPA provides the bootstrap compiler (`rustc-X.Y_old`,
/// `cargo-X.Y_old`) when it has not yet landed in the target release's
/// archive.  It is always passed to sbuild during a backport build so the
/// resolver can find the bootstrap compiler without manual intervention.
///
/// Format matches the official backport-rust documentation.
fn staging_ppa_extra_repository(release: &str) -> String {
    ppa_extra_repository("rust-toolchain/staging", release)
}

/// Run the stage0 bootstrap seed build (runbook Appendix D).
///
/// Prepares a throwaway copy of the prepared source tree, retags its top
/// changelog entry with the `~stage0` version, places the ordinary
/// orig/orig-vendor tarballs under the stage0 upstream-version filenames,
/// bundles the upstream pre-built stage0 binaries via
/// `debian/rules source_orig-stage0`, applies the temporary
/// `debian/control`/`debian/rules` edits, builds the seed source package and
/// uploads it to a personal PPA. Returns `Some` with the seed PPA reference
/// (`user/name`), or `None` when the user aborts.
///
/// The upload starts at `initial_ppa_name` and then behaves per
/// `params.stage0_ppa`: `Auto` silently continues with the next PPA in the
/// fallback sequence (`rustc-X.Y-<release>-stage0-2`, `-3`, ...), `Ask`
/// prompts before each fallback, and `Named` treats a rejection as a hard
/// error.
async fn run_stage0_seed_build(
    params: &BackportParams,
    repo_dir: &Path,
    parent_dir: &Path,
    rust_ver: &RustVersion,
    release: &str,
    new_version: &str,
    initial_ppa_name: &str,
) -> Result<Option<String>> {
    // Fail fast when the packaging no longer contains the lines the seed
    // build relies on — before the multi-gigabyte tree copy and the stage0
    // tarball download.
    stage0::verify_seed_prerequisites(repo_dir)?;

    let lpuser = &params.lpuser;
    let rust_short = rust_ver.short().to_string();
    let pkg_name = format!("rustc-{rust_short}");
    let initial_ppa_ref = format!("{lpuser}/{initial_ppa_name}");
    let stage0_ver = stage0::stage0_version(new_version)?;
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

    // Re-uploads get a fresh ~ppaN suffix, like the ordinary PPA build in
    // Phase 11. The suffix does not change the expected orig tarball names
    // (they are derived from the upstream component only).
    let seed_n = match launchpad::ppa_source_versions(lpuser, initial_ppa_name, &pkg_name).await {
        Ok(existing) => {
            let n = ppa::next_ppa_upload_number(&stage0_ver, &existing, None);
            println!("  Using version {stage0_ver}~ppa{n}.");
            n
        }
        Err(e) => {
            println!("  Could not query versions in {initial_ppa_ref} on Launchpad: {e}");
            let input = prompt_input("Seed PPA upload number? [1]");
            input.parse().unwrap_or(1)
        }
    };
    let seed_version = format!("{stage0_ver}~ppa{seed_n}");
    changelog::set_changelog_version(&seed_repo.join("debian/changelog"), &seed_version)?;
    println!("  Seed changelog version: {seed_version}");

    stage0::place_base_tarballs(
        parent_dir,
        &seed_parent,
        &rust_short,
        new_version,
        &stage0_ver,
    )
    .await?;

    // The stage0 rule uses the local toolchain's rustfmt and cargo; it must
    // match the version being packaged.
    info!("installing Rust toolchain {rust_ver} for the stage0 rule");
    let rust_bootstrap_dir = vendor::rustup_install_toolchain(rust_ver).await?;
    let stage0_tarball =
        stage0::generate_stage0_tarball(&seed_repo, &rust_bootstrap_dir, &rust_short, &stage0_ver)
            .await?;
    println!("  Stage0 tarball: {}", stage0_tarball.display());

    // The rule leaves rustbuild's cache layout under build/ (the docs' "clean
    // up any modified files, with the exception of the stage0 directory");
    // leaving it in place makes dpkg-source -b fail with unrepresentable
    // changes.
    stage0::clean_rule_artifacts(&seed_repo)?;

    // The rule's `make clean` also lets dh_clean delete editor/backup files
    // (*.bak, *.orig, ...) that upstream ships and the orig tarball contains;
    // restore the tracked ones or dpkg-source -b aborts with "unexpected
    // upstream changes".
    stage0::restore_dh_clean_deletions(repo_dir, &seed_repo).await?;

    stage0::apply_seed_edits(&seed_repo).await?;

    build::quilt_pop_all(&seed_repo).await?;
    build::clean_build_artifacts(&seed_parent, &seed_repo).await?;
    info!("building stage0 seed source package");
    build::run_dpkg_buildpackage_source(&seed_repo).await?;

    let seed_changes =
        find_changes_file_for(&seed_parent, &format!("rustc-{rust_short}_{seed_version}"))?;
    let seed_changes_name = seed_changes
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Upload, per `params.stage0_ppa` when Launchpad rejects the upload:
    // tarball filenames come from the version string, so a regenerated
    // stage0 tarball (same name, different contents) can never re-enter a
    // PPA that already received the previous contents. `Auto` continues
    // silently in rustc-<X.Y>-<release>-stage0-2, -stage0-3, ...; `Ask`
    // prompts before each step; `Named` fails hard. Every downstream phase
    // uses whichever seed PPA the upload actually landed in.
    //
    // dput refuses to re-upload a `.changes` file it has already uploaded
    // once (its `.ppa.upload` marker) — and the marker is written even when
    // Launchpad REJECTS the upload, which is exactly the fallback case. The
    // marker is a local convenience guard; Launchpad decides acceptance, so
    // remove it before every upload attempt.
    let mut upload_ppa_name = initial_ppa_name.to_owned();
    let mut create_confirmed = !matches!(params.stage0_ppa, Stage0Ppa::Ask);
    let uploaded_ppa_name = loop {
        ensure_seed_ppa_exists(params, lpuser, &upload_ppa_name, create_confirmed).await?;
        let upload_ppa_ref = format!("{lpuser}/{upload_ppa_name}");
        if !confirm_sink(
            params.dry_run,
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
            // dput exiting zero only means the files reached the upload
            // queue: Launchpad's upload processor accepts or rejects
            // asynchronously — a rejected upload never publishes, dput's
            // output stays clean, and the rejection arrives by email only.
            // Verify the version actually appeared before treating the
            // upload as successful.
            let published =
                wait_for_ppa_publication(lpuser, &upload_ppa_name, &pkg_name, &seed_version)
                    .await?;
            if !published {
                outcome = Err(ThermiteError::CommandFailed {
                    cmd: "seed upload verification".to_owned(),
                    code: 0,
                    stdout: String::new(),
                    stderr: format!(
                        "Rejected: {seed_version} was not published to {upload_ppa_ref} \
                         within {UPLOAD_PROCESSING_TIMEOUT_SECS} s — Launchpad's upload \
                         processor most likely rejected the upload (check the rejection \
                         email)."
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
                let next = match &params.stage0_ppa {
                    Stage0Ppa::Named(_) => {
                        println!("  --stage0-ppa names a single PPA; refusing to fall back.");
                        return Err(ThermiteError::CommandFailed {
                            cmd: "stage0 seed upload".to_owned(),
                            code: 0,
                            stdout,
                            stderr,
                        });
                    }
                    _ => stage0::next_seed_ppa_name(&upload_ppa_name),
                };
                let Some(next) = next else {
                    return Err(ThermiteError::CommandFailed {
                        cmd: "stage0 seed upload".to_owned(),
                        code: 0,
                        stdout,
                        stderr,
                    });
                };
                match &params.stage0_ppa {
                    Stage0Ppa::Auto => {
                        println!("  Continuing with the next seed PPA: {lpuser}/{next}");
                    }
                    _ => {
                        if prompt_select(
                            "Launchpad rejected the seed upload — a common cause is a \
                             same-named tarball with different contents already existing \
                             in this PPA (tarball names come from the version string, so \
                             a regenerated stage0 tarball cannot re-enter it). Create the \
                             next seed PPA and upload there?",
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
                    }
                }
                // The fallback (prompt or silent walk) approved creating
                // the next PPA and uploading there; skip the duplicate
                // creation confirmation.
                create_confirmed = true;
                upload_ppa_name = next;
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
async fn ensure_seed_ppa_exists(
    params: &BackportParams,
    lpuser: &str,
    ppa_name: &str,
    create_confirmed: bool,
) -> Result<()> {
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
    if (create_confirmed && !params.dry_run)
        || confirm_sink(
            params.dry_run,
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

/// Find the `.changes` file for a specific source package version.
///
/// Prefers the exact `<package>_<version>_source.changes` name produced by
/// `dpkg-buildpackage -S`; falls back to the newest `.changes` file whose name
/// starts with `<package>_<version>`. Selecting by version matters when
/// several related source packages (e.g. a stage0 seed and the real build)
/// could share a directory.
fn find_changes_file_for(parent_dir: &Path, pkg_version_prefix: &str) -> Result<PathBuf> {
    let exact = parent_dir.join(format!("{pkg_version_prefix}_source.changes"));
    if exact.exists() {
        return Ok(exact);
    }
    let mut entries: Vec<_> = std::fs::read_dir(parent_dir)?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.starts_with(pkg_version_prefix) && name.ends_with(".changes")
        })
        .collect();

    // Sort newest-first by modification time.
    entries.sort_by(|a, b| {
        let mt_a = a.metadata().and_then(|m| m.modified()).ok();
        let mt_b = b.metadata().and_then(|m| m.modified()).ok();
        mt_b.cmp(&mt_a)
    });

    entries.into_iter().next().map(|e| e.path()).ok_or_else(|| {
        crate::error::ThermiteError::CommandFailed {
            cmd: "dpkg-buildpackage".to_owned(),
            code: 0,
            stdout: String::new(),
            stderr: format!(
                "no .changes file for '{pkg_version_prefix}' found in {}",
                parent_dir.display()
            ),
        }
    })
}

/// Interactive local build loop using sbuild.
///
/// `extra_repositories` are passed to sbuild as `--extra-repository` args so
/// the bootstrap compiler can be resolved (staging PPA, plus the stage0 seed
/// PPA when this backport used `--stage0`).
///
/// Returns `Ok(true)` when the build succeeds, `Ok(false)` when the user
/// chooses to abort from the retry prompt.
async fn run_interactive_local_build(
    repo_dir: &Path,
    parent_dir: &Path,
    release: &str,
    extra_repositories: &[String],
) -> Result<bool> {
    let extra_args: Vec<String> = extra_repositories.to_vec();
    loop {
        // M3: quilt pop -a before cleaning to avoid leaving modified source
        // files without quilt tracking them.
        build::quilt_pop_all(repo_dir).await?;
        build::clean_build_artifacts(parent_dir, repo_dir).await?;
        match build::run_sbuild(repo_dir, release, &extra_args).await? {
            build::SbuildResult::Success => {
                println!("  sbuild succeeded.");
                return Ok(true);
            }
            build::SbuildResult::Failure {
                log_path,
                stdout,
                stderr,
            } => {
                let failures = log_path
                    .as_ref()
                    .and_then(|p| build::extract_test_failures(p).ok())
                    .unwrap_or_default();

                // Resolve an absolute path for display, and pick the right
                // message depending on whether sbuild produced a real build
                // log or we fell back to capturing its output.
                let log_line = match log_path
                    .as_ref()
                    .and_then(|p| std::fs::canonicalize(p).ok())
                {
                    Some(abs) => format!("Build log: {}", abs.display()),
                    None => {
                        // No file at all (even our fallback write failed).
                        // Surface a snippet of the captured output inline.
                        let snippet = if !stderr.trim().is_empty() {
                            stderr.trim()
                        } else {
                            stdout.trim()
                        };
                        let snippet: String = snippet.chars().take(400).collect();
                        format!(
                            "sbuild failed before producing a build log. Captured output:\n{snippet}"
                        )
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
                        "Quick reference (see Phase 4 compatibility guidance for details):",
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
                if !failures.is_empty() {
                    println!("  Extracted {} test failure section(s).", failures.len());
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
                    0 => { /* retry — loop continues */ }
                    1 => {
                        println!(
                            "  Warning: skipping failed local build. \
                             Proceeding to source package build."
                        );
                        return Ok(true);
                    }
                    _ => return Ok(false),
                }
            }
        }
    }
}

/// Launchpad's upload processor accepts or rejects an upload asynchronously
/// after dput queues the files, and the stage0 tarball is multi-GB — give it
/// enough time to checksum before concluding a rejection.
const UPLOAD_PROCESSING_TIMEOUT_SECS: u64 = 600;
const UPLOAD_PROCESSING_POLL_SECS: u64 = 20;

/// Wait until `version` of `pkg_name` shows up in the PPA `lpuser/ppa_name`,
/// or the timeout elapses.
///
/// dput exiting zero only means the files reached the upload queue:
/// Launchpad's upload processor accepts or rejects the package
/// asynchronously, and a rejected upload never creates a publication — dput's
/// output stays clean and the rejection arrives by email only. Polling for
/// the version's appearance closes that gap: an accepted upload shows up as
/// Pending (then Published) within minutes, a rejected one never appears.
///
/// Returns `true` when the version appeared.
///
/// # Errors
///
/// Propagates Launchpad query errors.
async fn wait_for_ppa_publication(
    lpuser: &str,
    ppa_name: &str,
    pkg_name: &str,
    version: &str,
) -> Result<bool> {
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(UPLOAD_PROCESSING_TIMEOUT_SECS);
    let mut elapsed: u64 = 0;
    loop {
        let existing = launchpad::ppa_source_versions(lpuser, ppa_name, pkg_name).await?;
        if existing.iter().any(|v| v == version) {
            return Ok(true);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(false);
        }
        println!(
            "  Waiting for Launchpad to process the upload ({elapsed}s elapsed, \
             timeout {UPLOAD_PROCESSING_TIMEOUT_SECS}s)..."
        );
        tokio::time::sleep(Duration::from_secs(UPLOAD_PROCESSING_POLL_SECS)).await;
        elapsed += UPLOAD_PROCESSING_POLL_SECS;
    }
}

/// The PPA dependencies a personal backport PPA needs.
///
/// The staging PPA provides the bootstrap compiler; the stage0 seed PPA is
/// added when the run bootstraps from upstream stage0 binaries (runbook
/// Appendix D).
fn personal_ppa_dependencies(stage0_seed_ppa: Option<&str>) -> Vec<String> {
    let mut dependencies = vec!["rust-toolchain/staging".to_owned()];
    if let Some(seed_ppa) = stage0_seed_ppa {
        dependencies.push(seed_ppa.to_owned());
    }
    dependencies
}

/// The Launchpad configuration steps a personal PPA needs before its first
/// backport build.
///
/// `ppa_url` is the PPA's Launchpad page, shown so the user can open it
/// directly to verify the configuration.
fn personal_ppa_config_lines(
    ppa_url: &str,
    rust_short: &str,
    stage0_seed_ppa: Option<&str>,
) -> Vec<String> {
    let mut lines = vec![
        format!("PPA page: {ppa_url}"),
        String::new(),
        "thermite configures the PPA via ppa-dev-tools at creation:".to_owned(),
        "  1. Processors: all architectures (incl. riscv64) — the ppa create default.".to_owned(),
        "  2. Ubuntu dependencies: 'Security' (backports target the security pocket).".to_owned(),
        "  3. PPA dependency: ppa:rust-toolchain/staging — provides the bootstrap compiler."
            .to_owned(),
    ];
    if let Some(seed_ppa) = stage0_seed_ppa {
        lines.push(format!(
            "  4. PPA dependency: ppa:{seed_ppa} — provides the rustc-{rust_short}/cargo-{rust_short} \
             binaries this stage0-bootstrapped build compiles with."
        ));
    }
    lines
}

/// Ensure an existing personal PPA depends on the stage0 seed PPA.
///
/// A PPA that already exists was configured outside this run, so the seed
/// dependency may be missing — without it the Launchpad build stalls in
/// `Dependency wait` because the bootstrap compiler cannot be resolved.
/// `ppa set --ppa-dependencies` adds the dependency; Launchpad rejects one
/// that is already present, which means the PPA is configured. Any other
/// failure falls back to a manual-configuration prompt so the workflow never
/// proceeds silently misconfigured.
///
/// Returns `Ok(true)` to continue, `Ok(false)` when the user aborts.
async fn ensure_stage0_dependency(
    params: &BackportParams,
    ppa_ref: &str,
    stage0_seed_ppa: Option<&str>,
) -> Result<bool> {
    let Some(seed_ppa) = stage0_seed_ppa else {
        return Ok(true);
    };
    if confirm_sink(
        params.dry_run,
        "Add stage0 seed PPA dependency",
        &[
            &format!("  PPA        : {ppa_ref}"),
            &format!("  Dependency : ppa:{seed_ppa}"),
        ],
    ) {
        match ppa::add_ppa_dependencies(ppa_ref, &[seed_ppa.to_owned()]).await {
            Ok(()) => println!("  Dependency ppa:{seed_ppa} is in place."),
            Err(e) => {
                println!("  Could not set the PPA dependency automatically: {e}");
                println!("  This is expected when the dependency is already configured;");
                println!("  otherwise add it on the PPA page under 'Edit PPA Dependencies'.");
                if prompt_select(
                    &format!("Ensure {ppa_ref} depends on ppa:{seed_ppa}, then continue."),
                    &["Dependency in place — continue", "Abort"],
                    0,
                ) != 0
                {
                    println!("Aborted.");
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// Ensure the personal PPA exists, creating it on Launchpad when it does not.
///
/// The PPA is configured at creation time via `ppa-dev-tools`: the `security`
/// pocket (backports target the security pocket) and the PPA dependencies
/// that supply the bootstrap compiler — the staging PPA, plus the stage0 seed
/// PPA when the run used `--stage0`. When the PPA already exists, the stage0
/// seed dependency is ensured and the user is reminded to verify the pocket
/// and processors: a PPA configured outside this run may be missing them,
/// and thermite does not inspect or change an existing PPA's configuration.
///
/// Returns `Ok(true)` to continue, `Ok(false)` when the user aborts.
///
/// When Launchpad cannot be queried (e.g. offline), the user decides whether
/// to create the PPA anyway, assume it exists, or abort: a failed existence
/// check must not kill the workflow, because `ppa create` and `dput` would
/// still work.
async fn ensure_personal_ppa(
    params: &BackportParams,
    lpuser: &str,
    ppa_name: &str,
    rust_short: &str,
    stage0_seed_ppa: Option<&str>,
) -> Result<bool> {
    let ppa_ref = format!("{lpuser}/{ppa_name}");
    let ppa_exists = match launchpad::ppa_exists(lpuser, ppa_name).await {
        Ok(found) => found,
        Err(e) => {
            println!("  Could not check Launchpad for PPA {ppa_ref}: {e}");
            match prompt_select(
                "How would you like to proceed?",
                &[
                    "Create the PPA anyway",
                    "Assume it already exists — continue",
                    "Abort",
                ],
                0,
            ) {
                0 => false,
                1 => return ensure_stage0_dependency(params, &ppa_ref, stage0_seed_ppa).await,
                _ => return Ok(false),
            }
        }
    };
    if ppa_exists {
        println!("  PPA {ppa_ref} already exists on Launchpad.");
        println!("  PPA page: https://launchpad.net/~{lpuser}/+archive/ubuntu/{ppa_name}");
        // thermite configures a PPA it creates itself; an existing PPA's
        // pocket and processors are not inspected or changed — remind the
        // user what a backport build needs.
        println!("  Verify this PPA on the Launchpad page — a backport needs Ubuntu");
        println!("  dependencies 'Security' (the security pocket) and all processors.");
        return ensure_stage0_dependency(params, &ppa_ref, stage0_seed_ppa).await;
    }

    let ppa_url = format!("https://launchpad.net/~{lpuser}/+archive/ubuntu/{ppa_name}");
    let config_lines = personal_ppa_config_lines(&ppa_url, rust_short, stage0_seed_ppa);
    let config_refs: Vec<&str> = config_lines.iter().map(|s| s.as_str()).collect();
    print_info_box(&format!("Create personal PPA: {ppa_ref}"), &config_refs);

    if confirm_sink(
        params.dry_run,
        "Create Launchpad PPA",
        &[&format!(" PPA: {ppa_ref}")],
    ) {
        let dependencies = personal_ppa_dependencies(stage0_seed_ppa);
        match ppa::create_ppa(ppa_name, &dependencies, Some("security")).await {
            Ok(ppa_url) => {
                if !ppa_url.is_empty() {
                    println!("  PPA created: {ppa_url}");
                }
            }
            Err(e) => {
                // A private PPA is invisible to anonymous API queries, so the
                // existence check above can report "missing" for a PPA that is
                // actually there; offer to continue instead of failing hard.
                println!("  ppa create failed: {e}");
                if prompt_select(
                    "How would you like to proceed?",
                    &["Continue anyway (assume the PPA exists)", "Abort"],
                    0,
                ) != 0
                {
                    return Ok(false);
                }
                return ensure_stage0_dependency(params, &ppa_ref, stage0_seed_ppa).await;
            }
        }
    }

    // PPA dependencies must be in place before the first upload, or the
    // Launchpad builder cannot resolve the bootstrap compiler. thermite sets
    // them via ppa-dev-tools; this pause lets the user verify (and fix in the
    // browser) anything the tooling could not apply.
    if prompt_select(
        "Verify the PPA configuration (processors, dependencies) on Launchpad, then continue.",
        &["PPA configured — continue", "Abort"],
        0,
    ) != 0
    {
        println!("Aborted.");
        return Ok(false);
    }
    Ok(true)
}

/// Build the source package with a temporary `~ppaN` suffix and upload it to
/// the personal PPA.
///
/// The `~ppaN` number is derived from every version Launchpad has ever seen
/// for this package in the PPA (any publication status — Launchpad rejects
/// reusing a version even after deletion) plus the numbers used earlier in
/// this run, so repeated uploads increase monotonically without colliding.
/// The suffix is PPA-only: the changelog is restored to its exact pre-upload
/// bytes afterwards, so PPA-specific changes are never committed and later
/// phases (e.g. the staging upload) see the unsuffixed version.
///
/// # Errors
///
/// Propagates any failure from the quilt/artifact cleanup, the changelog
/// edit, `dpkg-buildpackage -S`, the `.changes` lookup, the dput marker
/// cleanup, or `dput`. The changelog restore runs before the error is
/// returned.
#[allow(
    clippy::too_many_arguments,
    reason = "a private workflow helper mirroring run_stage0_seed_build's parameter style"
)]
async fn upload_to_personal_ppa(
    params: &BackportParams,
    repo_dir: &Path,
    parent_dir: &Path,
    pkg_name: &str,
    lpuser: &str,
    ppa_name: &str,
    release: &str,
    ppa_uploads: &mut HashMap<String, u32>,
) -> Result<()> {
    let changelog_path = repo_dir.join("debian/changelog");
    // Base version = current changelog version with any ~ppaN stripped, so a
    // re-run never stacks suffixes (~ppa1~ppa2).
    let current_version = changelog::read_current_version(&changelog_path)?;
    let (base_version, _) = strip_ppa_suffix(&current_version);
    let ppa_ref = format!("{lpuser}/{ppa_name}");

    let ppa_n = match launchpad::ppa_source_versions(lpuser, ppa_name, pkg_name).await {
        Ok(existing) => {
            let local_max = ppa_uploads.get(base_version).copied();
            let n = ppa::next_ppa_upload_number(base_version, &existing, local_max);
            if ppa::base_version_already_in_ppa(base_version, &existing) {
                println!(
                    "  Note: {pkg_name} {base_version} is already in {ppa_ref}; the ~ppaN \
                     upload sorts below it and will be superseded by the final staging \
                     upload."
                );
            }
            println!("  Using version {base_version}~ppa{n}.");
            n
        }
        Err(e) => {
            // Launchpad unreachable: fall back to a manual number.
            println!("  Could not query versions in {ppa_ref} on Launchpad: {e}");
            let default = ppa_uploads.get(base_version).copied().unwrap_or(0) + 1;
            let input = prompt_input(&format!("PPA upload number? [{default}]"));
            let n: u32 = input.parse().unwrap_or(default);
            println!("  Using version {base_version}~ppa{n}.");
            n
        }
    };

    // Snapshot the changelog so the temporary ~ppaN entry can be reverted
    // byte-for-byte even when the tree carries uncommitted changelog edits.
    let original_changelog = std::fs::read_to_string(&changelog_path)?;

    let result: Result<()> = async {
        info!("cleaning build artifacts before PPA source build");
        build::quilt_pop_all(repo_dir).await?;
        build::clean_build_artifacts(parent_dir, repo_dir).await?;

        ppa::add_ppa_changelog_entry(repo_dir, base_version, release, ppa_n).await?;
        build::run_dpkg_buildpackage_source(repo_dir).await?;

        let changes_file =
            find_changes_file_for(parent_dir, &format!("{pkg_name}_{base_version}~ppa{ppa_n}"))?;
        let changes_name = changes_file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if confirm_sink(
            params.dry_run,
            "Upload source package to personal PPA",
            &[
                &format!("  PPA    : {ppa_ref}"),
                &format!("  Package: {changes_name}"),
                &format!("  Version: {base_version}~ppa{ppa_n}"),
            ],
        ) {
            // dput writes the marker even when Launchpad rejects the upload
            // (dput exits zero), so a fix-and-re-upload retry of the same
            // version would otherwise be refused before reaching Launchpad.
            ppa::remove_dput_marker(&changes_file)?;
            ppa::dput_to_ppa(&ppa_ref, &changes_file).await?;
            // dput exiting zero only means the files reached the upload
            // queue — verify Launchpad actually accepted the upload (a
            // rejected upload never publishes and is only reported by email).
            let ppa_version = format!("{base_version}~ppa{ppa_n}");
            if !wait_for_ppa_publication(lpuser, ppa_name, pkg_name, &ppa_version).await? {
                return Err(ThermiteError::CommandFailed {
                    cmd: "personal PPA upload verification".to_owned(),
                    code: 0,
                    stdout: String::new(),
                    stderr: format!(
                        "Rejected: {ppa_version} was not published to {ppa_ref} within \
                         {UPLOAD_PROCESSING_TIMEOUT_SECS} s — Launchpad's upload processor \
                         most likely rejected the upload (check the rejection email)."
                    ),
                });
            }
        }
        Ok(())
    }
    .await;

    // The ~ppaN entry is PPA-only: always restore, on success and failure.
    std::fs::write(&changelog_path, original_changelog)?;
    println!("  Temporary ~ppa{ppa_n} changelog entry reverted.");

    // Remember the number so an immediate re-upload bumps past it even before
    // Launchpad indexes this upload.
    if result.is_ok() {
        ppa_uploads.insert(base_version.to_owned(), ppa_n);
    }
    result
}

/// Print the "Monitor your personal PPA build" box shown after each upload.
fn print_personal_ppa_monitor_box(lpuser: &str, ppa_name: &str) {
    print_info_box(
        "Monitor your personal PPA build",
        &[
            &format!("  https://launchpad.net/~{lpuser}/+archive/ubuntu/{ppa_name}/+builds"),
            "",
            "Wait for the build to succeed on all architectures before proceeding.",
            "",
            "If the riscv64 build fails with unrecognised RISC-V ISA extensions (only when LLVM is vendored), cherry-pick commits for the zicsr/zmmul extensions are listed in the official backport-rust guide.",
            "",
            "If a build fails with 'No space left on device' (LLVM or libgit2 vendoring), disk-space reduction steps are described in the official backport-rust guide.",
        ],
    );
}

// ── small helpers ─────────────────────────────────────────────────────────────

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
    fn find_changes_file_selects_by_version_prefix() {
        use std::fs;
        use std::time::Duration;

        let tmp = std::env::temp_dir().join(format!(
            "thermite-backport-changes-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();

        let older = tmp.join("rustc-1.85_1.85.0+dfsg~22.04-0ubuntu1~22.04.1~ppa1_source.changes");
        let newer = tmp.join("rustc-1.85_1.85.0+dfsg~22.04-0ubuntu1~22.04.1~ppa2_source.changes");
        let other_pkg = tmp.join("rustc-1.84_1.84.0_source.changes");
        fs::write(&older, "old").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&newer, "new").unwrap();
        fs::write(&other_pkg, "other").unwrap();

        let result =
            find_changes_file_for(&tmp, "rustc-1.85_1.85.0+dfsg~22.04-0ubuntu1~22.04.1").unwrap();
        assert_eq!(
            result.file_name().unwrap(),
            newer.file_name().unwrap(),
            "should pick the newest .changes for the requested version prefix"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn find_changes_file_prefers_exact_name() {
        use std::fs;
        use std::time::Duration;

        let tmp = std::env::temp_dir().join(format!(
            "thermite-backport-changes-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();

        let exact = tmp.join("rustc-1.85_1.0_source.changes");
        let newer = tmp.join("rustc-1.85_1.0~ppa2_source.changes");
        fs::write(&exact, "exact").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&newer, "newer").unwrap();

        let result = find_changes_file_for(&tmp, "rustc-1.85_1.0").unwrap();
        assert_eq!(
            result.file_name().unwrap(),
            exact.file_name().unwrap(),
            "the exact <pkg>_<version>_source.changes file must win over a newer match"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn find_changes_file_errors_for_unknown_prefix() {
        let tmp = std::env::temp_dir().join(format!(
            "thermite-backport-changes-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        assert!(find_changes_file_for(&tmp, "rustc-9.9_9.9.9").is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ppa_extra_repository_format() {
        let arg = ppa_extra_repository("jdoe/rustc-1.92-jammy-stage0", "jammy");
        assert_eq!(
            arg,
            "--extra-repository=deb [trusted=yes] http://ppa.launchpad.net/jdoe/rustc-1.92-jammy-stage0/ubuntu/ jammy main"
        );
    }

    #[test]
    fn staging_ppa_extra_repository_format() {
        let arg = staging_ppa_extra_repository("noble");
        assert_eq!(
            arg,
            "--extra-repository=deb [trusted=yes] http://ppa.launchpad.net/rust-toolchain/staging/ubuntu/ noble main"
        );
    }

    #[test]
    fn staging_ppa_extra_repository_includes_release_name() {
        let arg = staging_ppa_extra_repository("jammy");
        assert!(
            arg.contains("jammy main"),
            "expected release name in extra-repository arg, got: {arg}"
        );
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

    #[test]
    fn resolve_source_branch_name_returns_none_when_only_primary_absent_and_no_fallback() {
        // primary absent, fallback absent → None (covered above, but assert the
        // asymmetric case explicitly for clarity).
        assert_eq!(
            resolve_source_branch_name("resolute-1.85", "merge-1.85", false, false),
            None
        );
    }

    #[test]
    fn personal_ppa_config_lines_include_url_and_stage0_dependency_when_seeded() {
        let ppa_url = "https://launchpad.net/~jdoe/+archive/ubuntu/rustc-1.92-jammy";
        let plain = personal_ppa_config_lines(ppa_url, "1.92", None);
        assert_eq!(
            plain.len(),
            6,
            "URL + blank + header + 3 automated config steps: {plain:?}"
        );
        assert!(plain.first().is_some_and(|l| l.contains(ppa_url)));
        assert!(
            plain
                .iter()
                .any(|l| l.contains("ppa:rust-toolchain/staging"))
        );
        assert!(plain.iter().any(|l| l.contains("'Security'")));
        assert!(!plain.iter().any(|l| l.contains("stage0")));

        let seeded =
            personal_ppa_config_lines(ppa_url, "1.92", Some("jdoe/rustc-1.92-jammy-stage0"));
        assert!(seeded.iter().any(|l| {
            l.contains("ppa:jdoe/rustc-1.92-jammy-stage0") && l.contains("cargo-1.92")
        }));
    }

    #[test]
    fn personal_ppa_dependencies_stage0_seed_appended() {
        assert_eq!(
            personal_ppa_dependencies(None),
            vec!["rust-toolchain/staging".to_owned()]
        );
        assert_eq!(
            personal_ppa_dependencies(Some("jdoe/rustc-1.92-jammy-stage0")),
            vec![
                "rust-toolchain/staging".to_owned(),
                "jdoe/rustc-1.92-jammy-stage0".to_owned()
            ]
        );
    }
}
