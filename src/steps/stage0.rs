//! Stage0 bootstrap seed build (backport runbook Appendix D).
//!
//! When no packaged `rustc-(N-1)` exists for the target Ubuntu release, the
//! bootstrapping chain has no starting point. The upstream Rust project
//! publishes pre-built stage0 compilers that can bootstrap the packaged
//! version instead. This module implements the two-build procedure:
//!
//! 1. A **seed build** of the same package with a `~stage0` version marker,
//!    the pre-built binaries bundled as an `orig-stage0` component tarball,
//!    and the packaged-compiler Build-Depends removed. The seed is built in a
//!    dedicated personal PPA and its `rustc-N` / `cargo-N` binaries become the
//!    bootstrapping compiler for step 2.
//! 2. The **real backport build** (the ordinary workflow phases), pointed at
//!    the seed PPA for its bootstrap compiler.
//!
//! All seed edits happen in a throwaway copy of the source tree; the
//! maintainer's branch is never touched. Reference:
//! `docs/rust-backporting-runbook.md` Appendix D and the official
//! backport-rust guide, section "Using an upstream stage0 bootstrap toolchain".

use std::path::{Path, PathBuf};

use tracing::info;

use crate::error::{Result, ThermiteError};
use crate::shell::run_command;
use crate::types::package_version::RustcPackageVersion;

/// Derive the stage0 seed version from a backport version.
///
/// Inserts the `~stage0` marker immediately before the hyphen, e.g.
/// `1.92.0+dfsg~20.04-0ubuntu1~20.04.1` becomes
/// `1.92.0+dfsg~20.04~stage0-0ubuntu1~20.04.1`.
///
/// # Errors
///
/// Returns [`ThermiteError::InvalidRustVersion`] when `base_version` is not a
/// valid rustc package version string.
pub fn stage0_version(base_version: &str) -> Result<String> {
    let mut version = RustcPackageVersion::parse(base_version)?;
    version.set_stage0(true);
    Ok(version.to_string())
}

/// The upstream component of a Debian version string (everything before
/// `-0ubuntu`). Tarball filenames are built from the upstream component only.
fn upstream_component(version_str: &str) -> &str {
    version_str
        .split_once("-0ubuntu")
        .map_or(version_str, |(upstream, _)| upstream)
}

/// Copy the prepared source working tree to `seed_repo` for the seed build.
///
/// Any existing `seed_repo` is removed first so every run starts from a fresh
/// copy of the current tree (a stale seed tree from an aborted run would carry
/// half-applied state into the seed package). The copy excludes `.git` (the
/// seed is a throwaway build tree), `.pc` (quilt state — patches are applied
/// fresh by the build), `stage0/` (recreated by the stage0 rule) and `build/`
/// (rustbuild output — never part of the source package). The tree can be
/// several GB; this is a real copy because the seed build mutates shared files
/// in place.
///
/// The copy is a `tar` stream with the exclusions anchored to the top
/// level, so `.git` is never written to disk (it can be hundreds of MB) and
/// nested directories that happen to share those names survive. The trailing
/// `rm -rf` is a no-op safety net in case the exclusion patterns ever stop
/// matching GNU tar's `./`-prefixed member names.
///
/// # Errors
///
/// Returns any I/O or command error raised while copying.
pub async fn copy_tree(repo_dir: &Path, seed_repo: &Path) -> Result<()> {
    let src = repo_dir.to_string_lossy().to_string();
    let dst = seed_repo.to_string_lossy().to_string();
    run_command(
        "bash",
        &[
            "-c",
            "set -o pipefail; \
             rm -rf \"$2\" \
             && mkdir -p \"$(dirname \"$2\")\" \"$2\" \
             && tar -C \"$1\" --exclude=./.git --exclude=./.pc --exclude=./stage0 \
                     --exclude=./build -cf - . \
             | tar -C \"$2\" -xf - \
             && rm -rf \"$2\"/.git \"$2\"/.pc \"$2\"/stage0 \"$2\"/build",
            "copy-tree",
            &src,
            &dst,
        ],
        Path::new("."),
        &[],
    )
    .await?;
    Ok(())
}

/// Hard-link `from` to `to`, falling back to a full copy when the files live
/// on different filesystems.
///
/// Any existing destination is removed first: `hard_link` fails with `EEXIST`
/// when `to` exists, and `fs::copy` onto a destination that is hardlinked to
/// `from` itself truncates the shared inode — a self-copy through the link
/// that leaves both names empty (this is how a seed-build re-run zeroed the
/// ordinary orig tarballs).
///
/// # Errors
///
/// Returns any I/O error raised by the remove, link or copy.
pub fn link_or_copy(from: &Path, to: &Path) -> Result<()> {
    match std::fs::remove_file(to) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
        Ok(()) => {}
    }
    if std::fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to)?;
    Ok(())
}

/// Place the ordinary orig and orig-vendor tarballs in `seed_parent` under
/// the stage0 version's filenames.
///
/// The seed source version's upstream component carries the `~stage0` marker,
/// so `dpkg-source` looks for `rustc-N_<upstream~stage0>.orig.tar.xz` etc.
/// The tarball *contents* are identical to the ordinary backport tarballs;
/// only the names change. Tarballs are hard-linked when possible.
///
/// The orig tarball is required; the orig-vendor tarball is optional (it is
/// only produced for Rust 1.89+).
///
/// # Errors
///
/// Returns an error when the orig tarball cannot be found.
pub async fn place_base_tarballs(
    parent_dir: &Path,
    seed_parent: &Path,
    rust_short: &str,
    base_version: &str,
    stage0_version_str: &str,
) -> Result<()> {
    let base_upstream = upstream_component(base_version);
    let stage0_upstream = upstream_component(stage0_version_str);

    for (suffix, required) in [("orig.tar.xz", true), ("orig-vendor.tar.xz", false)] {
        let source = parent_dir.join(format!("rustc-{rust_short}_{base_upstream}.{suffix}"));
        let dest = seed_parent.join(format!("rustc-{rust_short}_{stage0_upstream}.{suffix}"));
        if !source.exists() {
            if required {
                return Err(ThermiteError::CommandFailed {
                    cmd: "stage0 seed preparation".to_owned(),
                    code: 0,
                    stdout: String::new(),
                    stderr: format!(
                        "orig tarball not found: {}\n\
                         Run Phases 4–5 of the backport first.",
                        source.display()
                    ),
                });
            }
            info!("no {suffix} tarball present — skipping (Rust < 1.89 has no vendor tarball)");
            continue;
        }
        link_or_copy(&source, &dest)?;
    }
    Ok(())
}

