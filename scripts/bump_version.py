"""Commit a Cargo version bump directly to the selected branch; publishing is a separate workflow."""
import datetime
import re
import sys
from pathlib import Path


def bump(root, current, increment):
    match = re.fullmatch(r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)", current)
    if not match or increment not in {"major", "minor", "patch"}:
        raise ValueError("expected a stable semantic version and major, minor or patch")
    major, minor, patch = (int(value) for value in match.groups())
    if increment == "major":
        major, minor, patch = major + 1, 0, 0
    elif increment == "minor":
        minor, patch = minor + 1, 0
    else:
        patch += 1
    version = f"{major}.{minor}.{patch}"

    manifest_path = root / "Cargo.toml"
    manifest = manifest_path.read_text(encoding="utf-8")
    section = re.search(r"(?ms)^\[package\][ \t]*\n(.*?)(?=^\[|\Z)", manifest)
    if section is None:
        raise ValueError("Cargo.toml has no package section")
    updated, count = re.subn(r'^version[ \t]*=[ \t]*"([^"]+)"[ \t]*$', f'version = "{version}"', section.group(1), flags=re.MULTILINE)
    if count != 1 or not re.search(rf'^version[ \t]*=[ \t]*"{re.escape(current)}"[ \t]*$', section.group(1), re.MULTILINE):
        raise ValueError("Cargo.toml package version does not match cargo metadata")
    manifest = manifest[:section.start(1)] + updated + manifest[section.end(1):]

    changelog_path = root / "CHANGELOG.md"
    changelog = changelog_path.read_text(encoding="utf-8")
    header = "# Changelog\n"
    if not changelog.startswith(header):
        raise ValueError("CHANGELOG.md must begin with '# Changelog'")
    if re.search(rf"(?m)^## \[{re.escape(version)}\]", changelog):
        raise ValueError("changelog already contains the new version")
    entry = f"\n## [{version}] - {datetime.date.today().isoformat()}\n\n### Changed\n\n- Prepared version {version}.\n"
    changelog = header + entry + changelog[len(header):]
    manifest_path.write_text(manifest, encoding="utf-8")
    changelog_path.write_text(changelog, encoding="utf-8")
    return version


if __name__ == "__main__":
    if len(sys.argv) != 4:
        raise SystemExit("usage: bump_version.py ROOT CURRENT_VERSION major|minor|patch")
    try:
        print(bump(Path(sys.argv[1]), sys.argv[2], sys.argv[3]))
    except (OSError, ValueError) as error:
        raise SystemExit(str(error))
