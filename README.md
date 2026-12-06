# dependencies-cli

Work in progress: this repository is not yet a usable dependency installer.
Do not use it to prepare production projects.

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
to `false`. Offline pins and metadata are not implemented, so offline checks
report remote dependencies as incomplete.

`verify` checks receipt-owned trees without networking, and `clean-cache`
removes only marked, content-addressed cache entries. The default `install`
still deliberately fails without changing project files. Installation
integration, offline pins, release workflows, full parity, and cross-platform
tool4d compatibility are not complete. The installer module is experimental
and must not be used as a production installer.

The graph core covers a subset of the reference's precedence, conflict and
cycle behavior; full differential testing remains outstanding.

The experimental provider transport rejects non-public destinations and pins
validated DNS results to prevent redirects from reaching private addresses. It
does not use proxy environment variables; proxy support needs a safe design.