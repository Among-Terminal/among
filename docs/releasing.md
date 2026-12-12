# Release guide

RC and stable tags produce GitHub Release drafts. Only the owner publishes a
reviewed draft. The Snap build uses the Store to install its prerequisites.
There is no scheduled build, Store upload, channel change or Store credential.

## 1. Establish ownership and protections

The source repository is `Among-Terminal/among`; distribute the original code
with the applicable third-party attribution retained. Enable immutable releases
before the first publication (repository settings, "Releases", or
`gh api --method PUT repos/Among-Terminal/among/immutable-releases`); it applies
only to releases published afterwards.

Protect `main`: require pull requests, review and the Checks job; disallow force
push/deletion. Restrict creation/update/deletion of `v*` tags to authorized release
maintainers. Use a protected release environment for any publication credentials.

## 2. Prepare the artifacts

Use the original `data/com.github.among-terminal.svg`, accurate screenshots and the
approved silent README promo or [feature demonstrations](https://among-terminal.github.io/features/). Describe classic host access,
supported architecture and verified behavior honestly. Do not show private paths,
account names, shell history or credentials. Fill contact/source/issue URLs only
after the repository is available.

Run both package checks, license inventory checks and live native-X11 scenarios
from [CONTRIBUTING](../CONTRIBUTING.md). Build the Snap in its Ubuntu core24
environment, not by copying the Debian executable. Inspect the actual staged
libraries, source materials, licenses, loader/RPATH and [LGPL obligations](licensing.md).
Test the exact package on a dedicated machine before considering publication.

The source recipe has `grade: devel`, which prevents stable promotion of its
candidate packages. Installed core24/amd64 candidate checks have passed in a
disposable KVM/X11 guest, including the context menu. That evidence does not
automatically cover a new stable-grade build: retest its exact bytes before
promotion, as well as source/license/privacy gates.

The owner approved a separate stable build tree, rather than changing that source
recipe in place. From a reviewed source checkout whose two manifests match the tag:

```sh
tools/among-tools/target/release/among-tools prepare-stable-build . ../among-stable-source v0.1.0
tools/among-tools/target/release/among-tools check-stable-build ../among-stable-source
```

The destination must be new, with an existing parent outside the checkout. Only
explicit public source inputs are copied, not `.git`, build caches, private config
or local recording workspaces. Build Snapcraft from this resulting directory, not
from the original checkout. The effective recipe changes only `grade` to stable;
the original is retained as `snap/snapcraft.devel.yaml`, alongside the input-hash
record `snap/stable-build-input.json`. Both are included by the source-snapshot
tool, so the distributed sources describe the actual build overlay.

This helper does not authenticate a Git tag or authorize a release. The protected
workflow must independently verify the immutable tag/main commit and run all gates
on the resulting artifact. Offline overlay checks:
`cargo test --locked --manifest-path tools/among-tools/Cargo.toml --test stable_build`.
The Rust overlay preserves the source recipe and selected input bytes/modes,
rechecks them before output creation and refuses existing or in-checkout output.
Publication approval and full corresponding-source validation remain separate.
Stable promotion now also checks each archived original public source file against
the actual tag's Git blob, allowing only the recorded grade overlay. A self-consistent
source/binary digest association for another commit is insufficient.

## 3. Credentials

Keep credentials out of build logs, source archives and release assets.
The draft job alone receives write access to the repository.

## 4. Stable version and immutable provenance

Choose a strict increasing `vMAJOR.MINOR.PATCH`, with matching versions in both
Cargo manifests and AppStream metadata. Run all gates on its immutable commit.
The commit must be reachable from protected main; use a protected tag, never a
mutable branch head as release provenance. A local policy example is:

```sh
tools/among-tools/target/release/among-tools release-policy . v0.1.0 refs/remotes/origin/main ./among_0.1.0_amd64.snap
```

For later releases pass `--previous` with the last published provenance JSON. The
policy resolves the tag commit, reads both manifests from that commit, rejects
old/malformed/untrusted tags, hashes assets and accepts an exact repeat only if
all immutable provenance matches. It does not build, approve or upload anything.
Offline fixtures:
`cargo test --locked --manifest-path tools/among-tools/Cargo.toml --test release_policy --test release_metadata`.
Use `--architectures roles.json` to produce schema-2 provenance with distinct
checked Snap/source/association assets for both amd64 and arm64. The schema-1
example is retained only for initial amd64 compatibility, not six-target stable
release acceptance. `among-tools check-release-metadata .` checks the candidate
recipe, both versions/licenses, AppStream/desktop identity and override shell
syntax; it does not build or test a Snap. Execute project tools in containers.
The offline checks do not publish artifacts. The owner reviews the draft and
its corresponding sources before publication.

## 4a. The release cycle

A release goes through a release pull request, a release candidate tag, the
stable tag and a draft. Nothing in this chain happens by itself: merging the
pull request creates no tag, each tag is a separate manual run, and only the
owner publishes the draft.

1. **Titles drive the version.** Pull requests merge by squash only, so `main`
   holds one commit per pull request, titled as a Conventional Commit (see
   [CONTRIBUTING](../CONTRIBUTING.md#pull-requests)).
2. **Prepare.** On a clean, current `main` checkout of a new branch, run

   ```sh
   cargo build --release --locked --manifest-path tools/among-tools/Cargo.toml --bin among-tools
   tools/among-tools/target/release/among-tools release-prepare . --dry-run
   tools/among-tools/target/release/among-tools release-prepare .
   ```

   The command takes the newest stable tag reachable from `HEAD` (candidates
   `-rc.N` do not count), reads the commit titles after it and chooses the
   version: while the major version is `0`, a breaking change (`!` or a
   `BREAKING CHANGE:` footer) and `feat` raise the minor version, `fix` and
   `perf` raise the patch version; from `1.0` a breaking change raises the
   major version. If only `docs`, `test`, `ci`, `build`, `refactor` or `chore`
   commits exist, nothing is prepared. If the files already say a version above
   the last tag (an unreleased bump), that version is released when the titles
   call for less. Without `--dry-run` it rewrites every version location, adds
   the release to `CHANGELOG.md` and puts a stable entry in front of the
   AppStream release list (changes grouped by kind), then prints the title
   `chore(release): X.Y.Z` and the body for the pull request. It never tags,
   pushes or contacts GitHub, refuses to write on `main`, in a tree with
   uncommitted changes, or when a file cannot be staged, and writes all files
   or none.

   Commits whose title is not a Conventional Commit cannot influence the
   version or the changelog. They are listed (`NOT TITLED ...`) and the command
   fails until each one is named with `--accept-untitled <sha>,<sha>...`
   (prefixes of at least seven hexadecimal digits); the body of the pull request then lists
   them as left out on purpose. A dry run applies the same checks (it fails the
   same way, also when nothing is releasable but untitled commits exist, and
   rejects names that match no such commit) and only skips the writing.
3. **Add the release highlights.** A stable tag needs a non-empty
   `.github/release-notes/vX.Y.Z.md` (section 5). Write it in the same branch;
   this is the one hand-written file of a release. `check-release-metadata`
   fails while a prepared release (its section is in `CHANGELOG.md`) has no
   such file, and the tag job refuses to tag a commit without it.
4. **Open the pull request** with your own `gh` credentials, using the printed
   title and body. Because a person opens it, the required checks run on it like
   on any other pull request, and `pr-title` and `check-release-metadata` verify
   the title and that every version location agrees.
5. **Merge by hand.** Squash-merging puts a commit titled
   `chore(release): X.Y.Z` on `main`. The merge creates no tag and starts no
   draft; it is inert until the owner dispatches the next step.
6. **Validate the merge.** `.github/workflows/release-tag.yml` runs on that push.
   A read-only job builds the tool and runs `among-tools release-tag ... push`,
   which checks the title, that `Cargo.toml` at that commit carries the version,
   that the highlights file exists and is not empty, that the version is above
   every stable tag and that an existing `vX.Y.Z` points at the same commit. It
   only reports (`validated`); the write job does not run. A broken release
   commit therefore fails its own run. Re-run the failed workflow run only after
   a transient build or service failure. A re-run uses the original commit, so a
   metadata failure (title, `Cargo.toml`, highlights) repeats; fix it with a new
   release pull request merged to `main`.
7. **Candidate, then stable.** Both tags are made by running **Release tag** by
   hand on `main`, each time as a separate decision of the owner (see
   [Release candidates](#release-candidates-and-the-stable-release)). The write
   job (no checkout) creates the tag with the repository token and starts
   `release-draft.yml` on it by `workflow_dispatch`. A tag made with the
   repository token starts no `push` workflow, which is why the draft is
   started explicitly. The draft workflow's `verify-ref` job refuses a manual
   start unless the ref is a `v*` tag whose commit `main` contains.
8. **Publish by hand** after downloading and verifying the draft (section 5).

The workflow uses job-level permissions (`contents: write`, `actions: write`)
and no personal token, GitHub App or secret; the repository setting
"Allow GitHub Actions to create and approve pull requests" stays off.

### Release candidates and the stable release

Official plugin acceptance for the application candidate uses the immutable
prerelease pinned in `.github/plugin-acceptance.json`. The required
`published-plugin-inputs.yml` producer checks its exact numeric release ID, tag,
source commit and catalogue SHA256, retains original API observations, and repeats
the live observation after downloading all assets. Native consumers verify those
downloaded bytes offline. Checks, managed transport and all four package producers
use that publication; package profiles also bind the exact application source and
host-test executable digest. Synthetic replacement fixtures remain separate.
Changing this pin requires a reviewed change and acceptance of the new published
inputs. A successful plugin-input preparation alone does not accept the
application candidate or authorize a stable publication.

The owner tests the exact commit before the stable release exists. Run the
**Release tag** workflow by hand on `main` (Actions, Run workflow) with one of
these inputs:

| Input | Effect |
|---|---|
| `candidate` = `N` (for example `1`) | Tags the release commit `vX.Y.Z-rc.N` and starts the draft workflow on it; the draft is a prerelease. |
| `stable` ticked | Tags the release commit `vX.Y.Z` and starts the stable draft. A `vX.Y.Z-rc.N` tag must already point at the same commit. Stable packages are rebuilt and checked with the stable version. The Snap grade changes to `stable`. |
| `release_commit` (optional) | The release commit to act on, 7 to 40 lowercase hexadecimal digits. By default the tip of `main` must itself be the release commit; name the commit when `main` has moved on since it. It must be contained in `main`. |

Give `candidate` or `stable`, never both. The tag always goes on the release
commit itself (the tip of `main` or the commit named in `release_commit`), never
on a later commit. The release commit must pass the same checks as on the push:
title, `Cargo.toml` version, non-empty highlights and a version above every
stable tag.

Refusals, each with its reason in the run log:

- a candidate once `vX.Y.Z` exists (the stable release is made from an accepted
  candidate, never before it);
- a stable tag without a candidate of that version on the same commit, or a
  candidate that is on another commit;
- a tag that already exists at another commit (a tag never moves);
- a commit that `main` does not contain, or that is not a release commit.

Repeating a run for a tag that already exists at the same commit is accepted and
only makes sure its draft started, so a failed dispatch can be re-run. After a
fix, prepare a new release pull request, merge it and tag `rc.N+1` on its
release commit; the stable tag then goes on the commit of the candidate the
owner accepted.

### Version locations

`among-tools check-release-metadata .` (run by `Checks`) reads every place that
spells the version and fails when one differs or is missing: `Cargo.toml` and
`Cargo.lock`,
`packaging/rpm/among.spec` (`Version:`) and the newest AppStream `<release>`.
`release-prepare` rewrites the same list, so a location cannot be added to one
and forgotten in the other. Not locations: `tools/among-tools` (its own version,
never shipped), `packaging/debian/changelog` and the RPM `%changelog`
(history; the Debian changelog of a build is generated from the tag, and the
check only requires their newest entry not to be ahead of the application), and
`packaging/ci/deb-upgrade/previous-release.json` (pins the last published
release and changes after publication, section 5).

## 5. Release drafts from a tag

Pushing a `v*` tag, or starting the workflow by hand on a `v*` tag as
`release-tag.yml` does (section 4a), runs `.github/workflows/release-draft.yml`.
A manual start first passes the `verify-ref` job, which fails unless the ref is a
`v*` tag and its commit is contained in `main`. In one run it
calls `deb-release.yml`, `rpm-release.yml`, `appimage-release.yml` and `snap-build.yml`, which
build and install-check every package for amd64 and arm64. Only if all of their
jobs pass does it fill the tag's GitHub Release draft; any failure leaves
releases untouched. The DEB and RPM workflows have no trigger of their own; they
run only when called this way.

| Job | Token | Does |
|---|---|---|
| `verify-ref` | `contents: read` | requires a stable or candidate tag for every run. Manual starts also verify the tag commit and its ancestry on `main` |
| `deb`, `rpm`, `appimage`, `snap` | `contents: read` | build and installed checks, after `verify-ref` |
| `assemble` | `contents: read` | `among-tools stage-release-assets`: selects, binds and checksums the files; `among-tools release-notes`: renders the description |
| `draft` | `contents: write` | creates or reconciles the draft, uploads, verifies; runs nothing it downloaded |

`assemble` reads exactly these workflow artifacts and nothing else:
`deb-{debian13,ubuntu24.04}-{amd64,arm64}` (the `.deb` and the binary archive),
`rpm-{fedora43,fedora44}-{amd64,arm64}` (the binary RPM),
`rpm-checked-{fedora43,fedora44}-amd64` (the SRPM),
`snap-release-{amd64,arm64}` (the package, source bundle, association, build record and checksums),
`appimage-{amd64,arm64}` (`among-<version>-<arch>.AppImage` and its audit
record) and `appimage-sources-{amd64,arm64}` (the Debian source packages of the
libraries each AppImage bundles, with `sources.json`). Every DEB, archive and
RPM must match the tag, the commit and the digest recorded by its build; the
SRPM must come from the build of the attached amd64 RPM (both architectures
produce an SRPM with the same name and different bytes); the RPM workflow's
older upgrade-test package in `ci-lifecycle-fixture-not-for-release/` is never
selected. Each AppImage must be an ELF executable for its architecture and match
its audit record. Its sources must name exactly the source packages the audit
lists, every descriptor and file must verify, and nothing else may be present;
they are attached as one tar per architecture, because the LGPL libraries in the
AppImage must be accompanied by their corresponding source. Checker binaries,
build records, audit records and runtime evidence are not attached.

Each Snap delivery must match its tag, commit, architecture and build digests.
Assembly verifies the source association and the bundle inventory again.
The draft holds twenty-five assets under version-free names, the same for every
tag, so `releases/latest/download/<name>` (linked from the README) always
fetches the newest stable file:

| Files | Attached as |
|---|---|
| four DEB | `among-terminal-{debian13,ubuntu24.04}-{amd64,arm64}.deb` |
| four binary archives | `among-terminal-{debian13,ubuntu24.04}-{amd64,arm64}.tar.gz` |
| four RPM | `among-terminal-{fedora43,fedora44}-{amd64,arm64}.rpm` |
| two SRPM | `among-terminal-{fedora43,fedora44}.src.rpm` |
| two AppImages | `among-terminal-{amd64,arm64}.AppImage` |
| two AppImage source archives | `among-terminal-{amd64,arm64}-appimage-sources.tar` |
| two Snaps | `among-terminal-{amd64,arm64}.snap` |
| two Snap source archives | `among-terminal-{amd64,arm64}-snap-sources.tar` |
| two Snap associations | `among-terminal-{amd64,arm64}-snap-association.json` |
| checksums | `SHA256SUMS` |

Build outputs keep their versioned names; only the attached name differs.
GitHub limits a release to 1000 assets, each under 2 GiB, and renames asset
names with special characters; the attached names use only letters, digits,
`.`, `_` and `-`. After uploading, the run downloads every asset of the draft
and requires `sha256sum --check SHA256SUMS` to pass. Tags with `-rc.N` produce
a prerelease draft.

The draft's description is rendered by `among-tools release-notes` from the
staged `SHA256SUMS`: the highlights in `.github/release-notes/<tag>.md`, a
download table linking every file of this tag once, install and verification
commands, the scope of the installed checks, source materials, commit and run.
A stable tag without a non-empty highlights file fails in `assemble`, before any
release exists. A release candidate opens with a line saying it is a candidate
for testing and shows its own file `<candidate tag>.md` when there is one, else
the highlights of the version it is a candidate for (`.github/release-notes/v0.2.0.md`
for `v0.2.0-rc.1`); with neither it shows the download table alone. The description travels as the
separate `release-notes` artifact, and the draft job creates the release with it
as `body` and `generate_release_notes=true`, so GitHub appends the merged pull
requests grouped by `.github/release.yml`. A repeated run keeps an existing
draft's description.

Repeated runs never replace bytes. A published release for the tag, more than
one release for it, an existing draft whose prerelease flag disagrees with the
tag, a draft asset outside the expected set or with other bytes, or a tag that
no longer points at the built commit fails the run without changes. A draft with a matching subset gets only the missing assets, so
"Re-run failed jobs" after an interrupted upload is safe. A rebuild produces new
bytes; to rebuild, delete the draft first. The `rpm-checked-*` artifacts expire
after five days, after which a re-run must rebuild from the start.

The draft is not a publication. Download every asset into an empty directory,
run `sha256sum -c SHA256SUMS`, review the notes, then publish the draft in the
GitHub interface. That click is the owner's approval. The repository has
immutable releases enabled: once published, a release's assets cannot be
changed or deleted, its tag cannot move, and a deleted release's tag name
cannot be reused, so a defect found after publishing ships as a new version.
GitHub records an attestation for each published release, which
`gh release verify <tag>` and `gh release verify-asset <tag> <file>` check.

After a stable release is published, update
`packaging/ci/deb-upgrade/previous-release.json` in a pull request: set `tag`
to the new release and, for each Debian slot, the attached file's SHA-256 from
its `SHA256SUMS` and the package version inside it. The next release's
installed DEB checks then upgrade from the release users actually have; the
`deb_previous` tests refuse a pin whose names or versions do not follow from
its tag.

Offline checks:
`cargo test --locked --manifest-path tools/among-tools/Cargo.toml --test release_assets --test release_notes --test readme_downloads --test release_draft_workflow -- --include-ignored`.
The tests that execute the draft step need `jq`, as the GitHub-hosted runner
provides; they are `#[ignore]`d so that package builds, whose containers have
no `jq`, skip them, and the Checks workflow runs them with its ignored-test
runner. Without `jq` the draft step stops with `jq is required on the runner`
before any GitHub call.

## 6. Verification and rollback

Verify every file against the published SHA256SUMS before installation.
To revert a local Snap installation, use `snap revert among` when a previous
revision is available. Preserve user data and leave historical Git tags and
release assets unchanged.
