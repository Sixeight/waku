use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use console::{style, truncate_str, Key, Term};
use serde::Serialize;

use super::remove::{preferred_trash_parent, short_sha, StagedOutcome};
use super::{cleanup_empty_dirs, print_warning, spinner};
use crate::{config::Config, git, parallel, trash, worktree};

mod agents;
mod details;
mod pr;
mod safety;
mod selector;
mod table;

use pr::{PrInfo, PrState};
use selector::{matching_indices, Search, SelectorDisplay, SelectorUpdate};
use table::{
    candidate_title, display_name, table_header_with_color, table_layout, worktree_reason,
    worktree_row_styled,
};

const DEFAULT_STALE_DAYS: u64 = 7;

#[derive(Debug, Clone, Copy)]
pub struct CleanOptions {
    pub dry_run: bool,
    pub json: bool,
    pub yes: bool,
    pub force: bool,
    pub fetch: bool,
    pub show_kept: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CandidateReason {
    Merged,
    MergedPr,
    ClosedPr,
    MergeOnly,
    Stale,
    Closed,
    Detached,
    Unchanged,
    OpenPr,
    KeepConfigured,
    Kept,
}

impl CandidateReason {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::MergedPr => "merged PR",
            Self::ClosedPr => "closed PR",
            Self::MergeOnly => "merge-only",
            Self::Stale => "stale",
            Self::Closed => "closed",
            Self::Detached => "detached",
            Self::Unchanged => "unchanged",
            Self::OpenPr => "open PR",
            Self::KeepConfigured => "config",
            Self::Kept => "kept",
        }
    }

    pub(super) fn is_auto_deletable(self) -> bool {
        matches!(
            self,
            Self::Merged | Self::MergedPr | Self::ClosedPr | Self::MergeOnly
        )
    }

    pub(super) fn is_kept(self) -> bool {
        matches!(self, Self::OpenPr | Self::KeepConfigured | Self::Kept)
    }
}

pub(super) struct WorktreeAnnotations<'a> {
    pub(super) reasons: &'a HashMap<String, CandidateReason>,
    pub(super) dirty: &'a HashSet<String>,
    pub(super) matches_default: &'a HashSet<String>,
    pub(super) unchanged: &'a HashSet<String>,
    pub(super) gone: &'a HashSet<String>,
    pub(super) live_upstream: &'a HashSet<String>,
    pub(super) commits: &'a HashMap<String, CommitInfo>,
    pub(super) unique_commits: &'a HashMap<String, usize>,
    pub(super) local_only_commits: &'a HashMap<String, usize>,
    pub(super) ref_ages: &'a HashMap<String, u64>,
    pub(super) prs: &'a HashMap<String, PrInfo>,
    pub(super) heads: &'a HashMap<String, String>,
    pub(super) protected: &'a HashMap<String, &'static str>,
    pub(super) force: bool,
}

pub(super) struct CommitInfo {
    pub(super) updated: String,
    pub(super) subject: String,
}

#[derive(Serialize)]
struct JsonCandidate<'a> {
    branch: Option<&'a str>,
    worktree: &'a str,
    verdict: &'static str,
    reason: &'static str,
    selected: bool,
    dirty: bool,
    matches_default: bool,
    protected: Option<&'static str>,
    unique_commits: Option<usize>,
    local_only_commits: Option<usize>,
    idle: Option<String>,
    pr: Option<&'a PrInfo>,
    updated: Option<&'a str>,
    last_subject: Option<&'a str>,
    sha: Option<&'a str>,
}

pub fn run(dry_run: bool, yes: bool, force: bool) -> Result<()> {
    run_with_options(CleanOptions {
        dry_run,
        json: false,
        yes,
        force,
        fetch: true,
        show_kept: false,
    })
}