/// The `DEB_*` variables dpkg's `/usr/share/dpkg/architecture.mk` exports
/// (BUILD/HOST/TARGET machines, plus the packaging's RUST_TYPE extras).
///
/// dpkg-architecture gives these environment variables precedence over its
/// `-a <arch>` flag, and dpkg's make snippet exports every one of them. Once
/// `debian/rules` has included it, any `dpkg-architecture -a <arch> -q...`
/// query — such as the per-architecture mapping in
/// `debian/architecture-test.mk` that `make_orig-stage0_tarball.sh` relies on
/// — silently returns the *build* architecture instead, so the stage0 tarball
/// ends up with x86_64 binaries only. Exporting the variables **empty** makes
/// dpkg's `?=` lazy definitions keep the empty value, and dpkg-architecture
/// ignores an empty variable, so the per-arch queries compute the requested
/// architecture again.
const DPKG_ARCH_VARS: &[&str] = &[
    "DEB_BUILD_ARCH",
    "DEB_BUILD_ARCH_ABI",
    "DEB_BUILD_ARCH_LIBC",
    "DEB_BUILD_ARCH_OS",
    "DEB_BUILD_ARCH_CPU",
    "DEB_BUILD_ARCH_BITS",
    "DEB_BUILD_ARCH_ENDIAN",
    "DEB_BUILD_GNU_CPU",
    "DEB_BUILD_GNU_SYSTEM",
    "DEB_BUILD_GNU_TYPE",
    "DEB_BUILD_MULTIARCH",
    "DEB_BUILD_RUST_TYPE",
    "DEB_HOST_ARCH",
    "DEB_HOST_ARCH_ABI",
    "DEB_HOST_ARCH_LIBC",
    "DEB_HOST_ARCH_OS",
    "DEB_HOST_ARCH_CPU",
    "DEB_HOST_ARCH_BITS",
    "DEB_HOST_ARCH_ENDIAN",
    "DEB_HOST_GNU_CPU",
    "DEB_HOST_GNU_SYSTEM",
    "DEB_HOST_GNU_TYPE",
    "DEB_HOST_MULTIARCH",
    "DEB_HOST_RUST_TYPE",
    "DEB_TARGET_ARCH",
    "DEB_TARGET_ARCH_ABI",
    "DEB_TARGET_ARCH_LIBC",
    "DEB_TARGET_ARCH_OS",
    "DEB_TARGET_ARCH_CPU",
    "DEB_TARGET_ARCH_BITS",
    "DEB_TARGET_ARCH_ENDIAN",
    "DEB_TARGET_GNU_CPU",
    "DEB_TARGET_GNU_SYSTEM",
    "DEB_TARGET_GNU_TYPE",
    "DEB_TARGET_MULTIARCH",
    "DEB_TARGET_RUST_TYPE",
];

/// The Rust triples the stage0 tarball must contain toolchains for: the
/// default `upstream_bootstrap_arch` list of `make_orig-stage0_tarball.sh`
/// mapped through `debian/architecture.mk`'s `rust_cpu` substitutions.
const STAGE0_RUST_TRIPLES: &[&str] = &[
    "x86_64-unknown-linux-gnu",      // amd64
    "aarch64-unknown-linux-gnu",     // arm64
    "armv7-unknown-linux-gnueabihf", // armhf
    "i686-unknown-linux-gnu",        // i386
    "powerpc64le-unknown-linux-gnu", // ppc64el
    "s390x-unknown-linux-gnu",       // s390x
    "riscv64gc-unknown-linux-gnu",   // riscv64
];

/// Run `debian/rules source_orig-stage0` and rename the resulting tarball.
///
/// Requires `RUST_BOOTSTRAP_DIR` to point at a local rustup toolchain of the
/// version being packaged (used by the rule for its `rustfmt` and `cargo`).
/// The rule downloads pre-built stage0 binaries for all Ubuntu-supported
/// architectures and bundles them into `../rustc_<upstream>.orig-stage0.tar.xz`,
/// which is then renamed to the packaging filename convention
/// `rustc-<X.Y>_<upstream>.orig-stage0.tar.xz`.
///
/// The rule runs with every exported `DEB_*` variable set to the empty string
/// (see `DPKG_ARCH_VARS`) so its per-architecture downloads resolve the
/// requested architectures instead of the build architecture.
///
/// Returns the path to the renamed stage0 tarball, verified to contain a
/// toolchain for every architecture (see
/// [`verify_stage0_tarball_arches`]).
///
/// # Errors
///
/// Returns an error when the rule fails, the expected tarball is not found,
/// or the tarball does not cover every architecture.
pub async fn generate_stage0_tarball(
    seed_repo: &Path,
    rust_bootstrap_dir: &Path,
    rust_short: &str,
    seed_version: &str,
) -> Result<PathBuf> {
    let parent = seed_repo.parent().unwrap_or(seed_repo);
    let bootstrap_str = rust_bootstrap_dir.to_string_lossy().to_string();
    info!("generating stage0 tarball (downloads upstream binaries; slow)");
    let mut env: Vec<(&str, &str)> = DPKG_ARCH_VARS.iter().map(|var| (*var, "")).collect();
    env.push(("RUST_BOOTSTRAP_DIR", &bootstrap_str));
    run_command("debian/rules", &["source_orig-stage0"], seed_repo, &env).await?;

    // The rule writes `../rustc_<upstream>.orig-stage0.tar.xz` (source package
    // name without the version suffix). Find it and rename it to the packaging
    // filename convention used by the other orig tarballs.
    let produced = find_newest(parent, ".orig-stage0.tar.xz", "rustc_")?;
    let upstream = upstream_component(seed_version);
    let dest = parent.join(format!("rustc-{rust_short}_{upstream}.orig-stage0.tar.xz"));
    std::fs::rename(&produced, &dest)?;
    verify_stage0_tarball_arches(&dest).await?;
    Ok(dest)
}

