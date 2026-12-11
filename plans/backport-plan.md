# Implementation Plan: `thermite backport`

## Overview

The `thermite backport` command automates the Ubuntu Rust toolchain backporting workflow
described in the official Ubuntu docs at
https://documentation.ubuntu.com/project/maintainers/niche-package-maintenance/rustc/backport-rust/.
A structured, AI-generated formalisation of those docs lives in
`thermite/docs/rust-backporting-runbook.md`; it is kept in sync with the official docs and
is subordinate to them.

It adapts an existing versioned `rustc-<X.Y>` Ubuntu source package for an older Ubuntu
release, starting from the package branch for the source release in the Foundations
Launchpad Git repository:
https://code.launchpad.net/~canonical-foundations/ubuntu/+source/rustc/+git/rustc

Like `thermite update`, the command is long-running and interactive. Fully automatable
phases run end-to-end; phases requiring human judgment pause with guided prompts.

The key complexity in backporting is that an older Ubuntu release may have older versions
of build dependencies (LLVM, libgit2, cmake, pkgconf, dh-cargo, etc.), requiring manual
fixes during Phase 8.  thermite cannot automate these since they are situation-specific,
but it documents the common fixes inline and links to the reference documentation.

---

## Reference Documentation

- **Backport workflow (official docs, primary):** https://documentation.ubuntu.com/project/maintainers/niche-package-maintenance/rustc/backport-rust/
- **Backport runbook** (AI-generated formalisation, subordinate to the official docs): `thermite/docs/rust-backporting-runbook.md`
- Rust version strings: https://documentation.ubuntu.com/project/maintainers/niche-package-maintenance/rustc/rust-version-strings/

When the runbook and the official docs disagree, follow the official docs; the runbook
should be corrected to match.

---

## CLI Interface

**Command:** `thermite backport`

### Required Parameters

| Long flag           | Short | Type   | Description                                            |
|---------------------|-------|--------|--------------------------------------------------------|
| `--rust-version`    | `-u`  | String | Rust version to backport, in `X.Y.Z` format            |
| `--source-release`  | `-s`  | String | Ubuntu release to backport FROM (e.g. `noble`)         |
| `--release`         | `-r`  | String | Ubuntu release to backport TO (e.g. `jammy`)           |
| `--lpuser`          | `-l`  | String | Launchpad username (also used as personal remote name) |

### Optional Parameters

| Long flag          | Short | Type   | Default        | Description                                     |
|--------------------|-------|--------|----------------|-------------------------------------------------|
| `--lp-bug-number`  | `-b`  | String | (none)         | LP bug ID; omit for proactive backports          |
| `--git-remote`     | `-g`  | String | `foundations`  | Local Git remote for the Foundations rustc repo  |
| `--repo-dir`       | `-d`  | Path   | current dir    | Root of the Debian source package               |

---

## Validated Parameter Type: `BackportParams`

Defined in `src/types/params.rs`.

Fields:
- `rust_version: RustVersion` — parsed from `--rust-version`
- `source_release: UbuntuRelease` — parsed from `--source-release`
- `release: UbuntuRelease` — parsed from `--release`
- `lpuser: String` — must be non-empty
- `git_remote: String` — defaults to `"foundations"`
- `lp_bug_number: Option<String>` — when `Some`, must be digits-only

Validation errors:
- `InvalidLpUser` if `lpuser` is empty
- `InvalidLpBugNumber` if `lp_bug_number` is `Some` but not digits-only
- `InvalidBackportReleases` if `source_release == release`
- `InvalidRustVersion` / `UnknownRelease` from the inner type parsers

---

## New Helpers Added to Existing Steps

### `src/types/ubuntu.rs` — `UbuntuRelease::series_number()`

Returns the numeric series identifier for the release (e.g. `"jammy"` → `"22.04"`).
Used by `compute_backport_version()`.  The mapping is stored as a `&[(&str, &str)]`
constant alongside the existing release list.

### `src/steps/changelog.rs`

Three new functions:

**`read_current_version(changelog_path) -> Result<String>`**
Reads the version string from the first line of `debian/changelog`.
Format: `<pkg> (<version>) <dist>; urgency=<level>` — extracts the text between `(` and `)`.