pub fn run_with_options(opts: CleanOptions) -> Result<()> {
    let root = worktree::repo_root()?;
    let preview_only = opts.dry_run || opts.json;
    if !preview_only {
        trash::resume();
    }

    if !git::has_head_commit(&root)? {
        note("current branch has no commits; nothing to clean");
        if opts.json {
            println!("[]");
        }
        return Ok(());
    }

    let waku_config = Config::load(&root)?;
    let stale_after_secs = stale_secs(
        waku_config
            .last("waku.clean.staledays")
            .and_then(|v| v.trim().parse().ok()),
    );
    let fetch_max_age = waku_config
        .last("waku.clean.fetchmaxage")
        .and_then(git::parse_duration_secs);
    let keep_patterns: Vec<&str> = waku_config.values("waku.clean.keep");

    let recent_fetch = opts
        .fetch
        .then(|| recent_enough(git::secs_since_last_fetch(&root), fetch_max_age))
        .flatten();
    if let Some(age) = recent_fetch {
        note(&format!(
            "fetch skipped: fetched {} ago (waku.clean.fetchMaxAge)",
            git::format_age(Some(age)).unwrap_or_default()
        ));
    }
    let should_fetch = opts.fetch && recent_fetch.is_none();

    // Run network fetch alongside local metadata, reflog ages, and agent inspection.
    let sp = if should_fetch {
        Some(spinner("Fetching remote".into()))
    } else {
        None
    };
    let (main_branch, upstream, fetch_result, worktrees, agents, ref_ages) =
        std::thread::scope(|s| {
            let main_handle =
                s.spawn(|| git::git_output_in(&root, &["rev-parse", "--abbrev-ref", "HEAD"]));
            let upstream_handle = s.spawn(|| {
                git::git_output_in(&root, &["rev-parse", "--abbrev-ref", "HEAD@{upstream}"]).ok()
            });
            let fetch_handle =
                should_fetch.then(|| s.spawn(|| git::git_output_in(&root, &["fetch", "--prune"])));
            let wt_handle = s.spawn(|| git::worktree_details(&root));
            let agents_handle = s.spawn(agents::ActiveAgents::inspect);
            let ages_handle = s.spawn(|| {
                git::git_common_dir(&root)
                    .map(|dir| git::ref_ages_secs(&dir))
                    .unwrap_or_default()
            });
            (
                main_handle.join().unwrap(),
                upstream_handle.join().unwrap(),
                fetch_handle.map(|h| h.join().unwrap()),
                wt_handle.join().unwrap(),
                agents_handle.join().unwrap(),
                ages_handle.join().unwrap(),
            )
        });
    let main_branch = main_branch?;
    let worktree_details = worktrees?;
    if let Some(sp) = sp {
        sp.finish_and_clear();
        match fetch_result {
            Some(Ok(_)) => eprintln!("  {} Fetched remote", style("✔").green()),
            Some(Err(err)) => print_warning("fetch failed", &err),
            None => {}
        }
    }

    let base = worktree::worktrees_base_with_config(&root, &waku_config)?;
    if !preview_only {
        let mut sweep_dirs: Vec<PathBuf> = worktree_details
            .iter()
            .filter_map(|wt| Path::new(&wt.path).parent().map(Path::to_path_buf))
            .collect();
        sweep_dirs.push(base.clone());
        if let Some(parent) = base.parent() {
            sweep_dirs.push(parent.to_path_buf());
        }
        trash::sweep_parents(&sweep_dirs);
    }

    let root_str = root.to_string_lossy().to_string();
    if worktree_details
        .iter()
        .all(|worktree| worktree.path == root_str)
    {
        if opts.json {
            println!("[]");
        } else {
            println!("No worktrees to clean.");
        }
        return Ok(());
    }

    let worktrees: Vec<_> = worktree_details
        .iter()
        .map(|worktree| (worktree.path.clone(), worktree.branch.clone()))
        .collect();
    let heads: HashMap<String, String> = worktree_details
        .iter()
        .filter_map(|worktree| {
            worktree
                .head
                .as_ref()
                .map(|head| (worktree.path.clone(), head.clone()))
        })
        .collect();
    let linked_branches: Vec<String> = worktrees
        .iter()
        .filter(|(path, _)| path != &root_str)
        .filter_map(|(_, branch)| branch.clone())
        .collect();

    let mut check_refs = vec![main_branch.clone()];
    if let Some(ref u) = upstream {
        check_refs.push(u.clone());
    }

    // Load refs+trees, first-parent walks, merge/squash checks, and optional GitHub PR lookup in parallel.
    let (
        ref_targets,
        first_parents,
        prefetched_counts,
        merged_results,
        detached,
        candidates,
        pr_map,
    ) = std::thread::scope(|s| -> Result<_> {
        let pr_handle = s.spawn(|| pr::lookup_prs(&root, &linked_branches));
        let first_parents_refs = check_refs.clone();
        let root_ref = &root;
        let first_parents_handle = s.spawn(move || {
            let mut all_first_parents = HashSet::new();
            for reference in &first_parents_refs {
                all_first_parents.extend(git::first_parent_commits(root_ref, reference));
            }
            all_first_parents
        });
        let ref_targets = git::ref_targets(&root).ok();

        let mut target_commits = HashSet::new();
        let mut merge_targets = Vec::new();
        check_refs.retain(|reference| {
            let target = ref_targets
                .as_ref()
                .and_then(|refs| {
                    refs.get(&format!("refs/heads/{reference}"))
                        .or_else(|| refs.get(&format!("refs/remotes/{reference}")))
                        .filter(|t| !t.tree.is_empty())
                        .cloned()
                })
                .or_else(|| git::merge_target(&root, reference).ok());
            let Some(target) = target else {
                return true;
            };
            if !target_commits.insert(target.commit.clone()) {
                return false;
            }
            merge_targets.push(target);
            true
        });

        let mut detached: Vec<String> = Vec::new();
        let branched_worktrees: Vec<(String, String)> = worktrees
            .iter()
            .filter(|(path, _)| path != &root_str)
            .filter_map(|(path, wt_branch)| match wt_branch.as_ref() {
                Some(b) => Some((path.clone(), b.clone())),
                None => {
                    detached.push(path.clone());
                    None
                }
            })
            .collect();

        // For a single merge target, one `for-each-ref --format=...ahead-behind`
        // determines both merged branches (ahead == 0) and unique commit counts.
        let mut prefetched_counts: Option<HashMap<String, usize>> = None;
        let merged_branches: HashSet<String> =
            match (check_refs.as_slice(), merge_targets.as_slice()) {
                ([_], [target]) if !branched_worktrees.is_empty() => {
                    let branch_names: Vec<&str> =
                        branched_worktrees.iter().map(|(_, b)| b.as_str()).collect();
                    match git::branch_ahead_counts(&root, &target.commit, &branch_names) {
                        Ok(ahead_map) => {
                            let merged: HashSet<String> = ahead_map
                                .iter()
                                .filter(|(branch, (_, ahead))| {
                                    *ahead == 0 && branch.as_str() != main_branch
                                })
                                .map(|(branch, _)| branch.clone())
                                .collect();
                            prefetched_counts = Some(ahead_map.into_values().collect());
                            merged
                        }
                        Err(_) => {
                            git::git_output_in(&root, &["branch", "--merged", &check_refs[0]])
                                .map(|output| parse_branch_list(&output, &main_branch))
                                .unwrap_or_default()
                                .into_iter()
                                .collect()
                        }
                    }
                }
                _ => parallel::map(&check_refs, |check_ref| {
                    git::git_output_in(&root, &["branch", "--merged", check_ref])
                        .map(|output| parse_branch_list(&output, &main_branch))
                        .unwrap_or_default()
                })
                .into_iter()
                .flatten()
                .collect(),
            };

        let candidates: Vec<_> = branched_worktrees
            .into_iter()
            .map(|(path, branch)| {
                let is_merged = merged_branches.contains(&branch);
                (path, branch, is_merged)
            })
            .collect();

        let unresolved: Vec<_> = candidates
            .iter()
            .filter(|(_, _, already_merged)| !already_merged)
            .collect();
        let mut merged_results = vec![false; unresolved.len()];
        for target in &merge_targets {
            let pending: Vec<_> = unresolved
                .iter()
                .enumerate()
                .filter(|(index, _)| !merged_results[*index])
                .collect();
            if pending.is_empty() {
                break;
            }
            let batches: Vec<_> = pending.chunks(8).collect();
            let groups: Result<Vec<Vec<bool>>> = parallel::map(&batches, |batch| {
                let sources: Vec<_> = batch
                    .iter()
                    .map(|(_, candidate)| candidate.1.as_str())
                    .collect();
                if sources.len() == 1 {
                    git::is_merge_noop_with_target(&root, target, sources[0])
                        .map(|result| vec![result])
                } else {
                    git::merge_noop_results(&root, target, &sources)
                }
            })
            .into_iter()
            .collect();
            let flags: Vec<_> = match groups {
                Ok(groups) => groups.into_iter().flatten().collect(),
                Err(_) => parallel::map(&pending, |(_, candidate)| {
                    git::is_merge_noop_with_target(&root, target, &candidate.1).unwrap_or(false)
                }),
            };
            for ((index, _), merged) in pending.into_iter().zip(flags) {
                merged_results[index] = merged;
            }
        }

        let first_parents = first_parents_handle.join().unwrap();
        let pr_map = pr_handle.join().unwrap().unwrap_or_default();
        Ok((
            ref_targets,
            first_parents,
            prefetched_counts,
            merged_results,
            detached,
            candidates,
            pr_map,
        ))
    })?;

    // Map squash-merge results back by path.
    let mut is_merged_by_path: HashMap<String, bool> = HashMap::new();
    let mut unresolved_idx = 0usize;
    for (path, _, already_merged) in &candidates {
        let merged = if *already_merged {
            true
        } else {
            let flag = merged_results[unresolved_idx];
            unresolved_idx += 1;
            flag
        };
        is_merged_by_path.insert(path.clone(), merged);
    }

    // Build full list of linked worktrees (branched + detached).
    let all_linked: Vec<(String, Option<String>)> = worktrees
        .iter()
        .filter(|(path, _)| path != &root_str)
        .cloned()
        .collect();

    let mut unchanged_set: HashSet<String> = HashSet::new();
    let mut gone_set: HashSet<String> = HashSet::new();
    let mut live_upstream_set: HashSet<String> = HashSet::new();
    let mut keep_configured_set: HashSet<String> = HashSet::new();
    let mut prs_by_path: HashMap<String, PrInfo> = HashMap::new();
    let mut ref_ages_by_path: HashMap<String, u64> = HashMap::new();

    for (path, branch) in &all_linked {
        let Some(branch) = branch else {
            continue;
        };
        if keep_patterns
            .iter()
            .any(|pattern| git::wildcard_match(pattern, branch))
        {
            keep_configured_set.insert(path.clone());
        }
        if let Some(pr) = pr_map.get(branch) {
            prs_by_path.insert(path.clone(), pr.clone());
        }
        if let Some(&age) = ref_ages.get(branch) {
            ref_ages_by_path.insert(path.clone(), age);
        }

        // Upstream state (Live / Gone / None)
        let (is_gone, is_live) = if let Some(refs) = &ref_targets {
            let remote = waku_config.last(&format!("branch.{branch}.remote"));
            let merge = waku_config.last(&format!("branch.{branch}.merge"));
            match git::expected_upstream_ref(remote, merge, branch) {
                Some(expected_ref) => {
                    if refs.contains_key(&expected_ref) {
                        (false, true)
                    } else {
                        (true, false)
                    }
                }
                None => (false, false),
            }
        } else {
            let gone = git::has_upstream_gone(&root, branch);
            let has_remote = waku_config
                .last(&format!("branch.{branch}.remote"))
                .is_some_and(|r| !r.trim().is_empty());
            (gone, has_remote && !gone)
        };
        if is_gone {
            gone_set.insert(path.clone());
        }
        if is_live {
            live_upstream_set.insert(path.clone());
        }

        if is_merged_by_path.get(path).copied().unwrap_or(false) {
            let diverged = ref_targets
                .as_ref()
                .and_then(|refs| refs.get(&format!("refs/heads/{branch}")))
                .map(|target| !first_parents.contains(&target.commit))
                .unwrap_or_else(|| git::has_branch_diverged(&root, &first_parents, branch));
            if !diverged {
                unchanged_set.insert(path.clone());
            }
        }
    }

    // Gather unique commit counts, merge-only info, and local-only (unpushed) commit counts
    // for linked worktrees that are not already merged/unchanged/protected-by-config-or-open-PR.
    let mut unique_commits: HashMap<String, usize> = HashMap::new();
    let mut non_merge_counts: HashMap<String, usize> = HashMap::new();
    let mut unique_shas_by_path: HashMap<String, Vec<String>> = HashMap::new();
    let mut local_only_commits: HashMap<String, usize> = HashMap::new();

    for (path, branch) in &all_linked {
        if unchanged_set.contains(path) {
            unique_commits.insert(path.clone(), 0);
            local_only_commits.insert(path.clone(), 0);
        } else if branch.is_some() && is_merged_by_path.get(path).copied().unwrap_or(false) {
            local_only_commits.insert(path.clone(), 0);
        }
    }

    let need_unique_inspection: Vec<(String, Option<String>)> = all_linked
        .iter()
        .filter(|(path, branch)| {
            if unchanged_set.contains(path)
                || keep_configured_set.contains(path)
                || prs_by_path
                    .get(path)
                    .is_some_and(|pr| pr.state == PrState::Open)
            {
                return false;
            }
            if branch.is_some() && is_merged_by_path.get(path).copied().unwrap_or(false) {
                return false;
            }
            true
        })
        .cloned()
        .collect();

    if !need_unique_inspection.is_empty() {
        let per_item = parallel::map(&need_unique_inspection, |(path, branch)| {
            let wt_path = Path::new(path);
            let count = heads
                .get(path)
                .and_then(|head| prefetched_counts.as_ref()?.get(head))
                .copied()
                .or_else(|| git::unique_commit_count(wt_path, &check_refs));
            let details = if count == Some(0) {
                Some((Vec::new(), 0usize))
            } else {
                let rev = branch.as_deref().unwrap_or("HEAD");
                let dir = if branch.is_some() {
                    root.as_path()
                } else {
                    wt_path
                };
                git::unique_commits_and_non_merge(dir, rev, &check_refs)
            };
            (path.clone(), count, details)
        });

        let mut revs_for_remote_check = Vec::new();
        for (path, count, details) in per_item {
            if let Some(c) = count {
                unique_commits.insert(path.clone(), c);
                if c == 0 {
                    local_only_commits.insert(path.clone(), 0);
                }
            }
            if let Some((shas, non_merge)) = details {
                non_merge_counts.insert(path.clone(), non_merge);
                if !shas.is_empty() {
                    if let Some(head) = heads.get(&path) {
                        revs_for_remote_check.push(head.clone());
                    }
                    unique_shas_by_path.insert(path, shas);
                }
            }
        }

        if !revs_for_remote_check.is_empty() {
            if let Some(on_no_remote) =
                git::commits_on_no_remote(&root, &check_refs, &revs_for_remote_check)
            {
                for (path, shas) in &unique_shas_by_path {
                    let count = shas
                        .iter()
                        .filter(|sha| on_no_remote.contains(sha.as_str()))
                        .count();
                    local_only_commits.insert(path.clone(), count);
                }
            }
        }
    }

    // Classify every linked worktree into a CandidateReason.
    let mut reasons: HashMap<String, CandidateReason> = HashMap::new();
    for (path, branch) in &all_linked {
        let reason = classify_worktree(
            path,
            branch.as_deref(),
            ClassifyContext {
                keep_configured: keep_configured_set.contains(path),
                is_merged: is_merged_by_path.get(path).copied().unwrap_or(false),
                is_unchanged: unchanged_set.contains(path),
                is_gone: gone_set.contains(path),
                live_upstream: live_upstream_set.contains(path),
                pr: prs_by_path.get(path),
                head_sha: heads.get(path).map(String::as_str),
                unique_commits: unique_commits.get(path).copied(),
                non_merge_unique: non_merge_counts.get(path).copied(),
                local_only_commits: local_only_commits.get(path).copied(),
                ref_age_secs: ref_ages_by_path.get(path).copied(),
                stale_after_secs,
            },
        );
        reasons.insert(path.clone(), reason);
    }

    let kept_count = all_linked
        .iter()
        .filter(|(path, _)| reasons.get(path).is_some_and(|r| r.is_kept()))
        .count();

    let mut to_inspect: Vec<(String, Option<String>)> = if opts.show_kept || opts.json {
        all_linked.clone()
    } else {
        all_linked
            .iter()
            .filter(|(path, _)| !reasons.get(path).is_some_and(|r| r.is_kept()))
            .cloned()
            .collect()
    };

    if to_inspect.is_empty() {
        if opts.json {
            println!("[]");
        } else {
            println!("No worktrees to clean.");
            if kept_count > 0 && !opts.show_kept {
                note(&format!(
                    "{kept_count} kept {} (--show-kept to list)",
                    if kept_count == 1 {
                        "worktree"
                    } else {
                        "worktrees"
                    }
                ));
            }
        }
        return Ok(());
    }

    let need_commit_info = opts.dry_run || opts.json || !opts.yes;
    let commit_ids: Vec<&str> = if need_commit_info {
        let unique: HashSet<_> = to_inspect
            .iter()
            .filter_map(|(path, _)| heads.get(path).map(String::as_str))
            .collect();
        unique.into_iter().collect()
    } else {
        Vec::new()
    };

    let waku_artifacts: Vec<&str> = waku_config
        .values("waku.link.include")
        .into_iter()
        .chain(waku_config.values("waku.copy.include"))
        .collect();
    let default_ref = format!("refs/heads/{main_branch}");

    // Dirty check (+ matches-default check only when dirty) + commit info in parallel.
    let (dirty_set, matches_default_set, commit_info) = std::thread::scope(|scope| {
        let commits_handle = scope.spawn(|| {
            if need_commit_info {
                git::commit_info(&root, &commit_ids).unwrap_or_default()
            } else {
                HashMap::new()
            }
        });
        let results = parallel::map(&to_inspect, |(path, _)| {
            let wt_path = Path::new(path);
            let is_dirty = if opts.yes && opts.force && !preview_only {
                false
            } else {
                super::remove::is_worktree_dirty(wt_path, &waku_config)
            };
            let matches_default = if is_dirty && !opts.force {
                git::worktree_matches_ref(wt_path, &default_ref, &waku_artifacts)
            } else {
                false
            };
            (path.clone(), is_dirty, matches_default)
        });
        let commits_by_oid = commits_handle.join().unwrap();

        let mut dirty = HashSet::new();
        let mut matches_default = HashSet::new();
        let mut commits = HashMap::new();
        for (path, is_dirty, is_match) in results {
            if is_dirty {
                dirty.insert(path.clone());
            }
            if is_match {
                matches_default.insert(path.clone());
            }
            if need_commit_info {
                let commit = heads
                    .get(&path)
                    .and_then(|head| commits_by_oid.get(head))
                    .cloned()
                    .or_else(|| git::last_commit_info(Path::new(&path)));
                if let Some((date, subject)) = commit {
                    let subject = truncate_str(&subject, 50, "…");
                    commits.insert(
                        path,
                        CommitInfo {
                            updated: date,
                            subject: subject.to_string(),
                        },
                    );
                }
            }
        }
        (dirty, matches_default, commits)
    });

    if let Err(error) = &agents {
        print_warning("agent check unavailable; worktrees will be kept", error);
    }
    let all_wt_paths: Vec<&str> = worktrees.iter().map(|(p, _)| p.as_str()).collect();
    let protected: HashMap<_, _> = to_inspect
        .iter()
        .filter_map(|(path, branch)| match &agents {
            Ok(agents)
                if agents.uses(Path::new(path))
                    || branch
                        .as_deref()
                        .is_some_and(|b| agents.uses_branch(b, &all_wt_paths)) =>
            {
                Some((path.clone(), "active agent"))
            }
            Err(_) => Some((path.clone(), "agent check unavailable")),
            _ => None,
        })
        .collect();

    let annotations = WorktreeAnnotations {
        reasons: &reasons,
        dirty: &dirty_set,
        matches_default: &matches_default_set,
        unchanged: &unchanged_set,
        gone: &gone_set,
        live_upstream: &live_upstream_set,
        commits: &commit_info,
        unique_commits: &unique_commits,
        local_only_commits: &local_only_commits,
        ref_ages: &ref_ages_by_path,
        prs: &prs_by_path,
        heads: &heads,
        protected: &protected,
        force: opts.force,
    };

    // Sort candidates by attention priority: default-selected first, then review,
    // then protected/kept; longest idle first within each group, then alphabetical.
    to_inspect.sort_by_cached_key(|(path, branch)| {
        candidate_sort_key(path, branch.as_deref(), &annotations)
    });

    if opts.json {
        print_json(&to_inspect, &annotations)?;
        return Ok(());
    }

    // Summary of found candidates
    print_found_summary(&to_inspect, &annotations, &detached);

    if opts.dry_run {
        let stdout = Term::stdout();
        let color = console::colors_enabled();
        let row_width = if stdout.is_term() {
            usize::from(stdout.size().1).saturating_sub(4)
        } else {
            usize::MAX
        };
        let layout = table_layout(&to_inspect, &annotations, row_width);
        println!("{}", candidate_title(layout.row_width));
        println!("  {}", table_header_with_color(&layout, color));
        for (path, branch) in &to_inspect {
            let checked = initially_checked(path, branch.as_deref(), &annotations);
            let row = worktree_row_styled(
                path,
                branch.as_deref(),
                &annotations,
                &layout,
                checked,
                false,
                color,
            );
            println!("  {row}");
        }
        if kept_count > 0 && !opts.show_kept {
            note(&format!(
                "{kept_count} kept {} (--show-kept to list)",
                if kept_count == 1 {
                    "worktree"
                } else {
                    "worktrees"
                }
            ));
        }
        return Ok(());
    }

    let selected = if opts.yes {
        for (path, branch) in &to_inspect {
            if let Some(reason) = protected.get(path) {
                eprintln!(
                    "  {} Skipped {} ({reason})",
                    style("⚠").yellow(),
                    display_name(path, branch.as_deref())
                );
                continue;
            }
            if dirty_set.contains(path) && !opts.force && !matches_default_set.contains(path) {
                let name = display_name(path, branch.as_deref());
                eprintln!("  {} Skipped {} (dirty)", style("⚠").yellow(), name);
                let err = anyhow::anyhow!(
                    "'{path}' contains modified or untracked files, use --force to delete"
                );
                print_warning(&format!("skipped worktree '{name}'"), &err);
            }
        }
        to_inspect
            .iter()
            .filter(|(path, branch)| initially_checked(path, branch.as_deref(), &annotations))
            .cloned()
            .collect()
    } else {
        if kept_count > 0 && !opts.show_kept {
            note(&format!(
                "{kept_count} kept {} (--show-kept to list)",
                if kept_count == 1 {
                    "worktree"
                } else {
                    "worktrees"
                }
            ));
        }
        let chosen = select_worktrees(&to_inspect, &annotations, &check_refs)?;
        if chosen.is_empty() {
            println!("Aborted.");
            return Ok(());
        }
        chosen
    };

    if selected.is_empty() {
        return Ok(());
    }

    // `git worktree remove` takes the repository lock, so keep removals
    // sequential. Non-trivial working trees are staged to `.waku-trash-*` and
    // queued for detached background cleanup so clean returns immediately.
    let total = selected.len();
    let mut removed_worktrees = Vec::new();
    let mut failed = 0usize;
    let mut trashed_count = 0usize;
    let mut fallback_dirs = Vec::new();

    let branch_failures = std::thread::scope(|scope| {
        let mut deleter_tx: Option<std::sync::mpsc::Sender<PathBuf>> = None;
        let mut deleter_handles = Vec::new();

        for (index, (path, branch)) in selected.into_iter().enumerate() {
            let name = display_name(&path, branch.as_deref());
            let progress = format!("{name} ({}/{total})", index + 1);
            let sp = spinner(format!("Removing {progress}"));
            let expected = worktree_details.iter().find(|item| item.path == path);
            let trash_parent = preferred_trash_parent(Path::new(&path), &base);
            let is_matches_default =
                dirty_set.contains(&path) && matches_default_set.contains(&path) && !opts.force;
            let allow_dirty = if is_matches_default {
                false
            } else {
                opts.force || dirty_set.contains(&path)
            };
            let matches_default_ref = is_matches_default.then_some(default_ref.as_str());

            let result = expected
                .ok_or_else(|| anyhow::anyhow!("worktree snapshot unavailable"))
                .and_then(|expected| {
                    let live_agents = agents::ActiveAgents::inspect()?;
                    live_agents.ensure_unused(Path::new(&path))?;
                    if let Some(b) = branch.as_deref() {
                        live_agents.ensure_branch_unused(b, &all_wt_paths)?;
                    }
                    safety::remove_worktree_staged(
                        &root,
                        expected,
                        &waku_config,
                        allow_dirty,
                        matches_default_ref,
                        trash_parent.as_deref(),
                    )
                });
            sp.finish_and_clear();

            let expected_head = expected.and_then(|item| item.head.clone());
            match result {
                Ok(outcome) => {
                    match outcome {
                        StagedOutcome::RemovedDirectly => {}
                        StagedOutcome::QueuedForTrash => {
                            trashed_count += 1;
                        }
                        StagedOutcome::FallbackDir(staged_dir) => {
                            let tx = deleter_tx.get_or_insert_with(|| {
                                let (tx, rx) = std::sync::mpsc::channel::<PathBuf>();
                                let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
                                for _ in 0..4 {
                                    let rx = std::sync::Arc::clone(&rx);
                                    deleter_handles.push(scope.spawn(move || loop {
                                        let next = { rx.lock().unwrap().recv() };
                                        match next {
                                            Ok(path) => {
                                                super::remove::remove_path_best_effort(&path)
                                            }
                                            Err(_) => break,
                                        }
                                    }));
                                }
                                tx
                            });
                            for task in super::remove::expand_removal_tasks(&staged_dir) {
                                let _ = tx.send(task);
                            }
                            fallback_dirs.push(staged_dir);
                        }
                    }
                    removed_worktrees.push((progress, branch, expected_head));
                }
                Err(e) => {
                    failed += 1;
                    eprintln!(
                        "  {} Failed to remove {}",
                        style("✘").red().bold(),
                        progress
                    );
                    let err = anyhow::anyhow!("failed to remove worktree: {e}");
                    print_warning(&format!("failed to remove worktree '{name}'"), &err);
                }
            }
        }

        let branches_to_delete: Vec<(String, Option<String>)> = removed_worktrees
            .iter()
            .filter_map(|(_, branch, expected_head)| {
                branch.as_ref().map(|b| (b.clone(), expected_head.clone()))
            })
            .collect();
        let failures = if branches_to_delete.is_empty() {
            HashMap::new()
        } else {
            let sp = spinner(format!("Deleting {} branches", branches_to_delete.len()));
            let failures = delete_branches(&root, &branches_to_delete, ref_targets.as_ref());
            sp.finish_and_clear();
            failures
        };

        drop(deleter_tx);
        for handle in deleter_handles {
            handle.join().unwrap();
        }
        failures
    });

    for dir in fallback_dirs {
        let _ = std::fs::remove_dir_all(dir);
    }

    if trashed_count > 0 {
        trash::resume();
    }

    let removed = removed_worktrees.len();
    for (progress, branch, expected_head) in removed_worktrees {
        if let Some(branch) = branch {
            if let Some(failure) = branch_failures.get(&branch) {
                let (message, error) = match failure {
                    BranchDeleteFailure::Failed(error) => (
                        format!("failed to delete branch '{branch}'"),
                        error.as_str(),
                    ),
                    BranchDeleteFailure::Unverified(error) => (
                        format!("could not verify deletion of branch '{branch}'"),
                        error.as_str(),
                    ),
                };
                print_warning(&message, &anyhow::anyhow!("{error}"));
            }
        }
        let sha_hint = expected_head
            .as_deref()
            .and_then(short_sha)
            .map(|sha| format!(" {}", style(format!("({sha})")).dim()))
            .unwrap_or_default();
        eprintln!("  {} Removed {progress}{sha_hint}", style("✔").green());
    }

    if trashed_count > 0 {
        note(&format!(
            "files of {trashed_count} {} are being deleted in the background",
            if trashed_count == 1 {
                "worktree"
            } else {
                "worktrees"
            }
        ));
    }

    // Clean up empty directories in worktrees base
    if base.exists() {
        cleanup_empty_dirs(&base)?;
    }

    if failed > 0 {
        anyhow::bail!("Removed {removed} of {total}. {failed} failed.");
    }

    Ok(())
}

