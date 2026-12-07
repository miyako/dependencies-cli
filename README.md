# dependencies-cli

Work in progress: macOS installation has been exercised with tool4d; Windows,
Linux, and full reference parity are not yet validated. Do not use this
experimental tool to prepare production projects.
Installer, cache and report writes are anchored to open directory handles.
Concurrent changes to managed content can require manual transaction recovery;
do not treat a directory writable by untrusted processes as a security boundary.

## Commands

```text
dependencies-cli [OPTIONS] <PROJECT>
dependencies-cli install [OPTIONS] <PROJECT>
dependencies-cli check [OPTIONS] <PROJECT>
dependencies-cli list [OPTIONS] <PROJECT>
dependencies-cli verify [OPTIONS] <PROJECT>
dependencies-cli clean-cache [OPTIONS]
```

`list` reads the primary declarations and nearest environment overrides.
`check` and `list --resolved` resolve remote and local dependency metadata
without downloading archives or writing project files. `list` without
`--resolved` does not resolve dependencies; its JSON report sets `complete`
to `false`. Offline resolution uses verified receipt pins and cached metadata;
missing or invalid pins are reported as incomplete.

`verify` checks receipt-owned trees without networking, and `clean-cache`
removes only marked, content-addressed cache entries. `install` places remote
components side by side, preserves unmanaged components unless `--force` is
given, and journals each replacement. `--no-lock` leaves the receipt unchanged;
future runs cannot treat newly installed folders as managed. `--dry-run` performs
a read-only check. `--update` ignores existing pins. On platforms without
tool4d layout evidence, installation requires `--experimental-components-layout`.

Credentials are chosen in this order: explicit `--github-token` or
`--gitlab-token`, explicitly supplied JSON token file (`--github-token-file`,
`--token-file`, or `--gitlab-token-file`), then the corresponding
`DEPENDENCIES_GITHUB_TOKEN` or `DEPENDENCIES_GITLAB_TOKEN` environment variable.
The token file format is `{"token":"..."}`. Tokens are never included in
reports.

The graph core covers a subset of the reference's precedence, conflict and
cycle behavior; full differential testing remains outstanding.

The experimental provider transport rejects non-public destinations, pins
validated DNS results, and does not use proxy environment variables.
Archive extraction rejects expansion above 1,000:1, with a 1 MiB grace for small
entries and archives, in addition to the size and entry limits.

## CI

```sh
dependencies-cli install --json ./MyProject
tool4d --project=./MyProject/Project/MyProject.4DProject
```

For CI on a platform without a verified Components layout, installation is
disabled unless explicitly enabled with `--experimental-components-layout`.
`--runtime-version` supplies the target version; alternatively,
`--runtime-path /path/to/tool4d` queries `--version`. An explicit version takes
precedence. `--report-file` atomically writes the JSON report and cannot be
combined with `--dry-run`.

The receipt is `Components/.dependencies-cli.json`, not 4D's dependency lock.
Use `dependencies-cli verify PROJECT` to check managed trees. Cache cleanup is
separate: `dependencies-cli clean-cache --dry-run` previews removal and
`dependencies-cli clean-cache --yes` removes only recognized archives from the
marked user cache.

## Release automation

`build.yml` runs CI tests and builds macOS universal, Windows x64/arm64 and static
Linux x64/arm64 artifacts. It runs the reference resolver matrix and pinned
tool4d smoke tests on macOS and Windows. `bump.yml` opens a reviewable version
bump PR without publishing. Enable **Allow GitHub Actions to create and approve
pull requests** in the repository's Actions workflow permissions. A retry reuses
an existing branch only when its version files exactly match the proposed bump
and it contains no unrelated changes; it reuses an open PR or creates the missing
one without overwriting the branch. Conflicting branches and closed PRs fail
explicitly. `release.yml` is the manually dispatched **Build** workflow: it
derives the `vMAJOR.MINOR.PATCH` tag from `Cargo.toml`, so no tag input is
needed. It only accepts a clean main-branch source, rejects existing releases
and tags pointing elsewhere, and creates the tag only after all build/smoke
jobs, Apple notarization, verification, packaging, and checksum checks pass.
Runs are serialized and never cancel an in-progress publication. The
token-using tool4d smoke job is skipped for pull requests from forks; release
runs do not skip it.
macOS and Windows installations are enabled after the real tool4d smoke
coverage. Linux installations remain experimental and require
`--experimental-components-layout`; release checks that opt-in path without
claiming tool4d compatibility on Linux.

Configure these Actions secrets before releasing:

| Secret | Value |
| --- | --- |
| `APPLE_DEVELOPER_ID_CERTIFICATE` | Base64-encoded Developer ID Application `.p12` |
| `APPLE_DEVELOPER_ID_CERTIFICATE_PASSWORD` | Password for the `.p12` |
| `KEYCHAIN_PASSWORD` | Password for the temporary CI keychain |
| `NOTARYTOOL_APPLE_ID` | Apple ID for notarization |
| `NOTARYTOOL_PASSWORD` | Apple app-specific password |
| `NOTARYTOOL_TEAM_ID` | Apple Developer team ID |

The workflow signs the universal executable with hardened runtime, notarizes
the distribution ZIP, and verifies the extracted executable, both
architectures, and their code hashes against Apple's notarization ticket.
Apple does not support stapling tickets to ZIP files or
standalone binaries; Gatekeeper can retrieve the ticket online. Signing,
notarization, Linux musl builds and Windows tool4d execution still require
successful CI runs before release.