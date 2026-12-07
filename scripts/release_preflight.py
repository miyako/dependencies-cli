#!/usr/bin/env python3
"""Resolve and validate the versioned source for a manually dispatched release."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys


VERSION_PATTERN = re.compile(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\Z")
REPOSITORY_PATTERN = re.compile(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_-]+\Z")
SHA_PATTERN = re.compile(r"(?:[0-9a-f]{40}|[0-9a-f]{64})\Z")
HTTP_STATUS_PATTERN = re.compile(r"HTTP/[0-9.]+ ([0-9]{3})")


def git(root, *arguments):
    return subprocess.run(
        ["git", *arguments],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
    ).stdout.strip()


def release_tag(version):
    if not VERSION_PATTERN.fullmatch(version):
        raise ValueError("Cargo package version must be stable MAJOR.MINOR.PATCH")
    return "v" + version


def version_tuple(version):
    return tuple(int(part) for part in version.split("."))


def validate_release_history(version, tags):
    tagged_versions = [
        item
        for item in (tag_name.removeprefix("v") for tag_name in tags)
        if VERSION_PATTERN.fullmatch(item)
    ]
    latest = max(tagged_versions, key=version_tuple, default=None)
    if latest and version_tuple(version) < version_tuple(latest):
        raise ValueError("Cargo package version is older than release history; run Bump version first")
    if latest == version and "v" + version not in tags:
        raise ValueError(f"Cargo package version already exists in release history: {version}")


def api_status(repository, resource):
    result = subprocess.run(
        ["gh", "api", "--include", f"repos/{repository}/{resource}"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    statuses = HTTP_STATUS_PATTERN.findall(result.stdout)
    if len(statuses) != 1:
        raise RuntimeError(f"GitHub API did not return an HTTP status for {resource}")
    status = int(statuses[0])
    if status == 404 and result.returncode == 1:
        return False
    if status == 200 and result.returncode == 0:
        return True
    raise RuntimeError(f"cannot establish release availability for {resource} (HTTP {status})")


def package_version(root):
    metadata = subprocess.run(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
    )
    packages = json.loads(metadata.stdout)["packages"]
    versions = [package["version"] for package in packages if package["name"] == "dependencies-cli"]
    if len(versions) != 1:
        raise ValueError("Cargo metadata must contain exactly one dependencies-cli package")
    return versions[0]


def preflight(root, repository, env=None):
    env = os.environ if env is None else env
    if env.get("GITHUB_EVENT_NAME") != "workflow_dispatch" or env.get("GITHUB_REF") != "refs/heads/main":
        raise ValueError("Build must be manually dispatched on main")
    if not REPOSITORY_PATTERN.fullmatch(repository):
        raise ValueError("invalid GitHub repository identity")
    revision = env.get("GITHUB_SHA", "")
    if not SHA_PATTERN.fullmatch(revision):
        raise ValueError("dispatch requires a full normalized source SHA")
    if git(root, "rev-parse", "HEAD") != revision:
        raise ValueError("checkout must match the immutable dispatch SHA")
    if git(root, "status", "--porcelain", "--untracked-files=all"):
        raise ValueError("release source checkout must be clean")

    git(root, "fetch", "--no-tags", "origin", "+refs/heads/main:refs/remotes/origin/main")
    git(root, "merge-base", "--is-ancestor", revision, "refs/remotes/origin/main")

    version = package_version(root)
    tag = release_tag(version)
    tags = git(root, "tag", "--list").splitlines()
    validate_release_history(version, tags)
    if api_status(repository, f"releases/tags/{tag}"):
        raise ValueError(f"GitHub release already exists: {tag}")
    if api_status(repository, f"git/ref/tags/{tag}"):
        git(root, "fetch", "--no-tags", "origin", f"refs/tags/{tag}:refs/tags/{tag}")
        if git(root, "rev-parse", f"refs/tags/{tag}^{{commit}}") != revision:
            raise ValueError(f"existing release tag points to a different commit: {tag}")
    return {"tag": tag, "version": version, "sha": revision}


def main():
    if len(sys.argv) != 3:
        raise SystemExit("usage: release_preflight.py ROOT OWNER/REPOSITORY")
    try:
        result = preflight(Path(sys.argv[1]), sys.argv[2])
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            for name, value in result.items():
                output.write(f"{name}={value}\n")
    except (OSError, RuntimeError, ValueError, subprocess.CalledProcessError) as error:
        print(f"release preflight: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
