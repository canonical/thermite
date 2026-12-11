use std::path::Path;

use crate::error::{Result, ThermiteError};
use crate::shell::run_command;
use crate::types::package_version::strip_ppa_suffix;

/// The `--ppa-dependencies` value for `ppa create` / `ppa set`:
/// comma-separated `ppa:owner/name` addresses.
fn ppa_dependencies_arg(dependencies: &[String]) -> String {
    dependencies
        .iter()
        .map(|d| format!("ppa:{d}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Create a new PPA using `ppa-dev-tools`, configuring the main-archive
/// pocket and any explicit PPA dependencies at creation time so the PPA is
/// build-ready before its first upload.
///
/// `ppa_dependencies` are `owner/name` references (e.g.
/// `rust-toolchain/staging`). `pocket` is the Ubuntu dependency pocket
/// (`security` for backports). All processors are enabled by default.
///
/// Returns the URL of the newly created PPA.
pub async fn create_ppa(
    name: &str,
    ppa_dependencies: &[String],
    pocket: Option<&str>,
) -> Result<String> {
    let mut args: Vec<String> = vec!["create".to_owned(), name.to_owned()];
    if let Some(pocket) = pocket {
        args.push("--pocket".to_owned());
        args.push(pocket.to_owned());
    }
    if !ppa_dependencies.is_empty() {
        args.push("--ppa-dependencies".to_owned());
        args.push(ppa_dependencies_arg(ppa_dependencies));
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = run_command("ppa", &arg_refs, Path::new("."), &[]).await?;
    // The ppa tool prints the PPA URL on stdout.
    let url = output
        .stdout
        .lines()
        .find(|l| l.contains("launchpad.net"))
        .unwrap_or("")
        .trim()
        .to_owned();
    Ok(url)
}

/// Add PPA dependencies to an existing PPA via `ppa set --ppa-dependencies`.
///
/// `ppa_ref` and `dependencies` are `owner/name` references. `ppa-dev-tools`
/// adds dependencies without checking whether they are already present, and
/// Launchpad rejects a dependency that exists — callers treat that failure as
/// "already configured".
pub async fn add_ppa_dependencies(ppa_ref: &str, dependencies: &[String]) -> Result<()> {
    let deps = ppa_dependencies_arg(dependencies);
    let args = [
        "set",
        &format!("ppa:{ppa_ref}"),
        "--ppa-dependencies",
        &deps,
    ];
    run_command("ppa", &args, Path::new("."), &[]).await?;
    Ok(())
}

/// Add a temporary PPA changelog entry with the version suffixed by
/// `~ppa<upload_number>`.
///
/// Any `~ppaN` suffix already present on `version_str` is stripped first, so
/// re-uploads never stack suffixes (`~ppa1~ppa2`).
pub async fn add_ppa_changelog_entry(
    repo_dir: &Path,
    version_str: &str,
    release: &str,
    upload_number: u32,
) -> Result<()> {
    let (base_version, _) = strip_ppa_suffix(version_str);
    let ppa_version = format!("{base_version}~ppa{upload_number}");
    run_command(
        "dch",
        &[
            "-bv",
            &ppa_version,
            "--no-auto-nmu",
            "--distribution",
            release,
            "PPA upload",
        ],
        repo_dir,
        &[("VISUAL", "true"), ("EDITOR", "true")],
    )
    .await?;
    Ok(())
}

/// Compute the `~ppaN` upload number for the next upload of `base_version`.
///
/// `existing_versions` are the Debian versions ever uploaded to the target
/// PPA (any publication status — Launchpad rejects reusing a version even
/// after deletion). Only versions whose non-`~ppaN` part matches
/// `base_version`'s constrain the number; uploads of other base versions
/// (e.g. after a packaging fix) do not.
///
/// `local_max` is the highest `~ppaN` used for this base version earlier in
/// the same thermite run; Launchpad may not have indexed such an upload yet,
/// so it must still bump the counter.
///
/// Returns `1` when no prior upload exists, otherwise `max(existing, local) + 1`.
pub fn next_ppa_upload_number(
    base_version: &str,
    existing_versions: &[String],
    local_max: Option<u32>,
) -> u32 {
    let (base_clean, base_ppa) = strip_ppa_suffix(base_version);
    let mut max = local_max.unwrap_or(0);
    if let Some(n) = base_ppa {
        max = max.max(n);
    }
    for version in existing_versions {
        let (clean, ppa) = strip_ppa_suffix(version);
        if clean == base_clean
            && let Some(n) = ppa
        {
            max = max.max(n);
        }
    }
    max + 1
}

/// Whether the unsuffixed `base_version` itself has already been uploaded to
/// the PPA.
///
/// Uploading `~ppa1` afterwards still works (different version string), but
/// `~ppa1` sorts *below* the plain version (`~` sorts before any character),
/// so the PPA build is superseded by the final upload only in one direction.
/// Callers use this to warn the user.
pub fn base_version_already_in_ppa(base_version: &str, existing_versions: &[String]) -> bool {
    let (base_clean, _) = strip_ppa_suffix(base_version);
    existing_versions
        .iter()
        .any(|v| strip_ppa_suffix(v).0 == base_clean)
}

/// Whether `dput` output indicates Launchpad rejected the upload.
///
/// This only catches rejections the server reports during the dput session.
/// Most rejections are asynchronous: dput exits zero with clean output and
/// the upload processor decides later — those produce no output at all and
/// must be detected by polling for the upload's publication (the workflows'
/// `wait_for_ppa_publication`).
pub fn is_rejection(stdout: &str, stderr: &str) -> bool {
    stdout.to_lowercase().contains("reject") || stderr.to_lowercase().contains("reject")
}

/// Remove dput's `.ppa.upload` marker for `changes_file`, when present.
///
/// dput writes the marker after every upload attempt — including uploads
/// Launchpad rejects — and refuses to re-upload the same `.changes` file
/// while its marker exists. The marker is a local convenience guard;
/// Launchpad decides acceptance, so remove it before every upload attempt
/// (re-uploads and post-rejection fallbacks included).
///
/// # Errors
///
/// Returns any I/O error raised while removing the marker.
pub fn remove_dput_marker(changes_file: &Path) -> Result<()> {
    let marker = changes_file.with_extension("ppa.upload");
    if marker.exists() {
        std::fs::remove_file(&marker)?;
        println!(
            "  Removed dput marker {} — a previous upload of this .changes was attempted.",
            marker.display()
        );
    }
    Ok(())
}

/// Upload a source package `.changes` file to a PPA using `dput`.
///
/// Rejections the server reports during the session are surfaced as errors
/// even when `dput` exits zero, so callers can react to them. Note that most
/// rejections are asynchronous — dput exits zero with clean output and the
/// rejection arrives by email only — so callers must additionally verify the
/// upload's publication on Launchpad before treating it as accepted.
pub async fn dput_to_ppa(ppa_path: &str, changes_file: &Path) -> Result<()> {
    let changes_str = changes_file.to_string_lossy().to_string();
    let output = run_command(
        "dput",
        &[&format!("ppa:{ppa_path}"), &changes_str],
        Path::new("."),
        &[],
    )
    .await?;
    if is_rejection(&output.stdout, &output.stderr) {
        return Err(ThermiteError::CommandFailed {
            cmd: "dput".to_owned(),
            code: 0,
            stdout: output.stdout,
            stderr: format!("Launchpad rejected the upload:\n{}", output.stderr),
        });
    }
    Ok(())
}

/// Run `ppa tests` to get links to PPA autopkgtest results.
pub async fn get_ppa_test_urls(lpuser: &str, ppa_name: &str, release: &str) -> Result<Vec<String>> {
    let ppa_ref = format!("ppa:{lpuser}/{ppa_name}");
    let output = run_command(
        "ppa",
        &["tests", &ppa_ref, "--release", release, "--show-url"],
        Path::new("."),
        &[],
    )
    .await?;
    let urls: Vec<String> = output
        .stdout
        .lines()
        .filter(|l| l.starts_with("http"))
        .map(|l| l.to_owned())
        .collect();
    Ok(urls)
}

/// Run `ppa tests ppa:rust-toolchain/staging` to get autopkgtest trigger URLs
/// for a package in the staging PPA.
///
/// `pkg_name` should be the versioned package name (e.g. `"rustc-1.85"`).
pub async fn get_staging_ppa_test_urls(pkg_name: &str, release: &str) -> Result<Vec<String>> {
    let output = run_command(
        "ppa",
        &[
            "tests",
            "ppa:rust-toolchain/staging",
            "-p",
            pkg_name,
            "--release",
            release,
            "--show-url",
        ],
        Path::new("."),
        &[],
    )
    .await?;
    let urls: Vec<String> = output
        .stdout
        .lines()
        .filter(|l| l.starts_with("http"))
        .map(|l| l.to_owned())
        .collect();
    Ok(urls)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "1.92.0+dfsg~20.04-0ubuntu1~20.04.1";

    #[test]
    fn ppa_dependencies_arg_formats_addresses() {
        let deps = vec![
            "rust-toolchain/staging".to_owned(),
            "jdoe/rustc-1.92-jammy-stage0".to_owned(),
        ];
        assert_eq!(
            ppa_dependencies_arg(&deps),
            "ppa:rust-toolchain/staging,ppa:jdoe/rustc-1.92-jammy-stage0"
        );
        assert_eq!(ppa_dependencies_arg(&[]), "");
    }

    #[test]
    fn remove_dput_marker_removes_only_when_present() {
        let dir = std::env::temp_dir().join(format!(
            "thermite-dput-marker-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let changes = dir.join("foo_1.0_source.changes");
        std::fs::write(&changes, b"changes").unwrap();

        // No marker: a no-op.
        remove_dput_marker(&changes).unwrap();
        assert!(changes.exists(), "the .changes file must not be touched");

        // Marker present: removed, and a second pass is a no-op.
        std::fs::write(changes.with_extension("ppa.upload"), b"log").unwrap();
        remove_dput_marker(&changes).unwrap();
        assert!(!changes.with_extension("ppa.upload").exists());
        remove_dput_marker(&changes).unwrap();
        assert!(changes.exists(), "the .changes file must not be touched");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_rejection_detects_launchpad_rejections() {
        assert!(is_rejection(
            "Rejected:\nFile foo.orig.tar.xz already exists in ppa, but uploaded version has different contents.",
            ""
        ));
        assert!(is_rejection("", "dput: upload rejected by server"));
        assert!(!is_rejection("Dput succeeded", ""));
        assert!(!is_rejection("", ""));
    }

    #[test]
    fn next_ppa_upload_number_starts_at_one() {
        assert_eq!(next_ppa_upload_number(BASE, &[], None), 1);
    }

    #[test]
    fn next_ppa_upload_number_bumps_past_ppa_versions() {
        let existing = vec![format!("{BASE}~ppa1"), format!("{BASE}~ppa3")];
        assert_eq!(next_ppa_upload_number(BASE, &existing, None), 4);
    }

    #[test]
    fn next_ppa_upload_number_ignores_other_base_versions() {
        // A ~ppaN upload of a different base version (e.g. after a packaging
        // fix bumped the debian revision) does not constrain this base.
        let existing = vec!["1.92.0+dfsg~20.04-0ubuntu1~20.04.2~ppa5".to_owned()];
        assert_eq!(next_ppa_upload_number(BASE, &existing, None), 1);
    }

    #[test]
    fn next_ppa_upload_number_strips_suffix_from_base() {
        // A re-run whose changelog still carries ~ppa1 must not stack
        // suffixes; the base is matched with ~ppaN stripped.
        let existing = vec![format!("{BASE}~ppa2")];
        assert_eq!(
            next_ppa_upload_number(&format!("{BASE}~ppa1"), &existing, None),
            3
        );
    }

    #[test]
    fn next_ppa_upload_number_respects_local_max() {
        // An upload from earlier in this run may not be indexed by Launchpad
        // yet, but it must still bump the counter.
        assert_eq!(next_ppa_upload_number(BASE, &[], Some(3)), 4);
        let existing = vec![format!("{BASE}~ppa1")];
        assert_eq!(next_ppa_upload_number(BASE, &existing, Some(3)), 4);
    }

    #[test]
    fn next_ppa_upload_number_takes_max_of_ppa_and_local() {
        let existing = vec![format!("{BASE}~ppa2")];
        assert_eq!(next_ppa_upload_number(BASE, &existing, Some(5)), 6);
    }

    #[test]
    fn base_version_already_in_ppa_detects_exact_match() {
        let existing = vec![BASE.to_owned(), format!("{BASE}~ppa1")];
        assert!(base_version_already_in_ppa(BASE, &existing));
        assert!(!base_version_already_in_ppa(
            "1.92.0+dfsg~20.04-0ubuntu1~20.04.2",
            &existing
        ));
    }

    /// The `~ppaN` suffix must never stack: re-running with a changelog that
    /// still carries `~ppa1` must produce `~ppa<N+1>`, not `~ppa1~ppa2`.
    /// Runs real `dch`, skipped when devscripts is not installed.
    #[tokio::test]
    async fn add_ppa_changelog_entry_strips_existing_suffix() {
        if crate::shell::which("dch").is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "thermite-ppa-changelog-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(dir.join("debian")).unwrap();
        std::fs::write(
            dir.join("debian/changelog"),
            format!(
                "rustc-1.92 ({BASE}~ppa1) jammy; urgency=medium\n\n\
                 \x20 * Backport to jammy\n\n\
                 \x20 -- Test User <test@example.com>  Mon, 01 Jan 2026 00:00:00 +0000\n"
            ),
        )
        .unwrap();

        add_ppa_changelog_entry(&dir, &format!("{BASE}~ppa1"), "jammy", 2)
            .await
            .unwrap();

        let content = std::fs::read_to_string(dir.join("debian/changelog")).unwrap();
        let first_line = content.lines().next().unwrap();
        assert!(
            first_line.contains(&format!("{BASE}~ppa2")),
            "top entry must carry the bumped ~ppa2 suffix: {first_line}"
        );
        assert!(
            !content.contains("~ppa1~ppa2"),
            "suffixes must never stack: {first_line}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