struct ClassifyContext<'a> {
    keep_configured: bool,
    is_merged: bool,
    is_unchanged: bool,
    is_gone: bool,
    live_upstream: bool,
    pr: Option<&'a PrInfo>,
    head_sha: Option<&'a str>,
    unique_commits: Option<usize>,
    non_merge_unique: Option<usize>,
    local_only_commits: Option<usize>,
    ref_age_secs: Option<u64>,
    stale_after_secs: u64,
}

fn classify_worktree(
    _path: &str,
    branch: Option<&str>,
    ctx: ClassifyContext<'_>,
) -> CandidateReason {
    if ctx.keep_configured {
        return CandidateReason::KeepConfigured;
    }
    if ctx.pr.is_some_and(|pr| pr.state == PrState::Open) {
        return CandidateReason::OpenPr;
    }
    if branch.is_none() {
        return CandidateReason::Detached;
    }
    if ctx.is_merged {
        return if ctx.is_unchanged {
            CandidateReason::Unchanged
        } else {
            CandidateReason::Merged
        };
    }

    if let Some(pr) = ctx.pr {
        let at_pr_head = pr.head_sha.is_some() && pr.head_sha.as_deref() == ctx.head_sha;
        let moved_off = ctx.head_sha.is_some()
            && pr.head_sha.is_some()
            && pr.head_sha.as_deref() != ctx.head_sha;
        if ctx.is_gone && !moved_off && pr.state == PrState::Merged {
            return CandidateReason::MergedPr;
        }
        if at_pr_head && pr.state == PrState::Merged {
            return CandidateReason::MergedPr;
        }
        if at_pr_head && pr.state == PrState::Closed {
            return CandidateReason::ClosedPr;
        }
        if !ctx.live_upstream
            && ctx.unique_commits.unwrap_or(0) > 0
            && ctx.local_only_commits == Some(0)
        {
            return match pr.state {
                PrState::Merged => CandidateReason::MergedPr,
                PrState::Closed => CandidateReason::ClosedPr,
                PrState::Open => CandidateReason::OpenPr,
            };
        }
    }

    if ctx.unique_commits.unwrap_or(0) > 0 && ctx.non_merge_unique == Some(0) {
        return CandidateReason::MergeOnly;
    }

    if ctx.is_gone {
        return CandidateReason::Closed;
    }

    if ctx.stale_after_secs != u64::MAX
        && ctx
            .ref_age_secs
            .is_some_and(|age| age >= ctx.stale_after_secs)
    {
        return CandidateReason::Stale;
    }

    CandidateReason::Kept
}