/// Verify that the generated stage0 tarball bundles a toolchain for every
/// architecture the seed PPA build needs.
///
/// On the Launchpad builder, `HAVE_BINARY_TARBALL` in `debian/rules` matches
/// `stage0/*/*<rust type>*` to decide that the bundled stage0 supplies the
/// bootstrap compiler for that architecture. A tarball missing an
/// architecture leaves the builder without one: the seed package has the
/// `rustc-`/`cargo-` Build-Depends commented out, `RUST_BOOTSTRAP_DIR` is
/// empty, and the build fails with "no cargo executable found at
/// /bin/cargo". Verifying here — before the upload — turns an hours-later
/// PPA failure into an immediate error.
///
/// # Errors
///
/// Returns [`ThermiteError::CommandFailed`] naming the missing
/// architectures when the tarball does not cover all of them.
pub async fn verify_stage0_tarball_arches(tarball: &Path) -> Result<()> {
    let tarball_str = tarball.to_string_lossy().to_string();
    let listing = run_command("tar", &["-tf", &tarball_str], Path::new("."), &[]).await?;
    let missing: Vec<&str> = STAGE0_RUST_TRIPLES
        .iter()
        .copied()
        .filter(|triple| {
            let suffix = format!("-{triple}.tar.xz");
            !listing
                .stdout
                .lines()
                .any(|member| member.ends_with(&suffix))
        })
        .collect();
    if !missing.is_empty() {
        return Err(ThermiteError::CommandFailed {
            cmd: "stage0 tarball verification".to_owned(),
            code: 0,
            stdout: String::new(),
            stderr: format!(
                "the stage0 tarball is missing toolchains for: {}\n\
                 The seed PPA build would fail on those architectures with\n\
                 'no cargo executable found at /bin/cargo'.\n\
                 The source_orig-stage0 rule's per-architecture downloads are\n\
                 silently broken when dpkg's exported DEB_* environment\n\
                 variables override dpkg-architecture's -a flag; thermite\n\
                 clears them while running the rule, so investigate the rule\n\
                 output above if this error appears.\n\
                 See the backport runbook, Appendix D.2.",
                missing.join(", ")
            ),
        });
    }
    Ok(())
}

/// Remove the `build/` artifacts that `debian/rules source_orig-stage0` leaves
/// in the tree — the official docs' "clean up any modified files, with the
/// exception of the newly created `stage0` directory, which should be kept".
///
/// The rule stages the downloaded dist tarballs in `stage0/` (which matches
/// the `orig-stage0` component tarball dpkg-source unpacks there, and must be
/// kept) and materialises rustbuild's cache layout under `build/`: a
/// `build/cache -> ../stage0` symlink and the extracted toolchain under
/// `build/<triple>/stage0/`. Nothing under `build/` is covered by the patch
/// series, so `dpkg-source -b` fails with "unrepresentable changes to source"
/// when they are left in place; the real build recreates them from the
/// `orig-stage0` tarball.
///
/// # Errors
///
/// Returns any I/O error raised while removing the directory.
pub fn clean_rule_artifacts(seed_repo: &Path) -> Result<()> {
    let build_dir = seed_repo.join("build");
    if build_dir.exists() {
        info!(
            "removing {} (source_orig-stage0 leftover)",
            build_dir.display()
        );
        std::fs::remove_dir_all(&build_dir)?;
        println!("  Removed source_orig-stage0 build/ leftovers.");
    }
    Ok(())
}

/// Whether a Git-tracked path is one of the temporary/backup files that
/// `dh_clean` deletes from the tree (mirrors the `find` predicate in
/// debhelper's dh_clean; VCS-directory pruning is unnecessary because only
/// tracked paths are considered).
fn is_dh_clean_temp_file(path: &str) -> bool {
    let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
    (name.starts_with('#') && name.ends_with('#') && name.len() >= 2)
        || name.ends_with('~')
        || name == "DEADJOE"
        || name.ends_with(".orig")
        || name.ends_with(".rej")
        || name.ends_with(".bak")
        || name == ".SUMS"
        || name == "TAGS"
        || (path.contains("/.deps/") && name.ends_with(".P"))
}

/// Restore Git-tracked files that the `source_orig-stage0` rule deleted.
///
/// The rule runs `debian/rules clean`, and `dh_clean` removes editor and
/// backup artifacts (`*.bak`, `*.orig`, `*.rej`, `*~`, ...) from the whole
/// tree — including upstream test fixtures such as LLVM's `*.ll.bak` files,
/// which the orig tarball contains and `dpkg-source -b` therefore expects in
/// the tree. Without this restore the seed source build aborts with
/// "unexpected upstream changes". Only tracked paths are restored, so
/// untracked junk stays deleted (its absence is what dpkg-source wants).
///
/// Returns the number of restored files.
///
/// # Errors
///
/// Returns any command or I/O error raised while listing tracked files or
/// copying.
pub async fn restore_dh_clean_deletions(repo_dir: &Path, seed_repo: &Path) -> Result<usize> {
    let tracked = run_command("git", &["ls-files", "-z"], repo_dir, &[]).await?;
    let mut restored = 0;
    for path in tracked.stdout.split('\0').filter(|p| !p.is_empty()) {
        if !is_dh_clean_temp_file(path) {
            continue;
        }
        let seed_path = seed_repo.join(path);
        if seed_path.exists() {
            continue;
        }
        let source = repo_dir.join(path);
        if let Some(parent) = seed_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&source, &seed_path)?;
        restored += 1;
    }
    if restored > 0 {
        println!(
            "  Restored {restored} file(s) deleted by dh_clean during \
             source_orig-stage0 (e.g. upstream *.bak test fixtures)."
        );
    }
    Ok(restored)
}

