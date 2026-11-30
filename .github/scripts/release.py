#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: Copyright The LanceDB Authors
"""Promote the verified lancedb-c packages from a merged release PR.

The native builds and consumers run on the PR integration commit. After
squash, finalize the archive identity against the signed tag and publish the
verified final bytes with their provenance and reviewed release notes.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Dict, List, Optional

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))

import package
import version as version_policy


EXPECTED_REPOSITORY = "lancedb/lancedb-c"
RELEASE_TARGETS = (
    "linux-amd64",
    "linux-arm64",
    "darwin-arm64",
    "windows-amd64",
    "windows-arm64",
)
SHA_PATTERN = re.compile(r"^[0-9a-f]{40}$")


@dataclasses.dataclass(frozen=True)
class ReleaseTag:
    name: str
    version: str
    tag_object: str
    commit: str
    prerelease: bool
    tag_type: str


@dataclasses.dataclass(frozen=True)
class Candidate:
    commit: str
    run_id: int
    artifact_ids: tuple[int, ...]


@dataclasses.dataclass(frozen=True)
class PackageArtifact:
    target: package.Target
    archive: Path
    checksum: Path
    sha256: str


@dataclasses.dataclass(frozen=True)
class ReleaseAsset:
    name: str
    path: Path
    sha256: str


def fail(message: str) -> None:
    raise SystemExit(message)


def parse_release_tag(
    name: str,
    tag_object: str,
    commit: str,
    head_commit: str,
) -> ReleaseTag:
    try:
        release_version = version_policy.validate_tag(name)
    except ValueError as error:
        fail(str(error))
    for label, value in (
        ("tag ref object", tag_object),
        ("peeled commit", commit),
        ("checked-out head", head_commit),
    ):
        if not SHA_PATTERN.fullmatch(value):
            fail(f"{label} is not a 40-character commit id: {value!r}")
    if commit != head_commit:
        fail(f"{name} peels to {commit}, not the checked-out {head_commit}")

    prerelease = not version_policy.is_stable(release_version)
    tag_type = "lightweight" if tag_object == commit else "annotated"
    return ReleaseTag(name, release_version, tag_object, commit, prerelease, tag_type)


def remote_tag_refs(tag: str, remote: str) -> tuple[str, str]:
    ref = f"refs/tags/{tag}"
    peeled_ref = f"{ref}^{{}}"
    completed = subprocess.run(
        ["git", "ls-remote", remote, ref, peeled_ref],
        text=True,
        capture_output=True,
        env=os.environ.copy(),
    )
    if completed.returncode != 0:
        fail(
            f"git ls-remote failed for {remote} {ref}: "
            f"{completed.stderr.strip()}"
        )
    entries: Dict[str, str] = {}
    for line in completed.stdout.splitlines():
        if not line.strip():
            continue
        fields = line.split("\t")
        if len(fields) != 2:
            fail(f"unexpected git ls-remote line: {line!r}")
        sha, name = fields
        if name in entries:
            fail(f"duplicate git ls-remote ref: {name}")
        entries[name] = sha
    if ref not in entries:
        fail(f"release tag disappeared from {remote}: {ref}")
    return entries[ref], entries.get(peeled_ref, entries[ref])


def verify_remote_tag(metadata: dict, remote: str) -> None:
    """Check both tag identities immediately before a separate release write."""
    remote_object, remote_commit = remote_tag_refs(metadata["tag"], remote)
    remote_type = "lightweight" if remote_object == remote_commit else "annotated"
    if remote_object != metadata["tagObject"]:
        fail(
            f"release tag ref object moved: {remote_object} != "
            f"{metadata['tagObject']}"
        )
    if remote_commit != metadata["commit"]:
        fail(
            f"release tag peeled commit moved: {remote_commit} != "
            f"{metadata['commit']}"
        )
    if remote_type != metadata.get("tagType"):
        fail(
            f"release tag type changed: {remote_type} != "
            f"{metadata.get('tagType')}"
        )


def release_targets() -> List[package.Target]:
    targets = []
    for name in RELEASE_TARGETS:
        try:
            targets.append(package.target_for(name))
        except SystemExit:
            fail(f"release target is not defined by the package script: {name}")
    return targets


def expected_names(commit: str) -> Dict[str, str]:
    names: Dict[str, str] = {}
    for target in release_targets():
        archive = f"{package.PACKAGE_NAME}-{commit}-{target.name}.tar.gz"
        checksum = f"{archive}.sha256"
        names[archive] = "archive"
        names[checksum] = "checksum"
    return names


def git_output(repo_root: Path, *args: str) -> str:
    completed = subprocess.run(
        ["git", "-C", str(repo_root), *args],
        text=True,
        capture_output=True,
    )
    if completed.returncode != 0:
        fail(f"git {' '.join(args)} failed: {completed.stderr.strip()}")
    return completed.stdout.strip()


def planned_tag(repo_root: Path, parent: str, commit: str) -> str:
    paths = git_output(
        repo_root, "diff", "--no-renames", "--name-only", "-z", "--diff-filter=A",
        parent, commit, "--", "releases/v*.md",
    ).split("\0")
    notes = [path for path in paths if path]
    if len(notes) != 1:
        fail("a release adds exactly one releases/v<version>.md file")
    path = notes[0]
    tag = Path(path).stem
    if path != f"releases/{tag}.md" or version_policy.parse_tag(tag) is None:
        fail(f"invalid release notes path {path!r}; expected releases/v<SemVer>.md")
    if not read_tagged_file(repo_root, commit, path).strip():
        fail(f"release notes are empty: {path}")
    return tag


def candidate_inputs(args: argparse.Namespace) -> None:
    repo_root = Path(args.repo_root)
    if git_output(repo_root, "rev-parse", "HEAD^2") != args.pr_head:
        fail("the checkout is not the integration commit for this pull request head")
    tag = planned_tag(repo_root, "HEAD^1", "HEAD")
    set_github_output(args.github_output, {
        "tree": git_output(repo_root, "rev-parse", "HEAD^{tree}"),
        "commit": git_output(repo_root, "rev-parse", "HEAD"),
    })
    print(version_policy.validate_tag(tag))


def collect_artifacts(
    artifacts: Path,
    output: Path,
    repo_root: Path,
    tag: ReleaseTag,
    source_commit: str,
    locked: dict[str, dict[str, str]],
) -> List[PackageArtifact]:
    if not artifacts.is_dir():
        fail(f"missing artifact directory: {artifacts}")
    files = [path for path in artifacts.rglob("*") if path.is_file()]
    by_name: Dict[str, Path] = {}
    for path in files:
        if path.name in by_name:
            fail(f"duplicate package artifact: {path.name}")
        by_name[path.name] = path

    expected = expected_names(source_commit)
    missing = sorted(set(expected) - set(by_name))
    extra = sorted(set(by_name) - set(expected))
    if missing:
        fail(f"missing release assets: {', '.join(missing)}")
    if extra:
        fail(f"unexpected release assets: {', '.join(extra)}")

    result: List[PackageArtifact] = []
    for target in release_targets():
        archive_name = f"{package.PACKAGE_NAME}-{source_commit}-{target.name}.tar.gz"
        archive = by_name[archive_name]
        checksum = by_name[f"{archive_name}.sha256"]
        digest = package.verify_archive_checksum(archive, checksum)
        with tempfile.TemporaryDirectory(prefix="lancedb-c-release-verify-") as temp:
            work_dir = Path(temp)
            root, modes, inventory = verify_archive_contents(
                archive, work_dir, repo_root, target, source_commit, tag.version, locked
            )
            if source_commit == tag.commit:
                final_archive = output / archive.name
                shutil.copyfile(archive, final_archive)
            else:
                final_archive = finalize_archive(root, modes, inventory, output, tag)
                _, final_modes, final_inventory = verify_archive_contents(
                    final_archive, work_dir / "final", repo_root, target,
                    tag.commit, tag.version, locked,
                )
                if final_modes != modes or final_inventory != inventory:
                    fail(f"finalizing {archive.name} changed package contents or modes")
                digest = package.sha256_file(final_archive)
        final_checksum = output / f"{final_archive.name}.sha256"
        package.write_lf(final_checksum, f"{digest}  {final_archive.name}\n")
        result.append(PackageArtifact(target, final_archive, final_checksum, digest))
    return result


def finalize_archive(
    root: Path, modes: dict[str, int], inventory: dict[str, str],
    output: Path, tag: ReleaseTag,
) -> Path:
    """Rebind only the package identity and its checksums after squash."""
    manifest_path = root / "manifest.json"
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    manifest["commit"] = tag.commit
    package.write_lf(manifest_path, json.dumps(manifest, indent=2) + "\n")
    inventory["manifest.json"] = package.sha256_file(manifest_path)
    package.write_lf(root / "SHA256SUMS", "".join(
        f"{digest}  {name}\n" for name, digest in sorted(inventory.items())
    ))
    final_root = root.with_name(f"{package.PACKAGE_NAME}-{tag.commit}-{manifest['target']}")
    root.rename(final_root)
    final_archive = output / f"{final_root.name}.tar.gz"
    package.write_deterministic_tar(final_root, final_archive, modes)
    return final_archive


def read_tagged_file(repo_root: Path, commit: str, relative: str) -> bytes:
    """Read a package source file from the exact tagged commit."""
    completed = subprocess.run(
        ["git", "-C", str(repo_root), "show", f"{commit}:{relative}"],
        capture_output=True,
        env=os.environ.copy(),
    )
    if completed.returncode != 0:
        fail(
            f"could not read {relative} at {commit}: "
            f"{completed.stderr.decode('utf-8', errors='replace').strip()}"
        )
    return completed.stdout


def verify_archive_contents(
    archive: Path,
    work_dir: Path,
    repo_root: Path,
    target: package.Target,
    commit: str,
    version: str,
    locked: dict[str, dict[str, str]],
) -> tuple[Path, dict[str, int], dict[str, str]]:
    root_name = f"{package.PACKAGE_NAME}-{commit}-{target.name}"
    archive_modes = package.extract_tar(archive, work_dir)
    top_level = sorted(path.name for path in work_dir.iterdir())
    if top_level != [root_name]:
        fail(f"{archive.name} does not contain exactly one package root: {top_level}")
    root = package.find_package_root(work_dir, root_name)

    manifest_path = root / "manifest.json"
    if not manifest_path.is_file():
        fail(f"{archive.name} has no manifest.json")
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    expected_manifest = package.package_manifest(target, commit, version, locked)
    if manifest != expected_manifest:
        fail(
            f"{archive.name} manifest mismatch:\n"
            f"{json.dumps(manifest, indent=2)}\n!=\n"
            f"{json.dumps(expected_manifest, indent=2)}"
        )

    package.verify_checksums(root)
    inventory = package.read_checksum_inventory(root)
    expected_files = {
        "LICENSE", manifest["include"], "manifest.json",
    } | package.library_members(target, version)
    if set(inventory) != expected_files:
        fail(
            f"{archive.name} has unexpected package members: "
            f"{sorted(set(inventory) - expected_files)}"
        )
    actual_members = {path.relative_to(root).as_posix() for path in root.rglob("*")}
    expected_members = {"include", "lib", "SHA256SUMS"} | expected_files
    if actual_members != expected_members:
        fail(
            f"{archive.name} has unexpected package paths: "
            f"{sorted(actual_members - expected_members)}"
        )
    symlinks = {name for name in actual_members if (root / name).is_symlink()}
    expected_symlinks = {manifest["library"]} if target.os == "linux" else set()
    if symlinks != expected_symlinks:
        fail(f"{archive.name} has unexpected symlinks: {sorted(symlinks)}")
    if target.os == "linux":
        link_target = os.readlink(root / manifest["library"])
        expected_target = f"{target.library}.{version_policy.soversion(version)}"
        if link_target != expected_target:
            fail(f"{archive.name} has invalid SONAME link: {link_target!r}")

    expected_header = package.render_header(
        read_tagged_file(repo_root, commit, manifest["include"]), version
    )
    if (root / manifest["include"]).read_bytes() != expected_header:
        fail(
            f"{archive.name} {manifest['include']} is not the rendered header "
            f"for {version}"
        )
    tagged_license = read_tagged_file(repo_root, commit, manifest["license"])
    if (root / manifest["license"]).read_bytes() != tagged_license:
        fail(f"{archive.name} {manifest['license']} does not match the tagged source")
    modes = {
        name.removeprefix(f"{root_name}/"): mode
        for name, mode in archive_modes.items() if name != root_name
    }
    return root, modes, inventory


def render_notes(
    tag: ReleaseTag,
    packages: List[PackageArtifact],
    locked: dict[str, dict[str, str]],
    reviewed_notes: str,
    candidate_run: int | None,
    source_commit: str,
    source_tree: str,
) -> str:
    lines = [
        f"# lancedb-c {tag.name}",
        "",
        f"Prebuilt C shared libraries for {len(packages)} supported native targets.",
        "",
    ]
    if tag.prerelease:
        lines.extend(
            [
                "This is a preview release. The C ABI may change before 1.0; "
                "recompile C and C++ callers against the published header.",
                "",
            ]
        )
    if reviewed_notes:
        lines.extend([reviewed_notes, ""])
    lines.extend(
        [
            "## Shared-library exports",
            "",
            "The shared library exports only functions declared in `include/lancedb.h`.",
            "Earlier preview packages also exposed incidental symbols from statically linked dependencies (CRC, BLAKE3, and AWS-LC jitterentropy). Those symbols were not part of the C API and are no longer exported. No documented C function or header declaration was removed.",
            "",
            "## Release provenance",
            "",
            "| Field | Value |",
            "| --- | --- |",
            f"| Tag | `{tag.name}` |",
            f"| Tag ref object | `{tag.tag_object}` |",
            f"| Tag type | `{tag.tag_type}` |",
            f"| Peeled commit | `{tag.commit}` |",
            f"| Package version | `{tag.version}` |",
            f"| Source tree | `{source_tree}` |",
        ]
    )
    if candidate_run is not None:
        run_url = f"https://github.com/{EXPECTED_REPOSITORY}/actions/runs/{candidate_run}"
        lines.extend([
            f"| Tested integration commit | `{source_commit}` |",
            f"| Package CI | [Run {candidate_run}]({run_url}) |",
        ])
    lines.extend(
        [
            "",
            "LanceDB SDK and Lance dependencies from crates.io, as pinned in `Cargo.lock`.",
            "",
            "| Crate | Version | `.crate` SHA-256 |",
            "| --- | --- | --- |",
        ]
    )
    for name, crate in locked.items():
        lines.append(f"| `{name}` | `{crate['version']}` | `{crate['checksum']}` |")
    lines.extend(
        [
            "",
            "## Packages",
            "",
            "| Target | Archive | SHA-256 |",
            "| --- | --- | --- |",
        ]
    )
    for artifact in packages:
        lines.append(
            f"| `{artifact.target.name}` | `{artifact.archive.name}` "
            f"| `{artifact.sha256}` |"
        )
    lines.extend(
        [
            "",
            "Each archive has a sibling `.sha256` file. `SHA256SUMS` lists all "
            f"{len(packages)} archives.",
            "",
            "Archives contain `LICENSE`, `include/lancedb.h`, the target shared "
            "library, `manifest.json` and an internal `SHA256SUMS`. The manifest "
            "records the tag-derived version, peeled commit and locked crate provenance.",
            "",
        ]
    )
    return "\n".join(lines)


def set_github_output(path: Optional[str], values: Dict[str, str]) -> None:
    if not path:
        return
    with Path(path).open("a", encoding="utf-8") as file:
        for key, value in values.items():
            file.write(f"{key}={value}\n")


def prepare(args: argparse.Namespace) -> None:
    tag = parse_release_tag(args.tag, args.tag_object, args.tag_commit, args.head_commit)
    repo_root = Path(args.repo_root).resolve()
    source_commit = args.source_commit or tag.commit
    if not SHA_PATTERN.fullmatch(source_commit):
        fail(f"invalid package source commit: {source_commit!r}")
    tree = git_output(repo_root, "rev-parse", f"{tag.commit}^{{tree}}")
    if git_output(repo_root, "rev-parse", f"{source_commit}^{{tree}}") != tree:
        fail("the tested integration tree differs from the tagged release tree")
    reviewed_notes = ""
    if args.candidate_run is not None:
        path = f"releases/{tag.name}.md"
        reviewed_notes = read_tagged_file(repo_root, tag.commit, path).decode("utf-8").strip()
    lock_text = read_tagged_file(repo_root, tag.commit, "Cargo.lock").decode("utf-8")
    locked = package.locked_crates(lock_text)

    output = Path(args.output).resolve()
    output.mkdir(parents=True, exist_ok=True)
    packages = collect_artifacts(
        Path(args.artifacts).resolve(), output, repo_root, tag, source_commit, locked
    )

    sums = "\n".join(
        f"{artifact.sha256}  {artifact.archive.name}" for artifact in packages
    )
    (output / "SHA256SUMS").write_bytes((sums + "\n").encode("utf-8"))
    notes_name = "release-notes.md"
    (output / notes_name).write_text(
        render_notes(tag, packages, locked, reviewed_notes, args.candidate_run, source_commit, tree),
        encoding="utf-8",
    )

    metadata = {
        "tag": tag.name,
        "version": tag.version,
        "title": f"lancedb-c {tag.name}",
        "prerelease": tag.prerelease,
        "tagObject": tag.tag_object,
        "tagType": tag.tag_type,
        "commit": tag.commit,
        "notes": notes_name,
        "assets": [
            name
            for artifact in packages
            for name in (artifact.archive.name, artifact.checksum.name)
        ]
        + ["SHA256SUMS"],
        "packages": [
            {
                "target": artifact.target.name,
                "archive": artifact.archive.name,
                "sha256": artifact.sha256,
            }
            for artifact in packages
        ],
    }
    (output / "release-metadata.json").write_text(
        json.dumps(metadata, indent=2) + "\n", encoding="utf-8"
    )
    print(json.dumps(metadata, indent=2))


def run_gh(args: List[str], check: bool = True) -> subprocess.CompletedProcess:
    command = ["gh", *args]
    completed = subprocess.run(
        command,
        text=True,
        capture_output=True,
        env=os.environ.copy(),
    )
    if check and completed.returncode != 0:
        fail(
            f"gh command failed with exit code {completed.returncode}: "
            f"{' '.join(command)}\n{completed.stderr.strip()}"
        )
    return completed


def github_json(endpoint: str):
    return json.loads(run_gh(["api", endpoint]).stdout)


def find_candidate(repository: str, pull_request: dict, tree: str) -> Candidate:
    # The run records the reviewed head. The artifact names identify the
    # checked integration commit and tree, including across job retries.
    head = pull_request["head"]
    prefix = f"lancedb-c-pr-{pull_request['number']}-{tree}-"
    targets = {target.triple for target in release_targets()}
    runs = github_json(
        f"repos/{repository}/actions/workflows/packages.yml/runs"
        f"?event=pull_request&status=success&head_sha={head['sha']}&per_page=100"
    )
    for run in runs["workflow_runs"]:
        if (
            run["path"] != ".github/workflows/packages.yml"
            or run["event"] != "pull_request"
            or run["conclusion"] != "success"
            or run["head_sha"] != head["sha"]
            or run["head_repository"]["id"] != head["repo"]["id"]
        ):
            continue
        run_id = run["id"]
        artifacts = github_json(
            f"repos/{repository}/actions/runs/{run_id}/artifacts?per_page=100"
        )
        packages = {}
        for artifact in artifacts["artifacts"]:
            name = artifact["name"]
            if artifact["expired"] or not name.startswith(prefix):
                continue
            commit, _, suffix = name[len(prefix):].partition("-")
            target, _, attempt = suffix.rpartition("-")
            if (
                not SHA_PATTERN.fullmatch(commit)
                or target not in targets
                or not re.fullmatch(r"[1-9][0-9]*", attempt)
                or int(attempt) > run["run_attempt"]
            ):
                continue
            by_target = packages.setdefault(commit, {})
            current = (int(attempt), artifact["id"])
            if target not in by_target or current > by_target[target]:
                by_target[target] = current
        for commit, by_target in packages.items():
            if set(by_target) == targets:
                ids = tuple(by_target[target][1] for target in sorted(targets))
                return Candidate(commit, run_id, ids)
    fail(
        f"PR #{pull_request['number']} has no successful package run for tree {tree} "
        "with all five unexpired artifacts"
    )


def resolve_candidate(args: argparse.Namespace) -> None:
    repository = args.repository
    if repository != EXPECTED_REPOSITORY:
        fail(f"release repository is {repository!r}, expected {EXPECTED_REPOSITORY!r}")
    if version_policy.parse_tag(args.tag) is None:
        fail(f"invalid release tag: {args.tag!r}")
    repo_root = Path(args.repo_root)
    head = git_output(repo_root, "rev-parse", "HEAD")
    tag_object, commit = remote_tag_refs(args.tag, f"https://github.com/{repository}.git")
    tag = parse_release_tag(args.tag, tag_object, commit, head)
    git_output(repo_root, "merge-base", "--is-ancestor", head, "origin/main")
    if not tag.prerelease:
        if tag.tag_type != "annotated":
            fail(f"stable release {tag.name} requires a signed annotated tag")
        annotation = github_json(f"repos/{repository}/git/tags/{tag.tag_object}")
        if (
            annotation["tag"] != tag.name
            or annotation["object"]["type"] != "commit"
            or annotation["object"]["sha"] != commit
            or not annotation["verification"]["verified"]
        ):
            fail(f"stable release {tag.name} requires a verified signature on its tag")

    landed = github_json(f"repos/{repository}/git/commits/{commit}")
    if len(landed["parents"]) != 1 or not landed["verification"]["verified"]:
        fail("the release tag must point to a signed squash commit on main")
    parent = landed["parents"][0]["sha"]
    if planned_tag(repo_root, parent, commit) != tag.name:
        fail(f"{tag.name} does not match the release notes added by {commit}")

    pull_requests = github_json(f"repos/{repository}/commits/{commit}/pulls")
    matches = [
        pr for pr in pull_requests
        if pr["merged_at"] and pr["merge_commit_sha"] == commit
        and pr["base"]["ref"] == "main"
        and pr["base"]["repo"]["full_name"] == repository
    ]
    if len(matches) != 1:
        fail(f"expected one PR squash-merged into main at {commit}")
    pull_request = matches[0]
    tree = landed["tree"]["sha"]
    candidate = find_candidate(repository, pull_request, tree)
    # The integration ref can disappear after merge. GitHub still serves the
    # exact commit by SHA, so validate the actual object and its reviewed parent.
    git_output(repo_root, "fetch", "--no-tags", "origin", candidate.commit)
    if git_output(repo_root, "rev-parse", f"{candidate.commit}^2") != pull_request["head"]["sha"]:
        fail("the tested integration commit does not contain the reviewed PR head")
    if git_output(repo_root, "rev-parse", f"{candidate.commit}^{{tree}}") != tree:
        fail("the tested integration tree differs from the tagged release tree")
    values = {
        "tag-object": tag.tag_object,
        "tag-commit": commit,
        "source-commit": candidate.commit,
        "run-id": str(candidate.run_id),
        "artifact-ids": ",".join(str(asset) for asset in candidate.artifact_ids),
    }
    set_github_output(args.github_output, values)
    print(f"Promote package run {candidate.run_id} for PR #{pull_request['number']} at tree {tree}")


def view_release(tag: str, repository: str) -> Optional[dict]:
    completed = run_gh(
        [
            "release",
            "view",
            tag,
            "--repo",
            repository,
            "--json",
            "databaseId,isDraft,isPrerelease,assets,tagName,url",
        ],
        check=False,
    )
    if completed.returncode != 0:
        message = (completed.stdout + completed.stderr).lower()
        if "release not found" in message or "http 404" in message:
            return None
        fail(
            f"could not read release {tag}: {completed.stderr.strip()}"
        )
    return json.loads(completed.stdout)


def load_metadata(path: Path) -> dict:
    if not path.is_file():
        fail(f"missing release metadata: {path}")
    metadata = json.loads(path.read_text(encoding="utf-8"))
    for key in (
        "tag",
        "title",
        "prerelease",
        "tagObject",
        "tagType",
        "commit",
        "notes",
        "assets",
    ):
        if key not in metadata:
            fail(f"release metadata is missing {key}")
    if not isinstance(metadata["prerelease"], bool):
        fail("release metadata has a non-boolean prerelease flag")
    if metadata["tagType"] not in ("annotated", "lightweight"):
        fail("release metadata has an invalid tag type")
    if not isinstance(metadata["title"], str) or "\n" in metadata["title"]:
        fail("release metadata has an invalid title")
    try:
        expected_version = version_policy.validate_tag(metadata["tag"])
    except ValueError as error:
        fail(str(error))
    if metadata.get("version") != expected_version:
        fail("release metadata version does not match its tag")
    if metadata["prerelease"] != (not version_policy.is_stable(expected_version)):
        fail("release metadata prerelease flag disagrees with its tag")
    for label in ("tagObject", "commit"):
        if not isinstance(metadata[label], str) or not SHA_PATTERN.fullmatch(
            metadata[label]
        ):
            fail(f"release metadata has an invalid {label}")
    notes = metadata["notes"]
    if not isinstance(notes, str) or Path(notes).name != notes or not notes.endswith(
        ".md"
    ):
        fail("release metadata has an invalid notes path")
    assets = metadata["assets"]
    if not isinstance(assets, list) or not assets or len(set(assets)) != len(assets):
        fail("release metadata has invalid asset names")
    if not all(
        isinstance(name, str) and "/" not in name and ".." not in name
        for name in assets
    ):
        fail("release metadata has invalid asset names")

    packages = metadata.get("packages")
    if not isinstance(packages, list) or len(packages) != len(RELEASE_TARGETS):
        fail("release metadata has the wrong package count")
    expected_assets = set()
    seen_targets = set()
    for entry in packages:
        if not isinstance(entry, dict):
            fail("release metadata has an invalid package entry")
        target_name = entry.get("target")
        archive = entry.get("archive")
        digest = entry.get("sha256")
        if target_name not in RELEASE_TARGETS or target_name in seen_targets:
            fail(f"release metadata has an invalid target: {target_name!r}")
        if archive != f"{package.PACKAGE_NAME}-{metadata['commit']}-{target_name}.tar.gz":
            fail(f"release metadata has an invalid archive: {archive!r}")
        if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
            fail(f"release metadata has an invalid checksum for {target_name}")
        seen_targets.add(target_name)
        expected_assets.add(archive)
        expected_assets.add(f"{archive}.sha256")
    expected_assets.add("SHA256SUMS")
    if set(assets) != expected_assets:
        fail("release metadata assets do not match its packages")
    return metadata


def verify_output(metadata: dict, metadata_path: Path) -> List[ReleaseAsset]:
    output = metadata_path.parent
    expected = set(metadata["assets"])
    actual = {
        path.name
        for path in output.iterdir()
        if path.is_file()
        and (path.suffix in (".gz", ".sha256") or path.name == "SHA256SUMS")
    }
    if actual != expected:
        missing = sorted(expected - actual)
        extra = sorted(actual - expected)
        fail(f"prepared release assets differ; missing={missing}, extra={extra}")
    expected_sums = [
        f"{entry['sha256']}  {entry['archive']}" for entry in metadata["packages"]
    ]
    actual_sums = (output / "SHA256SUMS").read_text(encoding="utf-8").splitlines()
    if actual_sums != expected_sums:
        fail("prepared SHA256SUMS does not match the package metadata")

    digests: Dict[str, str] = {}
    for package_entry in metadata["packages"]:
        archive = output / package_entry["archive"]
        checksum = output / f"{package_entry['archive']}.sha256"
        digest = package.verify_archive_checksum(archive, checksum)
        if digest != package_entry["sha256"]:
            fail(f"prepared checksum mismatch for {archive.name}")
        digests[archive.name] = digest
        digests[checksum.name] = package.sha256_file(checksum)
    digests["SHA256SUMS"] = package.sha256_file(output / "SHA256SUMS")
    if set(digests) != expected:
        fail("prepared asset digests do not match the metadata")
    return [
        ReleaseAsset(name, output / name, digests[name]) for name in metadata["assets"]
    ]


def normalized_asset_digest(asset: dict) -> Optional[str]:
    digest = asset.get("digest")
    if not isinstance(digest, str):
        return None
    if digest.startswith("sha256:"):
        digest = digest.removeprefix("sha256:")
    return digest if re.fullmatch(r"[0-9a-f]{64}", digest) else None


def check_release_assets(
    release: dict, expected: Dict[str, str], require_all: bool
) -> set:
    present = set()
    for asset in release.get("assets", []):
        name = asset.get("name")
        if not isinstance(name, str):
            fail("release contains an asset without a name")
        if name in present:
            fail(f"release contains duplicate asset: {name}")
        if name not in expected:
            fail(f"release contains unexpected asset: {name}")
        state = asset.get("state")
        if state == "starter":
            fail(
                f"release asset {name} is an empty starter left by an interrupted "
                f"upload; remove only that placeholder from draft "
                f"{release.get('tagName')!r} (release {release.get('databaseId')!r}) "
                "before retrying, then leave the other draft assets in place"
            )
        if state != "uploaded":
            fail(f"release asset {name} is in state {state!r}, not 'uploaded'")
        digest = normalized_asset_digest(asset)
        if digest is None:
            fail(f"cannot verify the existing digest of release asset {name}")
        if digest != expected[name]:
            fail(f"release asset digest mismatch for {name}: {digest} != {expected[name]}")
        present.add(name)
    if require_all and present != set(expected):
        fail(
            "release is missing prepared assets: "
            + ", ".join(sorted(set(expected) - present))
        )
    return present


def check_release_identity(
    release: dict, metadata: dict, release_id: Optional[int]
) -> None:
    if release.get("tagName") != metadata["tag"]:
        fail(f"release tag name changed: {release.get('tagName')!r}")
    if release_id is not None and release.get("databaseId") != release_id:
        fail(
            "release identity changed: "
            f"{release.get('databaseId')!r} != {release_id!r}"
        )


def refresh_draft(
    metadata: dict,
    repository: str,
    expected: Dict[str, str],
    release_id: int,
    require_all: bool,
) -> tuple:
    release = view_release(metadata["tag"], repository)
    if release is None:
        fail(f"release {metadata['tag']} disappeared")
    check_release_identity(release, metadata, release_id)
    if not release.get("isDraft"):
        fail(f"release {metadata['tag']} became public")
    return release, check_release_assets(release, expected, require_all)


def ensure_release(
    metadata: dict, repository: str, remote: str, notes_file: Path
) -> dict:
    tag = metadata["tag"]
    existing = view_release(tag, repository)
    if existing is None:
        # Check the exact ref immediately before the first release write.
        verify_remote_tag(metadata, remote)
        command = [
            "release",
            "create",
            tag,
            "--repo",
            repository,
            "--verify-tag",
            "--draft",
            "--title",
            metadata["title"],
            "--notes-file",
            str(notes_file),
        ]
        if metadata["prerelease"]:
            command.append("--prerelease")
        run_gh(command)
        existing = view_release(tag, repository)
        if existing is None:
            fail(f"release {tag} was not created")
        check_release_identity(existing, metadata, None)
        if not existing.get("isDraft"):
            fail(f"release {tag} was created public")
        return existing

    check_release_identity(existing, metadata, None)
    return existing


def verify_public_release(
    release: dict, metadata: dict, expected: Dict[str, str], remote: str, release_id: int
) -> None:
    check_release_identity(release, metadata, release_id)
    if release.get("isDraft"):
        fail(f"release {metadata['tag']} was not published")
    if release.get("isPrerelease") != metadata["prerelease"]:
        fail(f"release {metadata['tag']} has the wrong prerelease flag")
    check_release_assets(release, expected, True)
    verify_remote_tag(metadata, remote)
    print(release.get("url", ""))


def publish(args: argparse.Namespace) -> None:
    metadata_path = Path(args.metadata).resolve()
    metadata = load_metadata(metadata_path)

    repository = args.repository
    if repository != EXPECTED_REPOSITORY:
        fail(
            f"release repository is {repository!r}, expected {EXPECTED_REPOSITORY!r}"
        )
    remote = args.remote or f"https://github.com/{repository}.git"

    assets = verify_output(metadata, metadata_path)
    expected = {asset.name: asset.sha256 for asset in assets}
    notes_file = metadata_path.parent / metadata["notes"]
    release = ensure_release(metadata, repository, remote, notes_file)
    release_id = release.get("databaseId")
    if not isinstance(release_id, int):
        fail("release has no numeric database id")
    if not release.get("isDraft"):
        verify_public_release(release, metadata, expected, remote, release_id)
        return

    release, _ = refresh_draft(metadata, repository, expected, release_id, False)
    verify_remote_tag(metadata, remote)
    release, _ = refresh_draft(metadata, repository, expected, release_id, False)
    run_gh(
        [
            "release",
            "edit",
            metadata["tag"],
            "--repo",
            repository,
            "--title",
            metadata["title"],
            "--notes-file",
            str(notes_file),
            "--prerelease" if metadata["prerelease"] else "--prerelease=false",
        ]
    )
    release, present = refresh_draft(metadata, repository, expected, release_id, False)

    missing = [
        asset for asset in assets if asset.name not in present
    ]
    if missing:
        verify_remote_tag(metadata, remote)
        release, present = refresh_draft(metadata, repository, expected, release_id, False)
        run_gh(
            [
                "release",
                "upload",
                metadata["tag"],
                "--repo",
                repository,
                *[str(asset.path) for asset in missing],
            ]
        )
        release, present = refresh_draft(metadata, repository, expected, release_id, True)
    else:
        release, present = refresh_draft(metadata, repository, expected, release_id, True)

    verify_remote_tag(metadata, remote)
    release, present = refresh_draft(metadata, repository, expected, release_id, True)
    run_gh(
        [
            "release",
            "edit",
            metadata["tag"],
            "--repo",
            repository,
            "--draft=false",
            "--latest=false" if metadata["prerelease"] else "--latest",
        ]
    )
    release = view_release(metadata["tag"], repository)
    if release is None:
        fail(f"release {metadata['tag']} disappeared after publication")
    verify_public_release(release, metadata, expected, remote, release_id)


def parse_args(argv: List[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    candidate_parser = subparsers.add_parser("candidate", help="resolve PR package inputs")
    candidate_parser.add_argument("--pr-head", required=True)
    candidate_parser.add_argument("--repo-root", default=".")
    candidate_parser.add_argument("--github-output", required=True)

    resolve_parser = subparsers.add_parser("resolve", help="locate the tested release PR packages")
    resolve_parser.add_argument("--tag", required=True)
    resolve_parser.add_argument("--repository", required=True)
    resolve_parser.add_argument("--repo-root", default=".")
    resolve_parser.add_argument("--github-output", required=True)

    prepare_parser = subparsers.add_parser("prepare")
    prepare_parser.add_argument("--tag", required=True)
    prepare_parser.add_argument("--tag-object", required=True)
    prepare_parser.add_argument("--tag-commit", required=True)
    prepare_parser.add_argument("--head-commit", required=True)
    prepare_parser.add_argument("--source-commit")
    prepare_parser.add_argument("--candidate-run", type=int)
    prepare_parser.add_argument("--repo-root", default=".")
    prepare_parser.add_argument("--artifacts", required=True)
    prepare_parser.add_argument("--output", required=True)

    publish_parser = subparsers.add_parser("publish")
    publish_parser.add_argument("--metadata", required=True)
    publish_parser.add_argument("--repository", required=True)
    publish_parser.add_argument(
        "--remote",
        help="git remote URL to verify; defaults to the exact GitHub repository",
    )
    return parser.parse_args(argv)


def main(argv: List[str]) -> int:
    args = parse_args(argv)
    if args.command == "candidate":
        candidate_inputs(args)
    elif args.command == "resolve":
        resolve_candidate(args)
    elif args.command == "prepare":
        prepare(args)
    else:
        publish(args)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