fn stale_secs(configured_days: Option<u64>) -> u64 {
    match configured_days {
        Some(0) => u64::MAX,
        Some(days) => days.saturating_mul(24 * 60 * 60),
        None => DEFAULT_STALE_DAYS * 24 * 60 * 60,
    }
}

fn recent_enough(age_secs: Option<u64>, max_age_secs: Option<u64>) -> Option<u64> {
    let (age, max) = (age_secs?, max_age_secs?);
    (max > 0 && age <= max).then_some(age)
}

fn note(message: &str) {
    eprintln!("  {}", style(message).for_stderr().dim());
}

fn candidate_sort_key(
    path: &str,
    branch: Option<&str>,
    ann: &WorktreeAnnotations,
) -> (u8, std::cmp::Reverse<Option<u64>>, String) {
    let reason = worktree_reason(path, branch, ann);
    let checked = initially_checked(path, branch, ann);
    let group = if checked {
        0
    } else if !reason.is_kept() && !ann.protected.contains_key(path) {
        1
    } else if ann.protected.contains_key(path)
        || matches!(
            reason,
            CandidateReason::OpenPr | CandidateReason::KeepConfigured
        )
    {
        2
    } else {
        3
    };
    (
        group,
        std::cmp::Reverse(ann.ref_ages.get(path).copied()),
        display_name(path, branch),
    )
}