/// The next seed PPA name in the fallback sequence.
///
/// Tarball filenames come from the version string, so when Launchpad rejects
/// a seed upload because a same-named tarball already exists with different
/// contents (e.g. after a regenerated stage0 tarball), the upload continues
/// in the next PPA of the sequence: `rustc-X.Y-<release>-stage0` →
/// `...-stage0-2` → `...-stage0-3` → ... Returns `None` past `-stage0-9` or
/// for names outside the sequence.
pub fn next_seed_ppa_name(current: &str) -> Option<String> {
    if let Some(base) = current.strip_suffix("-stage0") {
        return Some(format!("{base}-stage0-2"));
    }
    let (base, n) = current.rsplit_once('-')?;
    let n: u32 = n.parse().ok()?;
    (n < 9).then(|| format!("{base}-{}", n + 1))
}

/// Find the newest entry in `dir` whose name starts with `prefix` and ends
/// with `suffix`.
fn find_newest(dir: &Path, suffix: &str, prefix: &str) -> Result<PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.starts_with(prefix) && name.ends_with(suffix)
        })
        .collect();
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
            cmd: "stage0 tarball generation".to_owned(),
            code: 0,
            stdout: String::new(),
            stderr: format!("no '{prefix}*{suffix}' tarball found in {}", dir.display()),
        })
}

/// Whether a `debian/control` line is the `dh-cargo` build-dependency that the
/// stage0 seed build comments out (runbook § D.3).
///
/// `line` must be the *uncommented* text of the line.
pub fn is_dh_cargo_line(line: &str) -> bool {
    line.trim_start().starts_with("dh-cargo")
}

/// Whether a `debian/control` line is a `cargo-<old> | cargo-<new>` /
/// `rustc-<old> | rustc-<new>` build-dependency carrying the
/// `<!pkg.rustc.dlstage0>` build profile restriction (runbook § D.3).
///
/// `line` must be the *uncommented* text of the line.
pub fn is_dlstage0_dep_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    (trimmed.starts_with("cargo-") || trimmed.starts_with("rustc-"))
        && trimmed.contains("<!pkg.rustc.dlstage0>")
}

/// Whether a `debian/control` line must be commented out for the stage0 seed
/// build (see runbook § D.3): the `dh-cargo` build-dependency and the
/// `cargo-<old> | cargo-<new>` / `rustc-<old> | rustc-<new>` build-dependency
/// lines carrying the `<!pkg.rustc.dlstage0>` build profile restriction.
///
/// `line` must be the *uncommented* text of the line.
pub fn is_stage0_control_line(line: &str) -> bool {
    is_dh_cargo_line(line) || is_dlstage0_dep_line(line)
}

/// Whether a `debian/rules` line must be commented out for the stage0 seed
/// build: the `$(error No suitable Rust toolchain found ...)` abort (see
/// runbook § D.4, first line).
pub fn is_stage0_rules_error_line(line: &str) -> bool {
    line.contains("$(error No suitable Rust toolchain found")
}

/// Whether a `debian/rules` line must be commented out for the stage0 seed
/// build: the `dh-cargo-vendored-sources` validation invocation (see runbook
/// § D.4, second line). May already be absent — the Gate C compatibility fix
/// removes it when `dh-cargo` is not available for the target release.
pub fn is_stage0_rules_vendor_line(line: &str) -> bool {
    line.trim_start().starts_with("CARGO_BIN=") && line.contains("dh-cargo-vendored-sources")
}

/// Comment out every line of `content` matching `predicate`.
///
/// Lines already starting with `#` are left untouched, so the operation is
/// idempotent. Returns the rewritten content and the number of lines changed.
fn comment_out_matching(content: &str, predicate: impl Fn(&str) -> bool) -> (String, usize) {
    let mut changed = 0;
    let lines: Vec<String> = content
        .lines()
        .map(|l| {
            if l.trim_start().starts_with('#') || !predicate(l) {
                l.to_owned()
            } else {
                changed += 1;
                format!("#{l}")
            }
        })
        .collect();
    (
        lines.join("\n") + if content.ends_with('\n') { "\n" } else { "" },
        changed,
    )
}

/// Uncomment every line of `content` whose text (after the `#`) matches
/// `predicate`. Returns the rewritten content and the number of lines changed.
#[cfg(test)]
fn uncomment_matching(content: &str, predicate: impl Fn(&str) -> bool) -> (String, usize) {
    let mut changed = 0;
    let lines: Vec<String> = content
        .lines()
        .map(|l| {
            let trimmed = l.trim_start();
            if !trimmed.starts_with('#') {
                return l.to_owned();
            }
            let uncommented = trimmed.trim_start_matches('#');
            if predicate(uncommented) {
                changed += 1;
                l.replacen('#', "", 1)
            } else {
                l.to_owned()
            }
        })
        .collect();
    (
        lines.join("\n") + if content.ends_with('\n') { "\n" } else { "" },
        changed,
    )
}

/// Rewrite a file in place with `f`, reporting the number of changed lines.
fn rewrite_file(path: &Path, f: impl Fn(&str) -> (String, usize)) -> Result<usize> {
    let content = std::fs::read_to_string(path)?;
    let (new_content, changed) = f(&content);
    std::fs::write(path, new_content)?;
    Ok(changed)
}

