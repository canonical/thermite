//! Personal Launchpad PPA operations shared by `thermite ppa` and the
//! backport workflow.
//!
//! An upload here is always a *development* upload: the changelog is given a
//! temporary `~ppaN` suffix, the source package is built and uploaded, and the
//! changelog is then restored byte-for-byte so nothing PPA-specific is ever
//! committed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tracing::info;

use crate::error::{Result, ThermiteError};
use crate::shell;
use crate::steps::{build, changelog, launchpad, ppa};
use crate::types::package_version::{RustcPackageVersion, strip_ppa_suffix};
use crate::ui::{confirm_sink, print_info_box, prompt_input, prompt_select};

/// Launchpad's upload processor accepts or rejects an upload asynchronously
/// after dput queues the files, and a stage0 tarball is multi-GB — give it
/// enough time to checksum before concluding a rejection.
const UPLOAD_PROCESSING_TIMEOUT_SECS: u64 = 600;
const UPLOAD_PROCESSING_POLL_SECS: u64 = 20;

/// Build the `--extra-repository` argument for a Launchpad PPA.
///
/// `ppa_ref` is the `user/name` PPA path (e.g. `rust-toolchain/staging`).
pub fn ppa_extra_repository(ppa_ref: &str, release: &str) -> String {
    format!(
        "--extra-repository=deb [trusted=yes] http://ppa.launchpad.net/{ppa_ref}/ubuntu/ {release} main"
    )
}

/// Build the `--extra-repository` argument for `ppa:rust-toolchain/staging`.
///
/// The staging PPA provides the bootstrap compiler (`rustc-X.Y_old`,
/// `cargo-X.Y_old`) when it has not yet landed in the target release's
/// archive. It is always passed to sbuild during a backport build so the
/// resolver can find the bootstrap compiler without manual intervention.
///
/// Format matches the official backport-rust documentation.
pub fn staging_ppa_extra_repository(release: &str) -> String {
    ppa_extra_repository("rust-toolchain/staging", release)
}