fn print_found_summary(
    items: &[(String, Option<String>)],
    ann: &WorktreeAnnotations,
    detached: &[String],
) {
    let mut merged = 0usize;
    let mut pr_done = 0usize;
    let mut merge_only = 0usize;
    let mut stale = 0usize;
    let mut closed = 0usize;
    let mut unchanged = 0usize;
    for (path, branch) in items {
        match worktree_reason(path, branch.as_deref(), ann) {
            CandidateReason::Merged => merged += 1,
            CandidateReason::MergedPr | CandidateReason::ClosedPr => pr_done += 1,
            CandidateReason::MergeOnly => merge_only += 1,
            CandidateReason::Stale => stale += 1,
            CandidateReason::Closed => closed += 1,
            CandidateReason::Unchanged => unchanged += 1,
            CandidateReason::Detached
            | CandidateReason::OpenPr
            | CandidateReason::KeepConfigured
            | CandidateReason::Kept => {}
        }
    }
    let detached_count = detached.len();
    let mut found_parts = Vec::new();
    if merged > 0 {
        found_parts.push(format!("{merged} merged"));
    }
    if pr_done > 0 {
        found_parts.push(format!("{pr_done} finished PR"));
    }
    if merge_only > 0 {
        found_parts.push(format!("{merge_only} merge-only"));
    }
    if closed > 0 {
        found_parts.push(format!("{closed} closed"));
    }
    if stale > 0 {
        found_parts.push(format!("{stale} stale"));
    }
    if detached_count > 0 {
        found_parts.push(format!("{detached_count} detached"));
    }
    if unchanged > 0 {
        found_parts.push(format!("{unchanged} unchanged"));
    }
    if !found_parts.is_empty() {
        let total = merged + pr_done + merge_only + closed + stale + detached_count + unchanged;
        let wt_word = if total == 1 { "worktree" } else { "worktrees" };
        eprintln!(
            "  {} Found {} {wt_word}",
            style("✔").green(),
            found_parts.join(", "),
        );
    }
}