/// Verify that the seed edits in [`apply_seed_edits`] will have something to
/// match in `repo_dir` before any expensive seed preparation runs.
///
/// The seed tree is a byte-identical copy of `repo_dir`, so checking the real
/// tree up front fails fast — before the multi-gigabyte tree copy, the stage0
/// tarball download and the PPA upload — when the packaging no longer contains
/// the lines the seed build depends on:
///
/// - the `cargo-`/`rustc-` `<!pkg.rustc.dlstage0>` build-dependencies in
///   `debian/control` (§ D.3). Left in place, the seed build fails on the
///   Launchpad builder when it cannot resolve the bootstrapping compiler.
/// - the `$(error No suitable Rust toolchain found ...)` abort in
///   `debian/rules` (§ D.4). Left in place, `make` aborts at parse time on
///   the builder.
///
/// The `dh-cargo` build-dependency and the `dh-cargo-vendored-sources`
/// validation call are only *noted* when absent: the Gate C compatibility fix
/// legitimately removes them.
///
/// # Errors
///
/// Returns [`ThermiteError::CommandFailed`] when a required line is missing.
pub fn verify_seed_prerequisites(repo_dir: &Path) -> Result<()> {
    let control_path = repo_dir.join("debian/control");
    let control = std::fs::read_to_string(&control_path)?;
    if !control.lines().any(is_dlstage0_dep_line) {
        return Err(ThermiteError::CommandFailed {
            cmd: "stage0 seed preflight".to_owned(),
            code: 0,
            stdout: String::new(),
            stderr: format!(
                "no cargo-/rustc- build-dependency carrying <!pkg.rustc.dlstage0>\n\
                 found in {}\n\
                 The seed build would fail on the Launchpad builder with the\n\
                 bootstrapping compiler still required.\n\
                 See the backport runbook, Appendix D.3.",
                control_path.display()
            ),
        });
    }

    let rules_path = repo_dir.join("debian/rules");
    let rules = std::fs::read_to_string(&rules_path)?;
    if !rules.lines().any(is_stage0_rules_error_line) {
        return Err(ThermiteError::CommandFailed {
            cmd: "stage0 seed preflight".to_owned(),
            code: 0,
            stdout: String::new(),
            stderr: format!(
                "no '$(error No suitable Rust toolchain found ...)' abort found in\n\
                 {}\n\
                 The seed build would abort at make parse time on the Launchpad\n\
                 builder.\n\
                 See the backport runbook, Appendix D.4.",
                rules_path.display()
            ),
        });
    }

    if !control.lines().any(is_dh_cargo_line) {
        println!(
            "  Note: no dh-cargo build-dependency in debian/control \
             — already removed by the Gate C compatibility fix."
        );
    }
    if !rules.lines().any(is_stage0_rules_vendor_line) {
        println!(
            "  Note: no dh-cargo-vendored-sources call in debian/rules \
             — already removed by the Gate C compatibility fix."
        );
    }
    Ok(())
}