**`compute_backport_version(current_version, target_series) -> String`**
Pure function. Algorithm:
1. Split `current_version` on the first `-` to get `(upstream, debian_rev)`.
2. Strip any trailing `~XX.YY[.Z…]` suffix from `upstream`, append `~<target_series>`.
3. Strip any trailing `~XX.YY[.Z…]` suffix from `debian_rev`, append `~<target_series>.1`.

Examples from the docs:
- `"1.93.0+dfsg-0ubuntu1"` + `"24.04"` → `"1.93.0+dfsg~24.04-0ubuntu1~24.04.1"`
- `"1.89.0+dfsg2~24.04.1-0ubuntu3~24.04.2"` + `"22.04"` → `"1.89.0+dfsg2~22.04-0ubuntu3~22.04.1"`

The suffix detection (`is_series_like`) only matches strings that consist entirely of
ASCII digits and dots, and start and end with a digit — so pre-release markers like
`~exp` are not stripped.

**`update_backport_changelog_entry(changelog_path, release, lp_bug) -> Result<()>`**
Edits the first entry of `debian/changelog` in-place:
- Replaces the distribution token in the first line with `release`.
- Replaces the first bullet with `"* Backport to <release> (LP: #N)"` (LP part omitted
  when `lp_bug` is `None`).

### `src/steps/build.rs` — `disable_self_build_test(repo_dir) -> Result<()>`

Removes the three-line self-build block from `debian/tests/control`:
```
Test-Command: ./debian/rules build RUST_TEST_SELFBUILD=1
Depends: @, @builddeps@
Restrictions: rw-build-tree, allow-stderr
```
The function is a no-op if the file does not exist or the block is already absent.
After removal, any leading blank lines left at the top of the file are stripped.

### `src/steps/ppa.rs` — `get_staging_ppa_test_urls(pkg_name, release) -> Result<Vec<String>>`

Runs:
```
ppa tests ppa:rust-toolchain/staging -p <pkg_name> --release <release> --show-url
```
Returns the list of `http…` lines from stdout.

`add_ppa_changelog_entry(repo_dir, version_str, release, upload_number)` strips any
existing `~ppaN` suffix from `version_str` before appending `~ppa<upload_number>`, so
re-uploads never stack suffixes.

`create_ppa(name, ppa_dependencies, pocket)` creates the PPA with its Launchpad
configuration applied at creation time: `--pocket <pocket>` sets the main-archive
dependency (e.g. `security` for backports) and `--ppa-dependencies ppa:A,ppa:B` sets
the explicit PPA dependencies (e.g. the staging PPA and the stage0 seed PPA). All
processors (including riscv64) are the `ppa create` default.

`add_ppa_dependencies(ppa_ref, dependencies)` adds PPA dependencies to an existing
PPA via `ppa set --ppa-dependencies`. `ppa-dev-tools` adds dependencies without a
duplicate check and Launchpad rejects one that is already present, so callers treat
a failure as "already configured" and fall back to a manual prompt.

`next_ppa_upload_number(base_version, existing_versions, local_max) -> u32` — the next
free `~ppaN` for `base_version`: the highest number among the PPA's uploads of the same
base version (any publication status) and `local_max` (uploads from earlier in this run
that Launchpad may not have indexed yet), plus one; `1` when none exist.

`base_version_already_in_ppa(base_version, existing_versions) -> bool` — whether the
unsuffixed version is already in the PPA (the `~ppaN` upload then sorts below it).

---

## Workflow Phases

### Phase 0 — Preflight Checks (Automated)

- Check required tools on PATH: `git`, `dch`, `uscan`, `quilt`, `dpkg-buildpackage`,
  `lintian`, `sbuild`, `cargo`, `rustup`, `dput`, `ppa`.
- `git::verify_debian_package_root()` — check `debian/changelog` and `debian/watch` exist.
- Print parameter summary and ask for confirmation.

### Phase 1 — Create a Bug Report (Interactive)

- If `lp_bug_number` was provided: acknowledge it and note how to file one if needed.
- If not provided: explain this is a proactive backport; note that all backports go to the
  staging PPA regardless.