fn print_json(items: &[(String, Option<String>)], ann: &WorktreeAnnotations) -> Result<()> {
    let payload: Vec<JsonCandidate<'_>> = items
        .iter()
        .map(|(path, branch)| {
            let reason = worktree_reason(path, branch.as_deref(), ann);
            let selected = initially_checked(path, branch.as_deref(), ann);
            let verdict = if selected {
                "delete"
            } else if reason.is_kept() || ann.protected.contains_key(path) {
                "keep"
            } else {
                "ask"
            };
            let commit = ann.commits.get(path);
            JsonCandidate {
                branch: branch.as_deref(),
                worktree: path.as_str(),
                verdict,
                reason: reason.label(),
                selected,
                dirty: ann.dirty.contains(path),
                matches_default: ann.matches_default.contains(path),
                protected: ann.protected.get(path).copied(),
                unique_commits: ann.unique_commits.get(path).copied(),
                local_only_commits: ann.local_only_commits.get(path).copied(),
                idle: git::format_age(ann.ref_ages.get(path).copied()),
                pr: ann.prs.get(path),
                updated: commit.map(|c| c.updated.as_str()),
                last_subject: commit.map(|c| c.subject.as_str()),
                sha: ann.heads.get(path).map(String::as_str),
            }
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&payload)?);
    Ok(())
}

enum BranchDeleteFailure {
    Failed(String),
    Unverified(String),
}

fn delete_branches(
    root: &Path,
    branches: &[(String, Option<String>)],
    initial_refs: Option<&HashMap<String, git::MergeTarget>>,
) -> HashMap<String, BranchDeleteFailure> {
    const BATCH_SIZE: usize = 128;

    let fallback_initial_refs = if initial_refs.is_none() {
        git::ref_targets(root).ok()
    } else {
        None
    };
    let initial_refs = initial_refs.or(fallback_initial_refs.as_ref());
    let current_refs_before_delete = git::ref_oids(root).ok();
    let mut failures = HashMap::new();
    let mut pending = Vec::new();
    for (branch, expected_head) in branches {
        let ref_name = format!("refs/heads/{branch}");
        // Verify that the branch ref has not been updated to a different commit
        // since the worktree was listed/removed (prevents TOCTOU commit loss).
        if let (Some(expected_oid), Some(current_refs)) = (
            expected_head.as_deref(),
            current_refs_before_delete.as_ref(),
        ) {
            if let Some(current_oid) = current_refs.get(&ref_name) {
                if current_oid != expected_oid {
                    failures.insert(
                        branch.clone(),
                        BranchDeleteFailure::Failed(
                            "branch moved since listing; kept to preserve new commits".to_string(),
                        ),
                    );
                    continue;
                }
            }
        }
        if initial_refs.is_some_and(|refs| !refs.contains_key(&ref_name)) {
            if let Err(error) = git::git_output_in(root, &["branch", "-D", "--", branch]) {
                failures.insert(
                    branch.clone(),
                    BranchDeleteFailure::Failed(format!("{error:#}")),
                );
            }
        } else {
            pending.push(branch.clone());
        }
    }

    for batch in pending.chunks(BATCH_SIZE) {
        let mut args = vec!["branch", "-D", "--"];
        args.extend(batch.iter().map(String::as_str));
        let Err(batch_error) = git::git_output_in(root, &args) else {
            continue;
        };

        match git::ref_oids(root) {
            Ok(current_refs) => {
                for branch in batch {
                    if !current_refs.contains_key(&format!("refs/heads/{branch}")) {
                        if initial_refs.is_none() {
                            failures.insert(
                                branch.clone(),
                                BranchDeleteFailure::Unverified(format!(
                                    "batch deletion failed ({batch_error:#}); could not determine whether the branch existed beforehand"
                                )),
                            );
                        }
                        continue;
                    }
                    if let Err(error) = git::git_output_in(root, &["branch", "-D", "--", branch]) {
                        failures.insert(
                            branch.clone(),
                            BranchDeleteFailure::Failed(format!(
                                "batch deletion failed ({batch_error:#}); retry failed ({error:#})"
                            )),
                        );
                    }
                }
            }
            Err(ref_error) => {
                for branch in batch {
                    failures.insert(
                        branch.clone(),
                        BranchDeleteFailure::Unverified(format!(
                            "batch deletion failed ({batch_error:#}); could not inspect refs ({ref_error:#})"
                        )),
                    );
                }
            }
        }
    }

    failures
}

