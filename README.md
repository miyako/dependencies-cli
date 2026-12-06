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

Only `list` without `--resolved` currently reads the primary declarations and
nearest environment overrides. It does not resolve dependencies; its JSON
report sets `complete` to `false`.

All other commands, including the default `install`, deliberately fail without
changing project files. GitHub/GitLab resolution, transactional installation,
offline caching, receipt verification, release workflows, and real tool4d
compatibility are not complete. The archive, provider and receipt modules are
experimental and must not be used as a production installer.

An in-memory graph core covers a subset of the reference's precedence,
conflict and cycle behavior. It is not connected to the CLI.

The experimental provider transport rejects non-public destinations and pins
validated DNS results to prevent redirects from reaching private addresses. It
does not use proxy environment variables; proxy support needs a safe design.