- `prompt_continue`.

### Phase 2 — Set Up Git Branch (Automated)

- `git fetch --all`
- `git checkout <source_release>-<X.Y>` (e.g. `noble-1.85`)
- `git checkout -b <release>-<X.Y>` (e.g. `jammy-1.85`)

The branch is pushed to the remote only in Phase 14, once the package has passed the
staging PPA autopkgtests.

### Phase 3 — Update Changelog (Automated)

- `changelog::read_current_version()` — reads the current version from `debian/changelog`.
- `changelog::compute_backport_version()` — derives the backport version.
- Print both and ask the user to confirm the computed version.
- `changelog::run_dch(repo_dir, new_version)` — creates the new entry headlessly.
- `changelog::update_backport_changelog_entry()` — sets distribution and bullet.
- Print the first 6 lines of the updated changelog for review.

### Phase 4 — Compatibility Checks (Interactive)

- `compat::run_all_checks(repo_dir, release)` — for each of LLVM, libgit2, dh-cargo,
  pkgconf, cmake, and debhelper-compat, determine how the source package satisfies the
  requirement and report one outcome with its evidence:
  - satisfied from the archive (required package/version published, via the Launchpad API
    (`lpcli` library) and `dpkg --compare-versions`);
  - satisfied by the packaging — a common backporting fix already applied (vendored
    LLVM via `src/llvm-project` + `Files-Excluded` + bootstrap config, vendored libgit2
    via `vendor/libgit2-sys-*/libgit2` + removed Build-Depends + preserved
    `vendored-libgit2` feature, disabled dh-cargo, pkg-config fallback with the
    `PKG_CONFIG` export, a satisfying cmake-mozilla alternative);
  - needs attention — a demonstrated problem, with the remaining edit named (including
    half-applied fixes, e.g. dh-cargo removed from Build-Depends but still invoked in
    `debian/rules`, or a vendored source still listed in `Files-Excluded`);
  - could not infer automatically — evidence missing or contradictory; both sides are
    reported so the maintainer can investigate.
