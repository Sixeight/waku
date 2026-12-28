use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use git_waku::config::Config;
use git_waku::git::expected_upstream_ref;
use git_waku::worktree::{resolve_from_list, worktree_path_with_config};
use proptest::prelude::*;

fn branch_segment() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9._-]{1,12}"
}

fn worktree_entry_strategy() -> impl Strategy<Value = (String, Option<String>)> {
    (
        branch_segment(),
        branch_segment(),
        prop::option::of(branch_segment()),
    )
        .prop_map(|(parent, dir, branch)| (format!("/wt/{parent}/{dir}"), branch))
}

proptest! {
    /// Mirrors `WakuFormal.WorktreeResolution.sanitized_dir_name_is_safe_child`:
    /// For ANY arbitrary string (including `..`, `.`, empty, slashes, NUL),
    /// `worktree_path_with_config` must either fail or return a strict direct child
    /// of `worktrees_base`.
    #[test]
    fn pbt_worktree_path_never_escapes_base(branch in ".*") {
        let root = Path::new("/tmp/waku-pbt/repo");
        let base = Path::new("/tmp/waku-pbt/wt-base");
        let config = Config::from_entries(vec![(
            "waku.worktrees.path".to_string(),
            base.to_string_lossy().to_string(),
        )]);
        if let Ok(path) = worktree_path_with_config(root, &branch, &config) {
            prop_assert_eq!(path.parent(), Some(base), "escaped base for branch={:?}: {:?}", branch, path);
            let rel = path.strip_prefix(base).expect("must be under base");
            let comps: Vec<_> = rel.components().collect();
            prop_assert_eq!(comps.len(), 1, "must be direct child for branch={:?}: {:?}", branch, comps);
            prop_assert!(matches!(comps[0], Component::Normal(_)), "non-normal component: {:?}", comps);
        }
    }

    /// Mirrors `WakuFormal.WorktreeResolution.resolve_only_returns_registered`:
    /// `resolve_from_list` MUST ONLY ever return a path that is registered in `worktrees`,
    /// never an arbitrary existing filesystem directory like `/tmp` or `/`.
    #[test]
    fn pbt_resolve_from_list_only_returns_registered_paths(
        worktrees in prop::collection::vec(worktree_entry_strategy(), 0..8),
        query in prop_oneof![
            Just("/".to_string()),
            Just("/tmp".to_string()),
            branch_segment(),
            (branch_segment(), branch_segment()).prop_map(|(p, d)| format!("/wt/{p}/{d}")),
        ]
    ) {
        let registered: HashSet<&str> = worktrees.iter().map(|(p, _)| p.as_str()).collect();
        if let Ok(resolved) = resolve_from_list(&query, &worktrees) {
            let resolved_str = resolved.to_string_lossy();
            prop_assert!(
                registered.contains(resolved_str.as_ref()),
                "returned unregistered path {:?} for query {:?} with worktrees {:?}",
                resolved,
                query,
                worktrees
            );
        }
    }

    /// Mirrors `WakuFormal.WorktreeResolution.exact_branch_beats_dir_name` and
    /// `duplicate_dir_names_rejected`.
    #[test]
    fn pbt_resolve_from_list_precedence_and_ambiguity(
        worktrees in prop::collection::vec(worktree_entry_strategy(), 1..8),
        query in branch_segment(),
    ) {
        let exact_path = worktrees.iter().find(|(p, _)| p == &query);
        let exact_branch = worktrees.iter().find(|(_, b)| b.as_deref() == Some(query.as_str()));
        let dir_matches: Vec<&String> = worktrees
            .iter()
            .filter(|(p, _)| Path::new(p).file_name().is_some_and(|n| n.to_string_lossy() == query))
            .map(|(p, _)| p)
            .collect();

        let result = resolve_from_list(&query, &worktrees);
        if let Some((p, _)) = exact_path {
            prop_assert_eq!(result.unwrap(), PathBuf::from(p));
        } else if let Some((p, _)) = exact_branch {
            prop_assert_eq!(result.unwrap(), PathBuf::from(p));
        } else {
            match dir_matches.as_slice() {
                [] => prop_assert!(result.is_err()),
                [one] => prop_assert_eq!(result.unwrap(), PathBuf::from(one)),
                _ => {
                    let err = result.unwrap_err();
                    prop_assert!(err.to_string().contains("multiple worktrees match"));
                }
            }
        }
    }

    /// Config::bool must follow Git's case-insensitive boolean semantics.
    #[test]
    fn pbt_config_bool_case_insensitive(
        truthy in prop_oneof![
            Just("true"), Just("TRUE"), Just("True"),
            Just("yes"), Just("YES"), Just("Yes"),
            Just("on"), Just("ON"), Just("On"),
            Just("1"),
        ],
        falsy in prop_oneof![
            Just("false"), Just("FALSE"), Just("False"),
            Just("no"), Just("NO"), Just("No"),
            Just("off"), Just("OFF"), Just("Off"),
            Just("0"), Just(""),
        ]
    ) {
        let cfg_true = Config::from_entries(vec![("waku.create.fetch".into(), truthy.into())]);
        prop_assert!(cfg_true.bool("waku.create.fetch"), "expected true for {:?}", truthy);

        let cfg_false = Config::from_entries(vec![("waku.create.fetch".into(), falsy.into())]);
        prop_assert!(!cfg_false.bool("waku.create.fetch"), "expected false for {:?}", falsy);

        // Last entry wins
        let cfg_override = Config::from_entries(vec![
            ("waku.create.fetch".into(), falsy.into()),
            ("waku.create.fetch".into(), truthy.into()),
        ]);
        prop_assert!(cfg_override.bool("waku.create.fetch"));
    }

    /// Mirrors `WakuFormal.CleanPolicy` upstream-tracking theorems.
    #[test]
    fn pbt_expected_upstream_ref_matches_formal_spec(
        remote in "[a-zA-Z0-9_-]{1,12}",
        target_branch in "[a-zA-Z0-9/_-]{1,16}",
        local_branch in "[a-zA-Z0-9/_-]{1,16}",
    ) {
        // No remote -> no upstream
        prop_assert_eq!(expected_upstream_ref(None, Some("refs/heads/main"), &local_branch), None);
        prop_assert_eq!(expected_upstream_ref(Some(""), Some("refs/heads/main"), &local_branch), None);

        // Tracking remote's `refs/heads/<target_branch>` -> `refs/remotes/<remote>/<target_branch>`
        let merge_ref = format!("refs/heads/{target_branch}");
        let expected = format!("refs/remotes/{remote}/{target_branch}");
        prop_assert_eq!(
            expected_upstream_ref(Some(&remote), Some(&merge_ref), &local_branch),
            Some(expected)
        );

        // Local tracking (`remote = "."`) -> `refs/heads/<target_branch>`
        prop_assert_eq!(
            expected_upstream_ref(Some("."), Some(&merge_ref), &local_branch),
            Some(merge_ref)
        );
    }
}
