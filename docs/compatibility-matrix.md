# Compatibility matrix (work in progress)

Reference: [miyako/4D `v1` dependencies action](https://github.com/miyako/4D/tree/v1/.github/actions/dependencies).
The reference was inspected on 2026-12-06 at commit
`f4aa7338a42fd239db4776e86b3061e309edc32e`. These tests cover only the stated
cases; none establishes overall compatibility.

| Behaviour | Reference code and test | Rust evidence / status |
|---|---|---|
| Empty or malformed primary manifest | `Manager.declarations`, `load_manifest`, `manifest_dependencies`; `test_wrongly_shaped_manifest_is_a_usage_error`, `test_manifest_without_dependencies_is_valid` | `manifest::tests::rejects_wrong_top_level_shapes`, `missing_manifest_is_empty_and_bom_is_accepted` |
| Nearest environment overrides only declared names; string is a local path | `find_environment`, `Manager.declarations`; `test_environment4d_only_declaration_is_ignored`, `test_environment4d_string_entry_is_still_a_path` | `tests/cli.rs::list_applies_nearest_environment_without_claiming_resolution`; `project::tests::environment_local_path_base_and_nested_local_cycles_match_reference` |
| Ranges and numeric tags | `_partial`, `_comparator`, `parse_range`, `_semver`, `satisfies`; `Versions.test_ranges`, `test_r_tags_never_match_ranges` | `resolver::tests::range_operators_match_reference_examples`, `wildcard_tilde_and_spaced_comparators_match_reference`, `r_tags_never_satisfy_semver_ranges`; differential coverage pending |
| Runtime 4D anchors | `runtime_anchor`, `anchor_pick`; `Versions.test_anchor`, `test_runtime_anchor` | `resolver::tests::reference_anchor_selection_and_runtime_versions` |
| GitLab default highest, GitHub default latest | `classify`; `Versions.test_classify_lock_versions`, `GitLabSupport.test_versions_resolve_as_in_4d` | `resolver::tests::classify_matches_provider_specific_reference_rules`; provider implementation pending |
| ZIP package shape and traversal rejection | `safe_extract`, `package_form`; `Extraction.test_unwraps_4dbase`, `test_rejects_traversal_and_symlink` | `archive::tests::unwraps_and_accepts_wrapped_component`, `rejects_traversal`, `rejects_nonportable_duplicate_and_colliding_paths`; full hostile archive suite pending |
| Graph order, precedence, conflicts and cycles | `Manager.resolve_all`, `combined_release`, `disable`; C6/F/L/T/V/A/M/G/Y test families | In-memory core: `graph::tests::compatible_secondary_ranges_restart_and_follow_final_tag_children`, `conflicting_secondary_tags_keep_first_and_disable_declarers`, `direct_declaration_wins_and_cycles_terminate`; full case families and integration pending |
| GitHub release selection, auth, pagination and nested manifests | `GitHub` and `Manager.materialise`; D/W test families | Provider unit tests cover pagination, URL encoding, child authentication, redirect credential stripping, and asset integrity; `project::tests::resolves_transitive_graph_and_rejects_missing_assets_without_downloads`; full D/W cases pending |
| GitLab runtime gate, assets and non-recursion | `GitLab`, `Manager.gitlab_support`; GL/H/M/K tests | Provider unit tests cover runtime gate, latest/highest, nested groups, first link, no recursion and token scope; `project::tests::remote_local_paths_are_not_followed_and_gitlab_runtime_is_gated`; full GL/H/M/K cases pending |
| Receipts, cache and safe installation | `archived`, `file_lock`, `safe_extract`; D/D5/D10/D11 test families | Receipt/cache/installer semantics incomplete; CLI operations disabled |
| Components destination and naming | No equivalent installer in reference; specification §17.6 | Real tool4d test on macOS and Windows required; not yet performed |

The Components target differs from the reference cache. The specification's
open questions about folder naming, runtime behavior, and 4D loading require
real runtime evidence; this scaffold does not assert answers.
