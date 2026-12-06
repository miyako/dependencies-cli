# Compatibility matrix (work in progress)

Reference: [miyako/4D `v1` dependencies action](https://github.com/miyako/4D/tree/v1/.github/actions/dependencies).
The reference was inspected on 2026-12-06 at commit
`f4aa7338a42fd239db4776e86b3061e309edc32e`. These tests cover only the stated
cases; none establishes overall compatibility.

**Maintainer decision:** the specification lists token precedence as CLI token,
environment, then token file. The reference gives an explicit token file
precedence over the environment. The user chose CLI token, explicitly supplied
token file, then environment; an explicit empty file token does not fall back.

**Maintainer decision:** §4.4 lists a missing manifest as an exit-2 error, but
the reference treats a missing `dependencies.json` as an empty dependency set.
The user chose the reference behavior.

| Behaviour | Reference code and test | Rust evidence / status |
|---|---|---|
| Empty or malformed primary manifest | `Manager.declarations`, `load_manifest`, `manifest_dependencies`; `test_wrongly_shaped_manifest_is_a_usage_error`, `test_manifest_without_dependencies_is_valid` | `manifest::tests::rejects_wrong_top_level_shapes`, `missing_manifest_is_empty_and_bom_is_accepted` |
| Nearest environment overrides only declared names; string is a local path | `find_environment`, `Manager.declarations`; `test_environment4d_only_declaration_is_ignored`, `test_environment4d_string_entry_is_still_a_path` | `tests/cli.rs::list_applies_nearest_environment_without_claiming_resolution`; `project::tests::environment_local_path_base_and_nested_local_cycles_match_reference` |
| Ranges and numeric tags | `_partial`, `_comparator`, `parse_range`, `_semver`, `satisfies`; `Versions.test_ranges`, `test_r_tags_never_match_ranges` | `resolver::tests::range_operators_match_reference_examples`, `wildcard_tilde_and_spaced_comparators_match_reference`, `r_tags_never_satisfy_semver_ranges`; differential coverage pending |
| Runtime 4D anchors | `runtime_anchor`, `anchor_pick`; `Versions.test_anchor`, `test_runtime_anchor` | `resolver::tests::reference_anchor_selection_and_runtime_versions` |
| GitLab default highest, GitHub default latest | `classify`; `Versions.test_classify_lock_versions`, `GitLabSupport.test_versions_resolve_as_in_4d` | `resolver::tests::classify_matches_provider_specific_reference_rules`; provider implementation pending |
| ZIP package shape and traversal rejection | `safe_extract`, `package_form`; `Extraction.test_unwraps_4dbase`, `test_rejects_traversal_and_symlink` | `archive::tests::unwraps_and_accepts_wrapped_component`, `rejects_traversal`, `rejects_nonportable_duplicate_and_colliding_paths`; full hostile archive suite pending |
| Graph order, precedence, conflicts and cycles | `Manager.resolve_all`, `combined_release`, `disable`; C6/F/L/T/V/A/M/G/Y test families | In-memory tests cover precedence, re-resolution, conflicts and cycles; opt-in `tests/differential.rs` compares selected tags, conflict outcomes and disabled parent counts against the reference `COMBINATIONS` and `SEQUENCES` fixture matrices. Lock-version and full graph differential coverage remain pending. |
| GitHub release selection, auth, pagination and nested manifests | `GitHub` and `Manager.materialise`; D/W test families | Provider unit tests cover pagination, URL encoding, child authentication, redirect credential stripping, and asset integrity; `project::tests::resolves_transitive_graph_and_rejects_missing_assets_without_downloads`; full D/W cases pending |
| GitLab runtime gate, assets and non-recursion | `GitLab`, `Manager.gitlab_support`; GL/H/M/K tests | Provider unit tests cover runtime gate, latest/highest, nested groups, first link, no recursion and token scope; `project::tests::remote_local_paths_are_not_followed_and_gitlab_runtime_is_gated`; full GL/H/M/K cases pending |
| Receipts, cache and safe installation | `archived`, `file_lock`, `safe_extract`; D/D5/D10/D11 test families | Content-addressed cache, receipt verification, per-component transaction and recovery tests exist; install integration and offline pins pending |
| Components destination and naming | No equivalent installer in reference; specification §17.6 | macOS arm64 tool4d 21.0 build 21.100422 loaded five compiled reference Probe components, including transitive `4D SVG`, after installation by this CLI into dependency-key `.4dbase` directories. An existing unmanaged `hash.4dbase` was preserved and loaded. Bare directory names loaded none, and repository-name `.4dbase` directories also loaded all. Windows and interpreted packages remain untested. |

The macOS experiment used the official `21.x/21.0/latest/mac/tool4d_arm64.tar.xz`
archive (SHA-256 `4a7ef4b26091bf77761956f9b939c83f441902ce77c25952e0eda18a36497b07`)
and the reference Probe fixture. Components were populated from the reference
fetcher's verified cache. tool4d exited successfully and its probe reported
`hash`, `tcp`, `workers`, `4D Widgets`, and `4D SVG` as loaded; it also logged
that the manifest dependencies could not be fetched in the isolated profile.
The native CLI was also run on an isolated fresh Probe with a `.4DProject`
argument; `verify` passed, a second offline install reused all five receipt
pins, and a missing installed component was restored from its verified cache.

The Components target differs from the reference cache. The specification's
open questions about folder naming, runtime behavior, and 4D loading require
real runtime evidence; this scaffold does not assert answers.