- dh-cargo quick-fix — when the dh-cargo check needs attention, thermite probes whether
  the foundations "Disable dh-cargo" commit (`48d9838…`, from `foundations/jammy-1.92`,
  local after Phase 2's `git fetch --all`) applies without conflicts, using an in-memory
  `git merge-tree --write-tree` simulation:
  - applies cleanly → the Continue/Abort menu gains a third option; selecting it
    cherry-picks the commit and re-runs the whole phase (checks are re-evaluated, with
    Launchpad results served from cache);
  - conflicts / commit missing / probe error → no option is offered; the cause is
    appended to the dh-cargo check's evidence lines;
  - cherry-pick failure at pick time → `git cherry-pick --abort` restores the tree, an
    error box names the failure, and the menu is re-presented.
- Checks satisfied by the packaging skip the archive lookup; the summary counts each
  check once (`N/M checks satisfied (A from the archive, B already handled by the
  packaging); ...`).
- The outcome (especially LLVM or libgit2 vendoring, which change `Files-Excluded` in
  `debian/copyright`) determines the tarball decisions in Phases 5 and 6; when attention
  is needed for a fix touching `Files-Excluded`, the report reminds that the orig
  tarball must be regenerated.

### Phase 5 — Provide Orig Tarball (Interactive)

Decision gate offering Reuse / Download / Regenerate / Abort:

- **Reuse** — no `Files-Excluded` change and the tarball already exists in the parent
  directory as `rustc-<X.Y>_<X.Y.Z>+dfsg~<series>.orig.tar.xz`.
- **Download** — attempt an automated fetch (`tarball_fetch::fetch_backport_tarball`):
  1. the rust-toolchain staging PPA on Launchpad, whose published source files already
     carry the `~<series>` suffix of a previous backport upload;
  2. the primary Ubuntu archive, reusing the orig tarball published for the same upstream
     version (candidate filenames resolved via Launchpad publication queries for `rustc-<X.Y>`).
  Both are served by Launchpad `+files` URLs and downloaded with `wget` (or `curl`).
  When no candidate has the file, fall back to a manual-placement prompt.
- **Regenerate** — required when `Files-Excluded` changed in Phase 4:
  `uscan::run_uscan(repo_dir, rust_ver, "~<series>", log)` (20–60 minutes) lands the
  tarball directly as `rustc-<X.Y>_<X.Y.Z>+dfsg~<series>.orig.tar.xz`.
- **Abort**.

### Phase 6 — Provide Orig-Vendor Tarball (Interactive)

Same decision gate for `rustc-<X.Y>_<X.Y.Z>+dfsg~<series>.orig-vendor.tar.xz`:

- **Reuse** — the vendor tarball already exists locally.
- **Download** — same automated fetch (staging PPA, then Ubuntu archive) with a
  manual-placement fallback.
- **Regenerate** — delete any stale series-suffixed vendor tarballs, install the matching
  toolchain via `vendor::rustup_install_toolchain(rust_ver)`, then
  `vendor::generate_vendor_tarball()` running `debian/rules vendor-tarball` with
  `RUST_BOOTSTRAP_DIR`.
- **Abort**.

### Phase 7 — Disable Autopkgtest Self-Build Test (Automated)

- `build::disable_self_build_test(repo_dir)` — removes the three-line block from
  `debian/tests/control`.
- Check `git status --porcelain debian/tests/control`: if modified, commit with message
  `"Disable autopkgtest self-build test for backport"`.

Rationale: the self-build test is resource-intensive and likely to time out on the
autopkgtest infrastructure, especially for backports that vendor LLVM.

### Phase 7.5 — Stage0 Bootstrap Seed Build (Interactive, only with `--stage0`)

Run only when the `--stage0` flag is set: the target release has no packaged
`rustc-(N-1)` at all, so the bootstrapping chain has no starting point. Implements
the two-build procedure from the backport runbook Appendix D ("Using an upstream
stage0 bootstrap toolchain"). All seed edits happen in a throwaway copy of the
source tree (`<parent>/rustc-<X.Y>-stage0-seed/`); the branch is never touched.

Decision gate: prepare-and-upload / skip (resume with an existing seed PPA) / abort.
The skip path verifies `launchpad::ppa_exists()` for the seed PPA and warns (with a
continue-anyway prompt) when it does not exist — Build 2 would otherwise be pointed
at a nonexistent bootstrap source.

0. `stage0::verify_seed_prerequisites(repo_dir)` — fail fast, before any
   expensive work, when `debian/control` no longer carries the
   `<!pkg.rustc.dlstage0>` build-dependencies or `debian/rules` no longer has
   the `$(error No suitable Rust toolchain found ...)` abort: the seed build
   would fail on the Launchpad builder. Absence of the `dh-cargo`
   build-dependency or the `dh-cargo-vendored-sources` call is only noted
   (the Gate C fix may already have removed them).
1. Copy the prepared working tree with `stage0::copy_tree()` (excludes `.git`,
   `.pc`, leftover `stage0/` and `build/`).
2. Derive the seed `~ppaN` upload number automatically from
   `launchpad::ppa_source_versions()` (any publication status) via
   `ppa::next_ppa_upload_number()` — a manual `prompt_input` number is only
   requested when Launchpad cannot be queried — and rewrite the seed tree's
   top changelog entry to the `~stage0` version via
   `changelog::set_changelog_version()`:
   `<X.Y.Z>+dfsg~<series>[.<bp_repack>]~stage0-0ubuntu<N>~<series>.<bp_rev>~ppa<K>`
   (derived with `stage0::stage0_version()`, which inserts `~stage0` via
   `RustcPackageVersion::set_stage0`).
3. `stage0::place_base_tarballs()` — hard-link (or copy) the ordinary orig and
   orig-vendor tarballs into the seed parent under the stage0 upstream-version
   filenames; contents are identical, only the names change.
4. `vendor::rustup_install_toolchain(rust_ver)` — the stage0 rule uses the local
   toolchain's `rustfmt`/`cargo`, which must match the packaged version.
5. `stage0::generate_stage0_tarball()` — run
   `RUST_BOOTSTRAP_DIR=<toolchain> debian/rules source_orig-stage0` in the
   seed tree (downloads pre-built compilers for all supported architectures,
   slow), with every exported `DEB_*` variable set empty: dpkg's
   `architecture.mk` exports them and dpkg-architecture gives the environment
   precedence over `-a`, which otherwise silently reduces the per-architecture
   downloads to the build architecture only (x86_64-only tarball → "no cargo
   executable found at /bin/cargo" on every other Launchpad builder). The
   rule output is then verified with `verify_stage0_tarball_arches()` to
   contain a toolchain for all 7 architectures before anything is uploaded,
   and the tarball is renamed from `rustc_<upstream>.orig-stage0.tar.xz` to
   `rustc-<X.Y>_<upstream~stage0>.orig-stage0.tar.xz`.
6. `stage0::clean_rule_artifacts()` — remove the rule's `build/` leftovers
   (rustbuild's `build/cache -> ../stage0` symlink and the extracted toolchain
   under `build/<triple>/stage0/`), keeping the `stage0/` directory that
   matches the `orig-stage0` component tarball. This is the official docs'
   "clean up any modified files, with the exception of the stage0 directory"
   step; leaving `build/` in place makes `dpkg-source -b` fail with
   "unrepresentable changes to source". The rule's `make clean` also lets
   `dh_clean` delete editor/backup files (`*.bak`, `*.orig`, ...) that
   upstream ships and the orig tarball contains; `restore_dh_clean_deletions()`
   copies the git-tracked ones back from the prepared tree (untracked junk
   stays deleted), or `dpkg-source -b` aborts with "unexpected upstream
   changes".
7. `stage0::apply_seed_edits()` — comment out in the seed tree only:
   - `debian/control`: the `dh-cargo` build-dependency and the
     `cargo-<X.Y_old> | cargo-<X.Y>` / `rustc-<X.Y_old> | rustc-<X.Y>`
     `<!pkg.rustc.dlstage0>` build-dependencies (§ D.3);
   - `debian/rules`: the `$(error No suitable Rust toolchain found ...)` abort and
     the `dh-cargo-vendored-sources` validation call (§ D.4).
   Zero matches are not an error (the Gate C fix may already have removed them).
   The architecture-restricted variant of § D.3 is not automated.
8. `quilt_pop_all` + `clean_build_artifacts` + `run_dpkg_buildpackage_source` in
   the seed tree; locate the seed `.changes` with `find_changes_file_for()`.
9. Ensure the seed PPA `rustc-<X.Y>-<release>-stage0` exists
   (`launchpad::ppa_exists()`; created on demand via `ppa::create_ppa` with the
   `security` pocket, so the pocket is set before the first upload) and upload
   (`ppa::dput_to_ppa`); both honour `--dry-run`. A failed `ppa create` does
   not abort — the upload is the real gate. dput exiting zero only means the
   files reached the upload queue: Launchpad accepts or rejects the upload
   asynchronously (a rejected upload never publishes and is reported by email
   only), so `wait_for_ppa_publication()` polls `launchpad::ppa_source_versions()`
   for the uploaded version until it appears or the timeout (10 minutes)
   elapses; a timeout is treated as a rejection. On a rejection — a common
   cause is a same-named tarball already existing with different contents,
   because tarball filenames come from the version string, so a regenerated
   stage0 tarball can never re-enter the PPA that received the previous
   contents — thermite offers the next seed PPA in the fallback sequence
   (`rustc-<X.Y>-<release>-stage0-2`, `-stage0-3`, ... via
   `stage0::next_seed_ppa_name()`), creates it with the same configuration and
   re-uploads there; every downstream phase uses whichever seed PPA the upload
   actually landed in.
10. Info-box: the stage0 tarball is large (slow upload/build); the user must
    confirm on Launchpad that BOTH `rustc-<X.Y>` and `cargo-<X.Y>` are published
    for the release on every architecture before continuing.

Downstream effects of `--stage0`:

- Phase 8 passes the seed PPA to sbuild as an additional `--extra-repository`.
- Phase 11 sets the seed PPA as an explicit PPA dependency of the personal PPA
  (at creation time via `ppa create --ppa-dependencies`, or via `ppa set` when
  the personal PPA already exists — it provides the bootstrap compiler).
- Phase 12 requires explicit confirmation of the staging handoff: the staging PPA
  rebuilds the source and must resolve a bootstrap compiler another way. The
  seed source package must never be uploaded to staging or the Archive.

### Phase 8 — Local Build and Bug Fixing (Interactive)

`prompt_select` chooses how the build is validated:

1. **Local sbuild build (default).** Loop:
   1. `build::quilt_pop_all(repo_dir)` then `build::clean_build_artifacts(parent_dir, repo_dir)`
   2. `build::run_sbuild(repo_dir, release, extra_args)` with one `--extra-repository` per
      bootstrap source — `ppa:rust-toolchain/staging`, plus the stage0 seed PPA when the
      run used `--stage0` (see Phase 7.5) — so the bootstrap compiler resolves:
      - `SbuildResult::Success` → break
      - `SbuildResult::Failure` → print info-box with build log path and common fix guidance;
        `prompt_continue`; loop.
2. **Personal PPA build.** `ensure_personal_ppa()` then a loop over
   `upload_to_personal_ppa()` and the build-status confirmation: the changelog
   gets a temporary `~ppaN` suffix (computed from every version ever uploaded
   to the PPA plus earlier uploads in this run), the source package is built
   with `dpkg-buildpackage -S`, and the `.changes` file is `dput` to
   `ppa:<lpuser>/<ppa-name>`. Source-build/upload failures offer "fix and
   re-upload" (auto-bumped `~ppaN`), "skip despite failure", or abort; a
   failed Launchpad build at the confirmation prompt loops back into a
   re-upload the same way. The changelog is restored byte-for-byte after
   every attempt, so nothing PPA-specific is committed.
3. **Skip** — the package was already built locally.

The sbuild failure info-box lists the most common backporting issues (LLVM, libgit2,
dh-cargo, pkgconf, cmake, OpenSSL) with brief fix instructions and a link to the full
backporting guide.

### Phase 9 — Build Source Package (Interactive)

- Expected `.dsc` path is deterministic: `<parent>/rustc-<X.Y>_<version>.dsc`.
- `prompt_select`: build now (`build::quilt_pop_all`, `clean_build_artifacts`,
  `build::run_dpkg_buildpackage_source`) or skip when the `.dsc` already exists.
- Skipping without a `.dsc` is only safe when Phase 10 will also be skipped.

### Phase 10 — Lintian Checks (Interactive)

- Skippable. Otherwise `lintian::run_lintian(repo_dir, ["-i", "--tag-display-limit", "0"], log)`
  writes `lintian-<X.Y>-<release>.log` and reports error/warning counts.
- Print info-box with the expected (ignorable) tags for rustc backports; all other issues
  must be fixed or overridden in `debian/source/lintian-overrides{,.in}`.

### Phase 11 — PPA Build (Interactive)

- When Phase 8 already built in the personal PPA, `prompt_select` offers
  "Skip — already built in the personal PPA (Phase 8)" (default) or "Re-upload"
  (`~ppaN` bumped automatically).
- `ensure_personal_ppa()` — checks `launchpad::ppa_exists()`; when missing, prints
  the configuration summary and creates the PPA via `ppa::create_ppa()` with the
  `security` pocket and the staging PPA + stage0 seed PPA as PPA dependencies
  (all processors are the `ppa create` default), gated by `confirm_sink`; when
  the PPA already exists, `ensure_stage0_dependency()` adds the seed dependency
  via `ppa::add_ppa_dependencies()` (treating "already present" as configured,
  falling back to a manual prompt on any other failure) and prints a reminder
  to verify the Ubuntu dependencies ('Security') and processors on the PPA
  page — thermite does not inspect or change an existing PPA's pocket. A pause
  before the first upload lets the user verify the Launchpad configuration.
- `upload_to_personal_ppa()` — strips any existing `~ppaN`, computes the next free
  `~ppaN` from `launchpad::ppa_source_versions()` (any publication status) plus the
  numbers used earlier in this run, adds the temporary changelog entry
  (`ppa::add_ppa_changelog_entry`), cleans artifacts, builds the source package
  (`build::run_dpkg_buildpackage_source`), locates the `.changes` file via
  `find_changes_file_for(parent_dir, "<pkg>_<version>~ppa<N>")`, and uploads with
  `ppa::dput_to_ppa("<lpuser>/<ppa_name>", changes)` (honours `--dry-run` via
  `confirm_sink`) — then verifies the upload's publication on Launchpad
  (`wait_for_ppa_publication()`), because dput exits zero on asynchronous
  rejections and the rejection arrives by email only. The changelog is restored
  byte-for-byte afterwards — PPA-specific changes are never committed.

### Phase 12 — Staging PPA Upload (Interactive)

- When the run used `--stage0` (Phase 7.5), first confirm the staging handoff: the
  staging PPA must be able to resolve a bootstrap compiler for this release on its
  own (e.g. a staging PPA dependency on the seed PPA). The `~stage0` seed source
  package must never be uploaded to staging.
- Print info-box explaining what the changelog description should contain (list of
  backporting changes made).
- `prompt_continue` then `run_interactive_command("dch", ["-r", "--no-auto-nmu"])` — open
  the user's configured editor with `dch -r` to finalize the changelog entry.
- Clean artifacts, then `build::run_dpkg_buildpackage_source(repo_dir)`.
- Re-read the version from `debian/changelog` (the user may have edited it in the
  `dch -r` editor) and `find_changes_file_for(parent_dir, "<pkg>_<changelog_version>")`
  → `ppa::dput_to_ppa("rust-toolchain/staging", changes)` (honours `--dry-run` via
  `confirm_sink`).
- Print staging PPA build-monitoring URL and confirm the build completed on all
  architectures before continuing.

### Phase 13 — Autopkgtests (Interactive)

- `ppa::get_staging_ppa_test_urls(pkg_name, release)` — runs
  `ppa tests ppa:rust-toolchain/staging -p rustc-<X.Y> --release <release> --show-url`.
- Print all URLs (or a manual fallback message if none returned).
- Confirm all autopkgtests passed (the self-build test was disabled in Phase 7).

### Phase 14 — Push Branch to Foundations Repository (Interactive)

- `git::push_branch(repo_dir, git_remote, target_branch)` (honours `--dry-run`) — the
  branch is pushed only after the staging build and autopkgtests pass, becoming the
  authoritative record of the backport.

### Phase 15 — Archive Upload (Optional, Interactive)

- Print info-box explaining that archive upload is only needed if the backport is
  specifically required in the Archive (the staging PPA is sufficient for bootstrapping).
- List what to include in the Security team request: bug link, staging PPA link,
  package name and version.
- Print link to the Security Proposed PPA for monitoring.
- `prompt_select` to finish.

---

## What is NOT Automated

The "Common Backporting Changes" (LLVM vendoring, libgit2 vendoring, pkgconf → pkg-config,
cmake-mozilla, dh-cargo removal, debhelper-compat downgrade, RISC-V `zicsr`/`zmmul`
patches, stage0 bootstrap) are situation-specific and require human judgment.

Phase 8 references the documentation and lists common issues, but does not apply these
changes automatically.  This is the same philosophy as `update`'s Phase 9 (Remove
Vendored C Libraries), which guides but does not automate.

---

## Testing

All new pure functions are unit-tested:

- `UbuntuRelease::series_number()` — verified for focal, jammy, noble, questing.
- `compute_backport_version()` — verified against the two doc examples and an
  already-versioned source → older-release case.
- `strip_series_suffix()` and `is_series_like()` — individual unit tests.
- `disable_self_build_test()` — two cases: block present (removed), block absent (no-op).
- `tarball_fetch::expected_backport_tarball_name()` — both tarball kinds.
- `tarball_fetch::launchpad_files_url()` — `+` percent-encoding, `~` preserved.
- `tarball_fetch::upstream_versions_from()` — matching, series-suffixed,
  and malformed publication versions.
- `BackportParams::new()` — invalid lpuser, invalid bug number, same source/target release.
- `find_changes_file()` in `backport.rs` — newest-file selection.