fn select_worktrees(
    items: &[(String, Option<String>)],
    ann: &WorktreeAnnotations,
    check_refs: &[String],
) -> Result<Vec<(String, Option<String>)>> {
    let term = Term::stderr();
    if !term.is_term() {
        anyhow::bail!(
            "clean needs a terminal to choose worktrees; pass --yes to remove the default selection, or --dry-run to preview it"
        );
    }
    let mut checked: Vec<bool> = items
        .iter()
        .map(|(path, branch)| initially_checked(path, branch.as_deref(), ann))
        .collect();
    let mut selected_count = checked.iter().filter(|value| **value).count();
    let mut search = Search::default();
    let mut visible = matching_indices(items, &search.query);
    let mut cursor = visible.len();
    let mut display = SelectorDisplay::new(&term, items, ann, visible.len(), cursor);

    term.hide_cursor()?;
    let result = (|| -> Result<Vec<(String, Option<String>)>> {
        let initial_update = SelectorUpdate {
            visible: &visible,
            checked: &checked,
            cursor,
            selected_count,
            search: &search,
        };
        display.draw(&term, &initial_update)?;
        loop {
            let key = term.read_key_raw()?;
            if matches!(key, Key::CtrlC | Key::Char('\u{4}')) {
                let _ = term.clear_last_lines(display.line_count());
                let _ = term.show_cursor();
                eprintln!("cancelled; no selected deletions were applied");
                std::process::exit(130);
            }

            if search.editing {
                match key {
                    Key::Enter => search.editing = false,
                    Key::Escape => {
                        search.query.clear();
                        search.editing = false;
                        visible = matching_indices(items, &search.query);
                        cursor = 0;
                    }
                    Key::Backspace => {
                        search.query.pop();
                        visible = matching_indices(items, &search.query);
                        cursor = 0;
                    }
                    Key::Char(ch) if !ch.is_control() => {
                        search.query.push(ch);
                        visible = matching_indices(items, &search.query);
                        cursor = 0;
                    }
                    _ => continue,
                }
            } else {
                match key {
                    Key::Char('/') => {
                        search.editing = true;
                    }
                    Key::ArrowUp | Key::Char('k') if cursor > 0 => cursor -= 1,
                    Key::ArrowDown | Key::Char('j') if cursor < visible.len() => cursor += 1,
                    Key::Char('G') => cursor = visible.len(),
                    Key::Char(' ') if cursor < visible.len() => {
                        let item_index = visible[cursor];
                        if !ann.protected.contains_key(&items[item_index].0) {
                            checked[item_index] = !checked[item_index];
                            if checked[item_index] {
                                selected_count += 1;
                            } else {
                                selected_count -= 1;
                            }
                        }
                    }
                    Key::Char(key @ ('d' | 'D' | 'l' | 'L' | 's' | 'S'))
                        if cursor < visible.len() =>
                    {
                        let item_index = visible[cursor];
                        let view = match key {
                            'd' | 'D' => details::View::Diff,
                            'l' | 'L' => details::View::Log,
                            _ => details::View::Status,
                        };
                        term.clear_last_lines(display.line_count())?;
                        details::show(&term, Path::new(&items[item_index].0), check_refs, view)?;
                        display = SelectorDisplay::new(&term, items, ann, visible.len(), cursor);
                        let redraw = SelectorUpdate {
                            visible: &visible,
                            checked: &checked,
                            cursor,
                            selected_count,
                            search: &search,
                        };
                        display.draw(&term, &redraw)?;
                        continue;
                    }
                    Key::Enter if cursor == visible.len() && !visible.is_empty() => {
                        term.clear_last_lines(display.line_count())?;
                        break Ok(items
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| checked[*i])
                            .map(|(_, item)| item.clone())
                            .collect());
                    }
                    Key::Escape if !search.query.is_empty() => {
                        search.query.clear();
                        visible = matching_indices(items, &search.query);
                        cursor = visible.len();
                    }
                    Key::Escape | Key::Char('q') => {
                        term.clear_last_lines(display.line_count())?;
                        break Ok(vec![]);
                    }
                    _ => continue,
                }
            }

            let update = SelectorUpdate {
                visible: &visible,
                checked: &checked,
                cursor,
                selected_count,
                search: &search,
            };
            display.update(&term, items, ann, &update)?;
        }
    })();
    let cursor_result = term.show_cursor();
    if result.is_ok() {
        cursor_result?;
    }
    result
}

fn initially_checked(path: &str, branch: Option<&str>, ann: &WorktreeAnnotations) -> bool {
    let reason = worktree_reason(path, branch, ann);
    let dirty_blocked =
        ann.dirty.contains(path) && !ann.force && !ann.matches_default.contains(path);
    !ann.protected.contains_key(path)
        && !reason.is_kept()
        && !dirty_blocked
        && !ann.unchanged.contains(path)
        && reason != CandidateReason::Unchanged
        && (reason.is_auto_deletable()
            || (reason == CandidateReason::Stale
                && ann.local_only_commits.get(path).copied() == Some(0)
                && !ann.live_upstream.contains(path))
            || (matches!(reason, CandidateReason::Closed | CandidateReason::Detached)
                && ann.unique_commits.get(path).copied() == Some(0)))
}

