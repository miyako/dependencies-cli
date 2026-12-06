# dependencies-cli

Work in progress: macOS installation has been exercised with tool4d; Windows,
Linux, and full reference parity are not yet validated. Do not use this
experimental tool to prepare production projects.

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

The experimental provider transport rejects non-public destinations and pins
validated DNS results to prevent redirects from reaching private addresses. It
does not use proxy environment variables; proxy support needs a safe design.