/// Apply the stage0 seed edits to `debian/control` and `debian/rules` inside
/// the seed tree (runbook § D.3 and § D.4).
///
/// Count of 0 for a file means the relevant lines were already absent (e.g.
/// the Gate C compatibility fix already removed `dh-cargo`); that is not an
/// error for the seed build.
///
/// # Errors
///
/// Returns any I/O error raised while reading or writing the files.
pub async fn apply_seed_edits(seed_repo: &Path) -> Result<()> {
    let control = seed_repo.join("debian/control");
    let changed = rewrite_file(&control, |c| {
        comment_out_matching(c, is_stage0_control_line)
    })?;
    println!("  debian/control: commented out {changed} stage0 build-dependency line(s).");

    let rules = seed_repo.join("debian/rules");
    let changed = rewrite_file(&rules, |c| {
        let (c, n1) = comment_out_matching(c, is_stage0_rules_error_line);
        let (c, n2) = comment_out_matching(&c, is_stage0_rules_vendor_line);
        (c, n1 + n2)
    })?;
    println!("  debian/rules: commented out {changed} bootstrap abort line(s).");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage0_version_inserts_marker_before_hyphen() {
        assert_eq!(
            stage0_version("1.92.0+dfsg~20.04-0ubuntu1~20.04.1").unwrap(),
            "1.92.0+dfsg~20.04~stage0-0ubuntu1~20.04.1"
        );
    }

    #[test]
    fn stage0_version_preserves_repack_and_revision() {
        assert_eq!(
            stage0_version("1.92.0+dfsg1~24.04.3-0ubuntu2~24.04.2").unwrap(),
            "1.92.0+dfsg1~24.04.3~stage0-0ubuntu2~24.04.2"
        );
    }

    #[test]
    fn stage0_version_is_idempotent() {
        let once = stage0_version("1.92.0+dfsg~20.04-0ubuntu1~20.04.1").unwrap();
        assert_eq!(stage0_version(&once).unwrap(), once);
    }

    #[test]
    fn stage0_version_supports_ppa_suffix() {
        assert_eq!(
            stage0_version("1.92.0+dfsg~20.04-0ubuntu1~20.04.1~ppa1").unwrap(),
            "1.92.0+dfsg~20.04~stage0-0ubuntu1~20.04.1~ppa1"
        );
    }

    #[test]
    fn stage0_version_rejects_garbage() {
        assert!(stage0_version("not-a-version").is_err());
    }

    #[test]
    fn upstream_component_strips_debian_revision() {
        assert_eq!(
            upstream_component("1.92.0+dfsg~20.04~stage0-0ubuntu1~20.04.1~ppa1"),
            "1.92.0+dfsg~20.04~stage0"
        );
        assert_eq!(upstream_component("1.85.0+dfsg-0ubuntu1"), "1.85.0+dfsg");
        // Defensive: a version without -0ubuntu is returned unchanged.
        assert_eq!(upstream_component("1.85.0+dfsg"), "1.85.0+dfsg");
    }

    #[test]
    fn control_predicate_matches_doc_lines() {
        assert!(is_stage0_control_line("dh-cargo (>= 28ubuntu1~),"));
        assert!(is_stage0_control_line(
            "cargo-1.91 | cargo-1.92 <!pkg.rustc.dlstage0>,"
        ));
        assert!(is_stage0_control_line(
            "rustc-1.91 | rustc-1.92 <!pkg.rustc.dlstage0>,"
        ));
        assert!(!is_stage0_control_line("dpkg-dev (>= 1.17.14),"));
        assert!(!is_stage0_control_line("python3:native,"));
        // The dlstage0 profile helpers must not be touched.
        assert!(!is_stage0_control_line("curl <pkg.rustc.dlstage0>,"));
        assert!(!is_stage0_control_line(
            "ca-certificates <pkg.rustc.dlstage0>,"
        ));
        // Non-stage0 rustc/cargo dependencies (e.g. libstd reverse deps) stay.
        assert!(!is_stage0_control_line("rustc:native (>= 1.75),"));
    }

    #[test]
    fn rules_predicates_match_doc_lines() {
        assert!(is_stage0_rules_error_line(
            "  $(error No suitable Rust toolchain found to bootstrap Rust $(RUST_VERSION))"
        ));
        assert!(is_stage0_rules_vendor_line(
            "CARGO_BIN=\"$(RUST_BOOTSTRAP_DIR)/bin/cargo\" CARGO_VENDOR_DIR=$(CURDIR)/vendor debian/dh-cargo-vendored-sources"
        ));
        assert!(!is_stage0_rules_error_line("$(error something else)"));
        assert!(!is_stage0_rules_vendor_line("CARGO_BIN=other"));
    }

    const PREFLIGHT_CONTROL: &str = "Source: rustc-1.92\n\
        Build-Depends: debhelper-compat (= 13),\n\
        dh-cargo (>= 28ubuntu1~),\n\
        cargo-1.91 | cargo-1.92 <!pkg.rustc.dlstage0>,\n\
        rustc-1.91 | rustc-1.92 <!pkg.rustc.dlstage0>,\n\
        dpkg-dev (>= 1.17.14),\n";

    const PREFLIGHT_RULES: &str = "RUST_VERSION := 1.92.0\n\
        CARGO_BIN=\"$(RUST_BOOTSTRAP_DIR)/bin/cargo\" CARGO_VENDOR_DIR=$(CURDIR)/vendor debian/dh-cargo-vendored-sources\n\
        ifneq ($(RUST_BOOTSTRAP_DIR),)\n\
        else\n\
          $(error No suitable Rust toolchain found to bootstrap Rust $(RUST_VERSION))\n\
        endif\n";

    fn seed_preflight_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "thermite-stage0-preflight-{name}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(dir.join("debian")).unwrap();
        dir
    }

    #[test]
    fn verify_seed_prerequisites_accepts_documented_lines() {
        let dir = seed_preflight_dir("ok");
        std::fs::write(dir.join("debian/control"), PREFLIGHT_CONTROL).unwrap();
        std::fs::write(dir.join("debian/rules"), PREFLIGHT_RULES).unwrap();
        assert!(verify_seed_prerequisites(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_seed_prerequisites_allows_gate_c_removals() {
        // dh-cargo and the vendored-sources call are legitimately absent after
        // the Gate C compatibility fix; only the required lines matter.
        let control = PREFLIGHT_CONTROL
            .lines()
            .filter(|l| !is_dh_cargo_line(l))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let rules = PREFLIGHT_RULES
            .lines()
            .filter(|l| !is_stage0_rules_vendor_line(l))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let dir = seed_preflight_dir("gate-c");
        std::fs::write(dir.join("debian/control"), control).unwrap();
        std::fs::write(dir.join("debian/rules"), rules).unwrap();
        assert!(verify_seed_prerequisites(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_seed_prerequisites_requires_dlstage0_build_deps() {
        let control = PREFLIGHT_CONTROL
            .lines()
            .filter(|l| !is_dlstage0_dep_line(l))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let dir = seed_preflight_dir("no-dlstage0");
        std::fs::write(dir.join("debian/control"), control).unwrap();
        std::fs::write(dir.join("debian/rules"), PREFLIGHT_RULES).unwrap();
        let err = verify_seed_prerequisites(&dir).unwrap_err();
        assert!(
            err.to_string().contains("dlstage0"),
            "error should name the missing dlstage0 build-dependencies: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_seed_prerequisites_requires_rules_error_line() {
        let rules = PREFLIGHT_RULES
            .lines()
            .filter(|l| !is_stage0_rules_error_line(l))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let dir = seed_preflight_dir("no-error-line");
        std::fs::write(dir.join("debian/control"), PREFLIGHT_CONTROL).unwrap();
        std::fs::write(dir.join("debian/rules"), rules).unwrap();
        let err = verify_seed_prerequisites(&dir).unwrap_err();
        assert!(
            err.to_string().contains("No suitable Rust toolchain"),
            "error should name the missing rules abort: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn comment_out_matching_is_idempotent_and_targeted() {
        let control = "Source: rustc-1.92\n\
                       Build-Depends: debhelper-compat (= 13),\n\
                       dh-cargo (>= 28ubuntu1~),\n\
                       cargo-1.91 | cargo-1.92 <!pkg.rustc.dlstage0>,\n\
                       rustc-1.91 | rustc-1.92 <!pkg.rustc.dlstage0>,\n\
                       dpkg-dev (>= 1.17.14),\n";
        let (once, n) = comment_out_matching(control, is_stage0_control_line);
        assert_eq!(n, 3, "dh-cargo + cargo + rustc lines");
        assert!(once.contains("#dh-cargo (>= 28ubuntu1~),"));
        assert!(once.contains("#cargo-1.91 | cargo-1.92 <!pkg.rustc.dlstage0>,"));
        assert!(once.contains("#rustc-1.91 | rustc-1.92 <!pkg.rustc.dlstage0>,"));
        assert!(once.contains("\ndpkg-dev (>= 1.17.14),"));

        let (twice, n2) = comment_out_matching(&once, is_stage0_control_line);
        assert_eq!((twice, n2), (once, 0), "second pass must be a no-op");
    }

    #[test]
    fn comment_uncomment_roundtrip() {
        let rules = "RUST_VERSION := 1.92.0\n\
        ifneq ($(RUST_BOOTSTRAP_DIR),)\n\
        else\n\
          $(error No suitable Rust toolchain found to bootstrap Rust $(RUST_VERSION))\n\
        endif\n\
        CARGO_BIN=\"$(RUST_BOOTSTRAP_DIR)/bin/cargo\" CARGO_VENDOR_DIR=$(CURDIR)/vendor debian/dh-cargo-vendored-sources\n\
        build:\n";
        let (commented, n) = comment_out_matching(rules, is_stage0_rules_error_line);
        assert_eq!(n, 1);
        let (commented, n) = comment_out_matching(&commented, is_stage0_rules_vendor_line);
        assert_eq!(n, 1);

        let (restored, n) = uncomment_matching(&commented, is_stage0_rules_vendor_line);
        assert_eq!(n, 1);
        let (restored, n) = uncomment_matching(&restored, is_stage0_rules_error_line);
        assert_eq!(n, 1);
        assert_eq!(restored, rules, "roundtrip must restore the original file");
    }

    #[test]
    fn comment_out_preserves_trailing_newline() {
        let (out, _) = comment_out_matching("a\nb\n", |_| true);
        assert_eq!(out, "#a\n#b\n");
        let (out, _) = comment_out_matching("a\nb", |_| true);
        assert_eq!(out, "#a\n#b");
    }

    #[tokio::test]
    async fn copy_tree_excludes_top_level_entries_and_preserves_nested_stage0() {
        use std::os::unix::fs::symlink;

        let tmp = std::env::temp_dir().join(format!(
            "thermite-stage0-copy-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        let src = tmp.join("src");
        let dst = tmp.join("dst/repo");
        for dir in ["src/stage0", "src/other", ".git", ".pc", "stage0", "build"] {
            std::fs::create_dir_all(src.join(dir)).unwrap();
        }
        std::fs::write(src.join("README"), "top").unwrap();
        std::fs::write(src.join("src/lib.rs"), "code").unwrap();
        std::fs::write(src.join("src/stage0/keep"), "nested").unwrap();
        std::fs::write(src.join("src/other/g"), "other").unwrap();
        std::fs::write(src.join(".git/HEAD"), "git").unwrap();
        std::fs::write(src.join("stage0/blob"), "binaries").unwrap();
        std::fs::write(src.join("build/artifact"), "rustbuild output").unwrap();
        symlink("README", src.join("link")).unwrap();

        // A stale destination must be replaced wholesale.
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("stale"), "old").unwrap();

        copy_tree(&src, &dst).await.unwrap();

        assert!(dst.join("README").exists());
        assert!(dst.join("src/lib.rs").exists());
        assert!(dst.join("src/other/g").exists());
        assert!(
            dst.join("src/stage0/keep").exists(),
            "a nested stage0 directory must survive the copy"
        );
        assert_eq!(
            std::fs::read_link(dst.join("link")).unwrap(),
            Path::new("README"),
            "symlinks must be preserved"
        );
        assert!(!dst.join(".git").exists());
        assert!(!dst.join(".pc").exists());
        assert!(!dst.join("stage0").exists());
        assert!(!dst.join("build").exists());
        assert!(
            !dst.join("stale").exists(),
            "stale destination content must be replaced"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn dpkg_arch_vars_cover_the_exported_set() {
        for machine in ["BUILD", "HOST", "TARGET"] {
            for var in [
                "ARCH",
                "ARCH_ABI",
                "ARCH_LIBC",
                "ARCH_OS",
                "ARCH_CPU",
                "ARCH_BITS",
                "ARCH_ENDIAN",
                "GNU_CPU",
                "GNU_SYSTEM",
                "GNU_TYPE",
                "MULTIARCH",
            ] {
                let name = format!("DEB_{machine}_{var}");
                assert!(
                    DPKG_ARCH_VARS.contains(&name.as_str()),
                    "DPKG_ARCH_VARS is missing {name}"
                );
            }
        }
    }

    #[tokio::test]
    async fn verify_stage0_tarball_arches_accepts_complete_tarball() {
        let tmp = std::env::temp_dir().join(format!(
            "thermite-stage0-verify-ok-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        let dir = tmp.join("2026-05-28");
        std::fs::create_dir_all(&dir).unwrap();
        for triple in STAGE0_RUST_TRIPLES {
            std::fs::write(dir.join(format!("rustc-1.96.0-{triple}.tar.xz")), b"x").unwrap();
        }
        let tarball = tmp.join("stage0.tar");
        run_command(
            "tar",
            &[
                "-cf",
                tarball.to_string_lossy().as_ref(),
                "-C",
                tmp.to_string_lossy().as_ref(),
                "2026-05-28",
            ],
            Path::new("."),
            &[],
        )
        .await
        .unwrap();

        verify_stage0_tarball_arches(&tarball).await.unwrap();

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn verify_stage0_tarball_arches_reports_missing_architectures() {
        let tmp = std::env::temp_dir().join(format!(
            "thermite-stage0-verify-bad-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        let dir = tmp.join("2026-05-28");
        std::fs::create_dir_all(&dir).unwrap();
        // Only amd64, like the broken tarball that reached the PPA.
        std::fs::write(
            dir.join("rustc-1.96.0-x86_64-unknown-linux-gnu.tar.xz"),
            b"x",
        )
        .unwrap();
        let tarball = tmp.join("stage0.tar");
        run_command(
            "tar",
            &[
                "-cf",
                tarball.to_string_lossy().as_ref(),
                "-C",
                tmp.to_string_lossy().as_ref(),
                "2026-05-28",
            ],
            Path::new("."),
            &[],
        )
        .await
        .unwrap();

        let err = verify_stage0_tarball_arches(&tarball)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("powerpc64le-unknown-linux-gnu")
                && err.contains("riscv64gc-unknown-linux-gnu"),
            "error must name the missing architectures: {err}"
        );
        assert!(
            !err.contains("x86_64-unknown-linux-gnu,"),
            "present architectures must not be listed: {err}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn link_or_copy_replaces_existing_destination_without_corrupting_source() {
        use std::os::unix::fs::MetadataExt;

        let tmp = std::env::temp_dir().join(format!(
            "thermite-stage0-link-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let src = tmp.join("rustc_1.97.orig.tar.xz");
        let dst = tmp.join("rustc_1.97~stage0.orig.tar.xz");
        std::fs::write(&src, b"tarball bytes").unwrap();

        // First run: fresh link.
        link_or_copy(&src, &dst).unwrap();
        assert_eq!(
            std::fs::metadata(&dst).unwrap().ino(),
            std::fs::metadata(&src).unwrap().ino(),
            "a fresh destination must be hard-linked"
        );

        // Re-run with the destination already present and hardlinked to the
        // source: the old implementation fell back to fs::copy, truncated the
        // shared inode, and left both files empty.
        link_or_copy(&src, &dst).unwrap();
        assert_eq!(
            std::fs::read(&src).unwrap(),
            b"tarball bytes",
            "the source tarball must survive a re-link"
        );
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            b"tarball bytes",
            "the destination must survive a re-link"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn next_seed_ppa_name_walks_the_fallback_sequence() {
        assert_eq!(
            next_seed_ppa_name("rustc-1.97-jammy-stage0").as_deref(),
            Some("rustc-1.97-jammy-stage0-2")
        );
        assert_eq!(
            next_seed_ppa_name("rustc-1.97-jammy-stage0-2").as_deref(),
            Some("rustc-1.97-jammy-stage0-3")
        );
        assert_eq!(next_seed_ppa_name("rustc-1.97-jammy-stage0-9"), None);
        assert_eq!(next_seed_ppa_name("rustc-1.97-jammy"), None);
    }

    #[test]
    fn is_dh_clean_temp_file_matches_debhelper_patterns() {
        assert!(is_dh_clean_temp_file(
            "src/llvm-project/llvm/test/CodeGen/SPIRV/llvm-intrinsics/constrained-comparison.ll.bak"
        ));
        assert!(is_dh_clean_temp_file("vendor/libc-0.2/Cargo.toml.orig"));
        assert!(is_dh_clean_temp_file("foo.rej"));
        assert!(is_dh_clean_temp_file("foo.c~"));
        assert!(is_dh_clean_temp_file(".config.swp~"));
        assert!(is_dh_clean_temp_file("#notes#"));
        assert!(is_dh_clean_temp_file("DEADJOE"));
        assert!(is_dh_clean_temp_file("TAGS"));
        assert!(is_dh_clean_temp_file(".SUMS"));
        assert!(is_dh_clean_temp_file("vendor/x/.deps/foo.P"));
        assert!(!is_dh_clean_temp_file("src/main.rs"));
        assert!(!is_dh_clean_temp_file("vendor/libc/build.rs"));
        assert!(!is_dh_clean_temp_file("#just-a-hash-start"));
        assert!(!is_dh_clean_temp_file("+3"));
    }

    /// Only git-tracked deletions are restored: untracked backup junk stays
    /// deleted, which is what dpkg-source expects. Uses real git, skipped
    /// when git is not installed.
    #[tokio::test]
    async fn restore_dh_clean_deletions_restores_tracked_only() {
        if crate::shell::which("git").is_err() {
            return;
        }
        let tmp = std::env::temp_dir().join(format!(
            "thermite-stage0-restore-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        let repo = tmp.join("repo");
        let seed = tmp.join("seed");
        std::fs::create_dir_all(repo.join("src/llvm-project")).unwrap();
        std::fs::create_dir_all(&seed).unwrap();
        std::fs::write(repo.join("src/llvm-project/test.ll.bak"), "fixture").unwrap();
        std::fs::write(repo.join("src/llvm-project/junk.bak"), "untracked").unwrap();

        crate::shell::run_command("git", &["init", "-q"], &repo, &[])
            .await
            .unwrap();
        crate::shell::run_command("git", &["add", "src/llvm-project/test.ll.bak"], &repo, &[])
            .await
            .unwrap();

        let restored = restore_dh_clean_deletions(&repo, &seed).await.unwrap();

        assert_eq!(restored, 1, "only the tracked fixture must be restored");
        assert_eq!(
            std::fs::read_to_string(seed.join("src/llvm-project/test.ll.bak")).unwrap(),
            "fixture"
        );
        assert!(
            !seed.join("src/llvm-project/junk.bak").exists(),
            "untracked junk must not be restored"
        );

        // A second pass is a no-op.
        let restored = restore_dh_clean_deletions(&repo, &seed).await.unwrap();
        assert_eq!(restored, 0, "the restore must be idempotent");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clean_rule_artifacts_removes_build_and_keeps_stage0() {
        let tmp = std::env::temp_dir().join(format!(
            "thermite-stage0-clean-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(tmp.join("build/x86_64-unknown-linux-gnu/stage0/bin")).unwrap();
        std::fs::create_dir_all(tmp.join("stage0/2026-05-28")).unwrap();
        std::os::unix::fs::symlink("../stage0", tmp.join("build/cache")).unwrap();
        std::fs::write(
            tmp.join("build/x86_64-unknown-linux-gnu/stage0/bin/cargo"),
            "bin",
        )
        .unwrap();
        std::fs::write(tmp.join("stage0/2026-05-28/rustc.tar.xz"), "cached").unwrap();

        clean_rule_artifacts(&tmp).unwrap();

        assert!(
            !tmp.join("build").exists(),
            "the rustbuild cache layout must be removed"
        );
        assert!(
            tmp.join("stage0/2026-05-28/rustc.tar.xz").exists(),
            "the stage0 staging directory must be kept"
        );

        // A second pass (no build/ left) must be a no-op.
        clean_rule_artifacts(&tmp).unwrap();

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