fn parse_branch_list(output: &str, exclude: &str) -> Vec<String> {
    output
        .lines()
        .map(|l| {
            l.trim()
                .trim_start_matches("* ")
                .trim_start_matches("+ ")
                .to_string()
        })
        .filter(|b| b != exclude && !b.is_empty())
        .collect()
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct TestAnnotations {
    pub(super) reasons: HashMap<String, CandidateReason>,
    pub(super) dirty: HashSet<String>,
    pub(super) matches_default: HashSet<String>,
    pub(super) unchanged: HashSet<String>,
    pub(super) gone: HashSet<String>,
    pub(super) live_upstream: HashSet<String>,
    pub(super) commits: HashMap<String, CommitInfo>,
    pub(super) unique_commits: HashMap<String, usize>,
    pub(super) local_only_commits: HashMap<String, usize>,
    pub(super) ref_ages: HashMap<String, u64>,
    pub(super) prs: HashMap<String, PrInfo>,
    pub(super) heads: HashMap<String, String>,
    pub(super) protected: HashMap<String, &'static str>,
    pub(super) force: bool,
}

#[cfg(test)]
impl TestAnnotations {
    pub(super) fn as_ref(&self) -> WorktreeAnnotations<'_> {
        WorktreeAnnotations {
            reasons: &self.reasons,
            dirty: &self.dirty,
            matches_default: &self.matches_default,
            unchanged: &self.unchanged,
            gone: &self.gone,
            live_upstream: &self.live_upstream,
            commits: &self.commits,
            unique_commits: &self.unique_commits,
            local_only_commits: &self.local_only_commits,
            ref_ages: &self.ref_ages,
            prs: &self.prs,
            heads: &self.heads,
            protected: &self.protected,
            force: self.force,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_and_detached_with_unique_commits_are_not_initially_checked() {
        for (path, branch, gone, unique) in [
            ("/tmp/worktrees/closed", Some("closed"), true, Some(1)),
            ("/tmp/worktrees/detached", None, false, Some(1)),
            ("/tmp/worktrees/unknown", Some("unknown"), true, None),
        ] {
            let mut ann = TestAnnotations::default();
            if gone {
                ann.gone.insert(path.to_string());
            }
            if let Some(count) = unique {
                ann.unique_commits.insert(path.to_string(), count);
            }
            assert!(!initially_checked(path, branch, &ann.as_ref()));
        }
    }

    #[test]
    fn closed_without_unique_commits_is_initially_checked() {
        let path = "/tmp/worktrees/closed";
        let mut ann = TestAnnotations::default();
        ann.gone.insert(path.to_string());
        ann.unique_commits.insert(path.to_string(), 0);
        assert!(initially_checked(path, Some("closed"), &ann.as_ref()));
    }

    #[test]
    fn classify_pr_merge_only_keep_and_stale_rules() {
        let base_ctx = ClassifyContext {
            keep_configured: false,
            is_merged: false,
            is_unchanged: false,
            is_gone: false,
            live_upstream: false,
            pr: None,
            head_sha: Some("abc"),
            unique_commits: Some(2),
            non_merge_unique: Some(2),
            local_only_commits: Some(1),
            ref_age_secs: Some(3600),
            stale_after_secs: DEFAULT_STALE_DAYS * 86400,
        };

        // keep pattern wins over merged
        assert_eq!(
            classify_worktree(
                "/wt",
                Some("release-1"),
                ClassifyContext {
                    keep_configured: true,
                    is_merged: true,
                    ..base_ctx
                }
            ),
            CandidateReason::KeepConfigured
        );

        // open PR wins over merged
        let open_pr = PrInfo {
            state: PrState::Open,
            title: "WIP".into(),
            merged_at: None,
            head_sha: Some("abc".into()),
            number: Some(1),
        };
        assert_eq!(
            classify_worktree(
                "/wt",
                Some("feat"),
                ClassifyContext {
                    pr: Some(&open_pr),
                    is_merged: true,
                    ..base_ctx
                }
            ),
            CandidateReason::OpenPr
        );

        // merged PR at head -> MergedPr
        let merged_pr = PrInfo {
            state: PrState::Merged,
            title: "Ship".into(),
            merged_at: Some("2026-01-01".into()),
            head_sha: Some("abc".into()),
            number: Some(2),
        };
        assert_eq!(
            classify_worktree(
                "/wt",
                Some("feat"),
                ClassifyContext {
                    pr: Some(&merged_pr),
                    ..base_ctx
                }
            ),
            CandidateReason::MergedPr
        );

        // closed PR at head -> ClosedPr
        let closed_pr = PrInfo {
            state: PrState::Closed,
            title: "Drop".into(),
            merged_at: None,
            head_sha: Some("abc".into()),
            number: Some(3),
        };
        assert_eq!(
            classify_worktree(
                "/wt",
                Some("feat"),
                ClassifyContext {
                    pr: Some(&closed_pr),
                    ..base_ctx
                }
            ),
            CandidateReason::ClosedPr
        );

        // merge-only unique commits -> MergeOnly
        assert_eq!(
            classify_worktree(
                "/wt",
                Some("feat"),
                ClassifyContext {
                    non_merge_unique: Some(0),
                    ..base_ctx
                }
            ),
            CandidateReason::MergeOnly
        );

        // stale after threshold -> Stale
        assert_eq!(
            classify_worktree(
                "/wt",
                Some("feat"),
                ClassifyContext {
                    ref_age_secs: Some(8 * 86400),
                    ..base_ctx
                }
            ),
            CandidateReason::Stale
        );

        // stale disabled when staleDays = 0
        assert_eq!(
            classify_worktree(
                "/wt",
                Some("feat"),
                ClassifyContext {
                    ref_age_secs: Some(30 * 86400),
                    stale_after_secs: stale_secs(Some(0)),
                    ..base_ctx
                }
            ),
            CandidateReason::Kept
        );
    }

    #[test]
    fn dirty_worktree_matching_default_stays_initially_checked() {
        let path = "/tmp/wt/merged";
        let mut ann = TestAnnotations::default();
        ann.reasons
            .insert(path.to_string(), CandidateReason::Merged);
        ann.dirty.insert(path.to_string());
        ann.matches_default.insert(path.to_string());
        assert!(initially_checked(path, Some("merged"), &ann.as_ref()));

        ann.matches_default.clear();
        assert!(!initially_checked(path, Some("merged"), &ann.as_ref()));
    }

    #[test]
    fn stale_only_auto_selects_without_local_commits_or_live_upstream() {
        let path = "/tmp/wt/stale";
        let mut ann = TestAnnotations::default();
        ann.reasons.insert(path.to_string(), CandidateReason::Stale);
        ann.local_only_commits.insert(path.to_string(), 0);
        assert!(initially_checked(path, Some("stale"), &ann.as_ref()));

        ann.local_only_commits.insert(path.to_string(), 1);
        assert!(!initially_checked(path, Some("stale"), &ann.as_ref()));

        ann.local_only_commits.insert(path.to_string(), 0);
        ann.live_upstream.insert(path.to_string());
        assert!(!initially_checked(path, Some("stale"), &ann.as_ref()));
    }

    #[test]
    fn delete_branches_keeps_branch_that_moved_after_snapshot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.name", "Test"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "commit.gpgsign", "false"],
            vec!["commit", "-q", "--allow-empty", "-m", "initial"],
            vec!["branch", "topic"],
        ] {
            git::git_in(root, &args).unwrap();
        }
        let snapshot_oid = git::git_output_in(root, &["rev-parse", "refs/heads/topic"]).unwrap();
        let initial_refs = git::ref_targets(root).unwrap();

        // Simulate another process advancing `topic` to a new commit before branch deletion.
        git::git_in(root, &["checkout", "-q", "topic"]).unwrap();
        git::git_in(root, &["commit", "-q", "--allow-empty", "-m", "new work"]).unwrap();
        let new_oid = git::git_output_in(root, &["rev-parse", "HEAD"]).unwrap();
        git::git_in(root, &["checkout", "-q", "main"]).unwrap();

        let failures = delete_branches(
            root,
            &[("topic".to_string(), Some(snapshot_oid))],
            Some(&initial_refs),
        );
        assert!(
            failures.contains_key("topic"),
            "moved branch should report a failure warning"
        );
        assert_eq!(
            git::git_output_in(root, &["rev-parse", "refs/heads/topic"]).unwrap(),
            new_oid,
            "moved branch must not be deleted"
        );
    }

    mod pbt {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            /// Mirrors `WakuFormal.CleanPolicy` theorems across all boolean combinations.
            #[test]
            fn initially_checked_satisfies_formal_policy(
                has_branch in any::<bool>(),
                is_gone in any::<bool>(),
                is_unchanged in any::<bool>(),
                is_dirty in any::<bool>(),
                is_protected in any::<bool>(),
                unique in prop::option::of(0usize..10),
                force in any::<bool>(),
            ) {
                let path = "/tmp/wt/test";
                let mut test_ann = TestAnnotations {
                    force,
                    ..TestAnnotations::default()
                };
                if is_dirty {
                    test_ann.dirty.insert(path.to_string());
                }
                if is_unchanged {
                    test_ann.unchanged.insert(path.to_string());
                }
                if is_gone {
                    test_ann.gone.insert(path.to_string());
                }
                if is_protected {
                    test_ann.protected.insert(path.to_string(), "active agent");
                }
                if let Some(c) = unique {
                    test_ann.unique_commits.insert(path.to_string(), c);
                }
                let ann = test_ann.as_ref();
                let branch = has_branch.then_some("topic");
                let checked = initially_checked(path, branch, &ann);
                let reason = worktree_reason(path, branch, &ann);

                if is_protected {
                    prop_assert!(!checked);
                }
                if is_dirty && !force {
                    prop_assert!(!checked);
                }
                if is_unchanged {
                    prop_assert!(!checked);
                }
                if reason != CandidateReason::Merged && unique != Some(0) {
                    prop_assert!(!checked);
                }
                let expected = !is_protected
                    && (!is_dirty || force)
                    && !is_unchanged
                    && (reason == CandidateReason::Merged || unique == Some(0));
                prop_assert_eq!(checked, expected);
            }
        }
    }
}