/// Find the `.changes` file for a specific source package version.
///
/// Prefers the exact `<package>_<version>_source.changes` name produced by
/// `dpkg-buildpackage -S`; falls back to the newest `.changes` file whose name
/// starts with `<package>_<version>`. Selecting by version matters when
/// several related source packages (e.g. a stage0 seed and the real build)
/// could share a directory.
pub fn find_changes_file_for(parent_dir: &Path, pkg_version_prefix: &str) -> Result<PathBuf> {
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

    entries
        .into_iter()
        .next()
        .map(|e| e.path())
        .ok_or_else(|| ThermiteError::CommandFailed {
            cmd: "dpkg-buildpackage".to_owned(),
            code: 0,
            stdout: String::new(),
            stderr: format!(
                "no .changes file for '{pkg_version_prefix}' found in {}",
                parent_dir.display()
            ),
        })
}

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
pub async fn wait_for_ppa_publication(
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
pub fn personal_ppa_dependencies(stage0_seed_ppa: Option<&str>) -> Vec<String> {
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
pub fn personal_ppa_config_lines(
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
pub async fn ensure_stage0_dependency(
    ppa_ref: &str,
    stage0_seed_ppa: Option<&str>,
    dry_run: bool,
) -> Result<bool> {
    let Some(seed_ppa) = stage0_seed_ppa else {
        return Ok(true);
    };
    if confirm_sink(
        dry_run,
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
pub async fn ensure_personal_ppa(
    lpuser: &str,
    ppa_name: &str,
    rust_short: &str,
    stage0_seed_ppa: Option<&str>,
    dry_run: bool,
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
                1 => return ensure_stage0_dependency(&ppa_ref, stage0_seed_ppa, dry_run).await,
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
        return ensure_stage0_dependency(&ppa_ref, stage0_seed_ppa, dry_run).await;
    }

    let ppa_url = format!("https://launchpad.net/~{lpuser}/+archive/ubuntu/{ppa_name}");
    let config_lines = personal_ppa_config_lines(&ppa_url, rust_short, stage0_seed_ppa);
    let config_refs: Vec<&str> = config_lines.iter().map(|s| s.as_str()).collect();
    print_info_box(&format!("Create personal PPA: {ppa_ref}"), &config_refs);

    if confirm_sink(
        dry_run,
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
                return ensure_stage0_dependency(&ppa_ref, stage0_seed_ppa, dry_run).await;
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
pub async fn upload_to_personal_ppa(
    repo_dir: &Path,
    pkg_name: &str,
    lpuser: &str,
    ppa_name: &str,
    release: &str,
    dry_run: bool,
    ppa_uploads: &mut HashMap<String, u32>,
) -> Result<()> {
    let parent_dir = repo_dir.parent().unwrap_or(repo_dir).to_path_buf();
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
        build::clean_build_artifacts(&parent_dir, repo_dir).await?;

        ppa::add_ppa_changelog_entry(repo_dir, base_version, release, ppa_n).await?;
        build::run_dpkg_buildpackage_source(repo_dir).await?;

        let changes_file = find_changes_file_for(
            &parent_dir,
            &format!("{pkg_name}_{base_version}~ppa{ppa_n}"),
        )?;
        let changes_name = changes_file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if confirm_sink(
            dry_run,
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
pub fn print_personal_ppa_monitor_box(lpuser: &str, ppa_name: &str) {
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

/// Flags for the standalone `thermite ppa` command.
#[derive(Debug, Default)]
pub struct PpaFlags {
    pub lpuser: String,
    pub release: Option<String>,
    pub ppa_name: Option<String>,
    pub dry_run: bool,
    pub stage0_ppa: Option<String>,
}

/// Implement `thermite ppa`: ensure the personal PPA exists, upload a
/// `~ppaN` source build to it, and revert the temporary changelog entry.
pub async fn run(flags: &PpaFlags, repo_dir: &Path) -> Result<()> {
    if !repo_dir.join("debian/changelog").exists() {
        return Err(ThermiteError::NotADebianPackageRoot(
            repo_dir.display().to_string(),
        ));
    }
    let version = changelog::read_current_version(&repo_dir.join("debian/changelog"))?;
    let parsed = RustcPackageVersion::parse(&version)?;
    let rust_short = parsed.upstream.short().to_string();
    let pkg_name = format!("rustc-{rust_short}");
    let release = flags.release.clone().or_else(|| {
        parsed
            .series
            .as_deref()
            .and_then(crate::types::ubuntu::UbuntuRelease::release_from_series)
            .map(str::to_owned)
    });
    let release = release.ok_or_else(|| ThermiteError::MissingParameter {
        name: "-r/--release".to_owned(),
        hint: "\n  debian/changelog does not name a Ubuntu release".to_owned(),
    })?;
    let ppa_name = flags
        .ppa_name
        .clone()
        .unwrap_or_else(|| format!("{pkg_name}-{release}"));

    shell::out_line(&format!("  Package    : {pkg_name} {version}"));
    shell::out_line(&format!("  PPA        : {}/{}", flags.lpuser, ppa_name));
    shell::out_line(&format!("  Release    : {release}"));

    if !ensure_personal_ppa(
        &flags.lpuser,
        &ppa_name,
        &rust_short,
        flags.stage0_ppa.as_deref(),
        flags.dry_run,
    )
    .await?
    {
        println!("Aborted.");
        return Ok(());
    }

    let mut uploads = HashMap::new();
    upload_to_personal_ppa(
        repo_dir,
        &pkg_name,
        &flags.lpuser,
        &ppa_name,
        &release,
        flags.dry_run,
        &mut uploads,
    )
    .await?;
    print_personal_ppa_monitor_box(&flags.lpuser, &ppa_name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(
            staging_ppa_extra_repository("noble"),
            "--extra-repository=deb [trusted=yes] http://ppa.launchpad.net/rust-toolchain/staging/ubuntu/ noble main"
        );
    }

    #[test]
    fn personal_ppa_config_lines_include_url_and_stage0_dependency_when_seeded() {
        let ppa_url = "https://launchpad.net/~jdoe/+archive/ubuntu/rustc-1.92-jammy";
        let plain = personal_ppa_config_lines(ppa_url, "1.92", None);
        assert_eq!(plain.len(), 6);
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

    #[test]
    fn find_changes_file_selects_by_version_prefix() {
        use std::time::Duration;

        let tmp = std::env::temp_dir().join(format!(
            "thermite-ppa-changes-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        let older = tmp.join("rustc-1.85_1.85.0+dfsg~22.04-0ubuntu1~22.04.1~ppa1_source.changes");
        let newer = tmp.join("rustc-1.85_1.85.0+dfsg~22.04-0ubuntu1~22.04.1~ppa2_source.changes");
        let other_pkg = tmp.join("rustc-1.84_1.84.0_source.changes");
        std::fs::write(&older, "old").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&newer, "new").unwrap();
        std::fs::write(&other_pkg, "other").unwrap();

        let result =
            find_changes_file_for(&tmp, "rustc-1.85_1.85.0+dfsg~22.04-0ubuntu1~22.04.1").unwrap();
        assert_eq!(result.file_name().unwrap(), newer.file_name().unwrap());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn find_changes_file_prefers_exact_name() {
        let tmp = std::env::temp_dir().join(format!(
            "thermite-ppa-exact-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        let exact = tmp.join("rustc-1.85_1.0_source.changes");
        let newer = tmp.join("rustc-1.85_1.0~ppa2_source.changes");
        std::fs::write(&exact, "exact").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&newer, "newer").unwrap();

        let result = find_changes_file_for(&tmp, "rustc-1.85_1.0").unwrap();
        assert_eq!(result.file_name().unwrap(), exact.file_name().unwrap());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn find_changes_file_errors_for_unknown_prefix() {
        let tmp = std::env::temp_dir().join(format!(
            "thermite-ppa-missing-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        assert!(find_changes_file_for(&tmp, "rustc-9.9_9.9.9").is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
