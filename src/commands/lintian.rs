//! The generic `thermite lintian` command.

use std::path::Path;

use crate::error::{Result, ThermiteError};
use crate::shell;
use crate::steps::lintian;
use crate::ui::print_info_box;

/// Print the lintian tags that are expected (and therefore ignorable) for a
/// versioned `rustc-X.Y` source package.
fn print_expected_tags() {
    print_info_box(
        "Expected (ignorable) Lintian tags for rustc packages",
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
}

/// Run lintian on the package at `repo_dir`, printing a summary.
///
/// The log is written to the package's parent directory as `lintian.log`, so
/// it survives outside the source tree.
pub async fn run(repo_dir: &Path) -> Result<()> {
    let changelog = repo_dir.join("debian/changelog");
    if !changelog.exists() {
        return Err(ThermiteError::NotADebianPackageRoot(
            repo_dir.display().to_string(),
        ));
    }
    let parent_dir = repo_dir.parent().unwrap_or(repo_dir);
    let log_path = parent_dir.join("lintian.log");

    let output =
        lintian::run_lintian(repo_dir, &["-i", "--tag-display-limit", "0"], &log_path).await?;
    shell::out_line(&format!("  Lintian log: {}", log_path.display()));
    shell::out_line(&format!(
        "  Errors: {}  Warnings: {}",
        output.errors.len(),
        output.warnings.len()
    ));
    print_expected_tags();
    Ok(())
}
