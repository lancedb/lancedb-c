# Releasing

This is the maintainer runbook for `lancedb-c` releases. Public versioning and
ABI rules are in [docs/versioning.rst](docs/versioning.rst). Consumer
installation is in [README.md](README.md). Stable releases require a maintainer
decision.

## Version source

The C binding has its own release line, independent of the Cargo package and
the pinned `lancedb` SDK. The Cargo package version is fixed at `0.0.0`; the
release version comes from the Git tag.

Release against the newest stable `lancedb` crate on crates.io. Pin the exact
SDK version in `Cargo.toml` and commit the resolved `Cargo.lock` with that SDK
and its Lance dependencies. See [CONTRIBUTING.md](CONTRIBUTING.md#updating-the-rust-sdk)
for the dependency update steps.

Tags use strict SemVer with a `v` prefix, for example `v0.1.0` for a stable
release and `v0.1.0-preview.2` for a preview. The release PR selects that
version for package CI by adding `releases/<tag>.md`.

For a local build with several valid tags at HEAD, use the last stable tag in
Git's version sort, or the last prerelease if there is no stable tag.
`v0.0.0-dev` is reserved for the fallback used by untagged builds.

CMake renders the installed header with the resolved version, and the package
builder renders the same block for release archives. The checked-in
`include/lancedb.h` deliberately stays at `0.0.0-dev`; do not replace that
block in a normal change. CMake records HEAD and the tag ref as configure-time
dependencies, so an existing build directory reconfigures when either changes.
`LANCEDB_VERSION` is an environment override, not a CMake file input; rerun the
CMake configure step after changing it.

## Package contract

The `Shared Library Packages` workflow builds and verifies five native
archives on the integration commit of the release PR. Each package job checks
its ABI and runtime dependencies and compiles and runs a C17 and a C++
consumer from the unpacked archive.

| Target | Runner | Package |
| --- | --- | --- |
| `linux-amd64` | Ubuntu 22.04 x86_64 | `lancedb-c-<commit>-linux-amd64.tar.gz` |
| `linux-arm64` | Ubuntu 22.04 arm64 | `lancedb-c-<commit>-linux-arm64.tar.gz` |
| `darwin-arm64` | macOS Apple Silicon | `lancedb-c-<commit>-darwin-arm64.tar.gz` |
| `windows-amd64` | Windows x86_64 | `lancedb-c-<commit>-windows-amd64.tar.gz` |
| `windows-arm64` | Windows arm64 | `lancedb-c-<commit>-windows-arm64.tar.gz` |

Intel macOS is not supported. Each package contains:

```text
LICENSE
include/lancedb.h
lib/<shared library>
lib/<import library>       # Windows only
lib/<soname>               # Linux; liblancedb.so is the link
manifest.json
SHA256SUMS
```

The archive is named `lancedb-c-<commit>-<target>.tar.gz` and has a sibling
`.sha256` file. The release also publishes a combined `SHA256SUMS` covering all
archives. `manifest.json` is the machine-readable contract for downstream
loaders; its target names use Go's `GOOS-GOARCH` spelling, and its fields are
documented in [docs/versioning.rst](docs/versioning.rst).

Linux packages from `v0.1.0-preview.2` onward contain a versioned
`liblancedb.so.<major>.<minor>` plus the unversioned `liblancedb.so` symlink.
Before 1.0 the major.minor pair is the ABI boundary; from 1.0 it is the major
version. The `v0.1.0-preview.1` Linux package has no SONAME and contains only
the unversioned library. Packages from preview.2 use
`@rpath/liblancedb.dylib` on macOS.

The package archive contains only the header, shared library, Windows import
library when applicable, license, manifest and checksums. It does not include
the CMake package config or pkg-config file that `cmake --install` produces from
the current source. Do not document an archive
as supporting `find_package(lancedb)` or `pkg-config`; those integrations
belong to a source install or to a package that explicitly contains them.

## Cutting a release

Open one release PR with the final source, dependency pins and lockfile, and
add `releases/<tag>.md` with the release notes. The file name selects the
version used for the library, installed header and package manifest. The
package jobs build and test the final version in that PR. Use **Re-run failed
jobs** to retry any failed target.

Review the release notes and merge the PR after the package jobs and the
applicable repository checks pass. The PR artifacts are retained for 30 days.
An authorized maintainer publishes by signing a tag on the exact squash
commit and pushing the new tag:

```bash
pr=<release-pr-number>
tag=<release-tag>
git fetch origin main
commit=$(gh pr view "$pr" --repo lancedb/lancedb-c --json mergeCommit --jq '.mergeCommit.oid')
git tag -s "$tag" "$commit" -m "lancedb-c $tag"
git push origin "refs/tags/$tag"
```

The tag push starts publication. The workflow locates the passing package run
for the merged PR and verifies that its integration commit contains the
reviewed head and has the exact tree of the signed squash. It binds the
archive name and manifest to the tag's peeled commit while preserving the
verified header and library bytes, archive modes and Linux SONAME links.
It verifies and saves the finalized assets before uploading them to a draft.
Once all eleven assets match, publication makes a stable release Latest and
marks a preview as a GitHub prerelease.

## Publication behavior and retries

Re-run only the failed jobs in the tag-push run. A publication retry reuses
the finalized assets from the prepare job. An existing draft keeps every
asset whose digest matches and receives only the missing assets. If the
release became public before a retry, the workflow reads back its exact tag,
asset digests and prerelease state without editing the release. Runs for the
same tag are serialized.

If an upload is interrupted after GitHub creates an empty `starter` asset, the
workflow fails closed and names the placeholder. Inspect the exact draft:

```bash
gh release view <tag> --json databaseId,isDraft,assets
```

Confirm that the named asset is the empty `starter` (`size` 0, no digest), then
remove only that asset from the draft:

```bash
gh release delete-asset <tag> <name> --yes
```

Keep every other draft asset and re-run the failed publication job.

## Tag immutability

Tag ref reads and release writes are separate GitHub operations. The workflow
rechecks the exact remote tag before draft creation and again before
publication, but a tag move in the remaining interval cannot be made atomic
from the workflow. An atomic guarantee needs a tag ruleset that blocks updates
and deletions together with release immutability; this repository does not
currently enable those protections. Do not move or delete a release tag after
publication. Publish a new version to correct a release.

## Release notes and evidence

The release page includes the notes from the PR, the reviewed source tree and
package run, and the signed tag's ref object and peeled commit. It also records
the locked crates.io SDK and Lance versions and crate SHA-256 checksums and the
SHA-256 of every published archive. The publication workflow checks each
package manifest's `rustDependencies` against `Cargo.lock` at the release
commit. Document changes to the public C declarations in the release notes.
