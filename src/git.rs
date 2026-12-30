use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};

mod merge;

pub use merge::merge_noop_results;

/// Run a git command with a specific working directory.
pub fn git_output_in(dir: &Path, args: &[&str]) -> Result<String> {
    let stdout = git_output_raw_in(dir, args)?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}

pub fn git_output_raw_in(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| format!("failed to execute: git {}", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(output.stdout)
}

/// Return the subset of `paths` that the repository's ignore rules exclude.
pub fn check_ignore_in(dir: &Path, paths: &[PathBuf]) -> Result<HashSet<PathBuf>> {
    use std::ffi::OsString;
    use std::io::Write;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::process::Stdio;

    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    let mut child = Command::new("git")
        .args(["check-ignore", "-z", "--stdin"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to execute: git check-ignore")?;
    let mut stdin = child
        .stdin
        .take()
        .context("git check-ignore has no stdin")?;
    let (output, written) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || -> std::io::Result<()> {
            for path in paths {
                stdin.write_all(path.as_os_str().as_bytes())?;
                stdin.write_all(b"\0")?;
            }
            Ok(())
        });
        let output = child.wait_with_output();
        (output, writer.join().unwrap())
    });
    let output = output.context("failed to wait for git check-ignore")?;
    // Exit status 1 means that none of the paths are ignored.
    if !matches!(output.status.code(), Some(0 | 1)) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git check-ignore failed: {}", stderr.trim());
    }
    written.context("failed to write to git check-ignore")?;
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| PathBuf::from(OsString::from_vec(path.to_vec())))
        .collect())
}

/// Run a git command with a specific working directory and ignore stdout.
pub fn git_in(dir: &Path, args: &[&str]) -> Result<()> {
    git_output_in(dir, args).map(|_| ())
}

pub fn fetch_origin(dir: &Path) -> Result<()> {
    let args = ["fetch", "--prune", "origin"];
    let mut retry_delays = [100, 200].into_iter();

    loop {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("LC_ALL", "C")
            .output()
            .context("failed to execute: git fetch --prune origin")?;
        if !output.status.success()
            && is_fetch_ref_update_race(&String::from_utf8_lossy(&output.stderr))
        {
            if let Some(delay) = retry_delays.next() {
                std::thread::sleep(Duration::from_millis(delay));
                continue;
            }
        }
        return parse_git_output(&output, &args).map(|_| ());
    }
}

fn is_fetch_ref_update_race(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        line.starts_with("error: cannot lock ref '")
            && line.contains("': is at ")
            && line.contains(" but expected ")
    })
}

fn parse_git_output(output: &std::process::Output, args: &[&str]) -> Result<String> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Read all git config entries matching a POSIX regexp pattern in a specific directory.
pub fn config_get_regexp_in(dir: &Path, pattern: &str) -> Result<Vec<(String, String)>> {
    // -z delimits entries with NUL and key/value with \n, so values
    // containing newlines survive parsing.
    let output = Command::new("git")
        .args(["config", "-z", "--get-regexp", pattern])
        .current_dir(dir)
        .output()
        .with_context(|| format!("failed to execute: git config --get-regexp {pattern}"))?;
    if !output.status.success() {
        if output.status.code() == Some(1) {
            return Ok(vec![]);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "git config --get-regexp {pattern} failed: {}",
            stderr.trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
            (key.to_string(), value.to_string())
        })
        .collect())
}

/// Read all git config entries matching a POSIX regexp pattern in one call.
pub fn config_get_regexp(pattern: &str) -> Result<Vec<(String, String)>> {
    config_get_regexp_in(&std::env::current_dir()?, pattern)
}

/// Load the first-parent commit hashes of `ref_name` into a HashSet.
/// Called once, then shared across all branch divergence checks.
pub fn first_parent_commits(dir: &Path, ref_name: &str) -> HashSet<String> {
    git_output_in(dir, &["rev-list", "--first-parent", ref_name])
        .unwrap_or_default()
        .lines()
        .map(|s| s.to_string())
        .collect()
}

pub fn branch_exists(dir: &Path, branch: &str) -> bool {
    git_output_in(
        dir,
        &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
    )
    .is_ok()
}

pub fn remote_branch_exists(dir: &Path, branch: &str) -> bool {
    git_output_in(
        dir,
        &[
            "rev-parse",
            "--verify",
            &format!("refs/remotes/origin/{branch}"),
        ],
    )
    .is_ok()
}

pub fn branch_refs_exist(dir: &Path, branch: &str) -> Result<(bool, bool)> {
    if let Some(found) = try_branch_refs_exist_fast(dir, branch) {
        return Ok(found);
    }
    let local = format!("refs/heads/{branch}");
    let remote = format!("refs/remotes/origin/{branch}");
    let refs = git_output_in(
        dir,
        &["for-each-ref", "--format=%(refname)", "--", &local, &remote],
    )?;
    Ok((
        refs.lines().any(|name| name == local),
        refs.lines().any(|name| name == remote),
    ))
}

fn try_branch_refs_exist_fast(dir: &Path, branch: &str) -> Option<(bool, bool)> {
    if std::env::var_os("GIT_DIR").is_some() || std::env::var_os("GIT_COMMON_DIR").is_some() {
        return None;
    }
    if !is_simple_ref_suffix(branch) {
        return None;
    }
    let git_dir = dir.join(".git");
    if !git_dir.is_dir() || !git_dir.join("refs").is_dir() || git_dir.join("reftable").exists() {
        return None;
    }

    let local_rel = format!("refs/heads/{branch}");
    let remote_rel = format!("refs/remotes/origin/{branch}");
    let mut local = loose_ref_exists(&git_dir, &local_rel);
    let mut remote = loose_ref_exists(&git_dir, &remote_rel);

    if !local || !remote {
        let packed = git_dir.join("packed-refs");
        match std::fs::read_to_string(&packed) {
            Ok(contents) => {
                for line in contents.lines() {
                    if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                        continue;
                    }
                    if let Some((_, refname)) = line.split_once(' ') {
                        if !local && refname == local_rel {
                            local = true;
                        } else if !remote && refname == remote_rel {
                            remote = true;
                        }
                        if local && remote {
                            break;
                        }
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }

    Some((local, remote))
}

fn is_simple_ref_suffix(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with('/')
        && !branch.ends_with('/')
        && !branch.contains("..")
        && !branch.contains("//")
        && !branch.bytes().any(|b| {
            b <= 0x20 || b == 0x7f || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        })
}

fn loose_ref_exists(git_dir: &Path, ref_rel: &str) -> bool {
    std::fs::symlink_metadata(git_dir.join(ref_rel)).is_ok_and(|meta| !meta.is_dir())
}

pub fn remote_default_branch_ref(dir: &Path) -> Result<String> {
    git_output_in(
        dir,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
}

/// Resolve the expected upstream tracking ref from `(remote, merge)` config values.
/// Mirrors `WakuFormal.CleanPolicy.expectedUpstreamRef`.
pub fn expected_upstream_ref(
    remote: Option<&str>,
    merge: Option<&str>,
    branch: &str,
) -> Option<String> {
    let remote = remote?.trim();
    if remote.is_empty() {
        return None;
    }
    let merge = merge.map(str::trim).filter(|m| !m.is_empty());
    if remote == "." {
        let merge = merge?;
        if merge.starts_with("refs/") {
            Some(merge.to_string())
        } else {
            Some(format!("refs/heads/{merge}"))
        }
    } else {
        match merge {
            Some(m) => {
                if let Some(name) = m.strip_prefix("refs/heads/") {
                    Some(format!("refs/remotes/{remote}/{name}"))
                } else if m.starts_with("refs/remotes/") {
                    Some(m.to_string())
                } else {
                    Some(format!("refs/remotes/{remote}/{m}"))
                }
            }
            None => Some(format!("refs/remotes/{remote}/{branch}")),
        }
    }
}

/// Check if a branch's upstream tracking ref has been deleted (gone).
/// Returns true only when the branch has a configured upstream whose resolved
/// tracking ref no longer exists.
pub fn has_upstream_gone(dir: &Path, branch: &str) -> bool {
    let remote = git_output_in(dir, &["config", &format!("branch.{branch}.remote")]).ok();
    let merge = git_output_in(dir, &["config", &format!("branch.{branch}.merge")]).ok();
    let Some(expected_ref) = expected_upstream_ref(remote.as_deref(), merge.as_deref(), branch)
    else {
        return false;
    };
    git_output_in(dir, &["rev-parse", "--verify", &expected_ref]).is_err()
}

/// Check if a branch has diverged from main's first-parent line.
/// `first_parents` should be pre-computed via `first_parent_commits`.
pub fn has_branch_diverged(dir: &Path, first_parents: &HashSet<String>, branch: &str) -> bool {
    let branch_tip = match git_output_in(dir, &["rev-parse", branch]) {
        Ok(tip) => tip,
        Err(_) => return false,
    };
    !first_parents.contains(&branch_tip)
}

pub fn ref_oids(dir: &Path) -> Result<HashMap<String, String>> {
    Ok(ref_targets(dir)?
        .into_iter()
        .map(|(name, target)| (name, target.commit))
        .collect())
}

pub fn ref_targets(dir: &Path) -> Result<HashMap<String, MergeTarget>> {
    let raw = git_output_in(
        dir,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(tree)",
            "refs/heads/",
            "refs/remotes/",
        ],
    )?;
    Ok(raw
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\0');
            let name = parts.next()?;
            let commit = parts.next()?;
            let tree = parts.next()?;
            Some((
                name.to_string(),
                MergeTarget {
                    commit: commit.to_string(),
                    tree: tree.to_string(),
                },
            ))
        })
        .collect())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeTarget {
    pub commit: String,
    pub tree: String,
}

pub fn merge_target(dir: &Path, reference: &str) -> Result<MergeTarget> {
    let raw = git_output_in(
        dir,
        &[
            "rev-parse",
            &format!("{reference}^{{commit}}"),
            &format!("{reference}^{{tree}}"),
        ],
    )?;
    let (commit, tree) = raw.split_once('\n').context("missing target tree")?;
    Ok(MergeTarget {
        commit: commit.to_string(),
        tree: tree.to_string(),
    })
}

/// Check if merging `source` into `target` would be a no-op (detects squash merges).
/// Uses `git merge-tree --write-tree` (requires git 2.38+).
pub fn is_merge_noop(dir: &Path, target: &str, source: &str) -> Result<bool> {
    is_merge_noop_with_target(dir, &merge_target(dir, target)?, source)
}

pub fn is_merge_noop_with_target(dir: &Path, target: &MergeTarget, source: &str) -> Result<bool> {
    let output = Command::new("git")
        .args(["merge-tree", "--write-tree", &target.commit, source])
        .current_dir(dir)
        .output()
        .with_context(|| {
            format!(
                "failed to execute: git merge-tree {} {source}",
                target.commit
            )
        })?;
    if !output.status.success() {
        return Ok(false);
    }
    let merge_tree = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    Ok(merge_tree == target.tree)
}

/// Return (relative_date, subject) for the most recent commit in `dir`.
pub fn last_commit_info(dir: &Path) -> Option<(String, String)> {
    let raw = git_output_in(dir, &["log", "-1", "--format=%cr%x00%s"]).ok()?;
    let (date, subject) = raw.split_once('\x00')?;
    Some((date.to_string(), subject.to_string()))
}

pub fn commit_info(dir: &Path, commits: &[&str]) -> Result<HashMap<String, (String, String)>> {
    if commits.is_empty() {
        return Ok(HashMap::new());
    }
    let mut args = vec!["log", "--no-walk=unsorted", "--format=%H%x00%cr%x00%s"];
    args.extend_from_slice(commits);
    args.push("--");
    let raw = git_output_in(dir, &args)?;
    Ok(raw
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\0');
            Some((
                parts.next()?.to_string(),
                (parts.next()?.to_string(), parts.next()?.to_string()),
            ))
        })
        .collect())
}

/// Return commits reachable from HEAD but not from any target ref.
pub fn unique_commit_count(dir: &Path, target_refs: &[String]) -> Option<usize> {
    let mut args = vec!["rev-list", "--count", "HEAD", "--not"];
    args.extend(target_refs.iter().map(String::as_str));
    git_output_in(dir, &args).ok()?.parse::<usize>().ok()
}

/// Key counts by commit ID so a moved branch cannot reuse another tip's count.
pub fn unique_commit_counts(
    dir: &Path,
    target: &str,
    branches: &[&str],
) -> Result<HashMap<String, usize>> {
    Ok(branch_ahead_counts(dir, target, branches)?
        .into_values()
        .collect())
}

/// Return `branch -> (tip_oid, ahead_count)` relative to `target` in one `for-each-ref`.
/// Branches with `ahead_count == 0` are merged into `target`.
pub fn branch_ahead_counts(
    dir: &Path,
    target: &str,
    branches: &[&str],
) -> Result<HashMap<String, (String, usize)>> {
    if branches.is_empty() {
        return Ok(HashMap::new());
    }
    let patterns: Vec<_> = branches
        .iter()
        .map(|branch| format!("refs/heads/{branch}"))
        .collect();
    let format = format!("--format=%(refname)%00%(objectname)%00%(ahead-behind:{target})");
    let mut args = vec!["for-each-ref", &format, "--"];
    args.extend(patterns.iter().map(String::as_str));
    let raw = git_output_in(dir, &args)?;
    raw.lines()
        .map(|line| {
            let mut parts = line.splitn(3, '\0');
            let refname = parts.next().context("missing refname")?;
            let branch = refname
                .strip_prefix("refs/heads/")
                .context("unexpected refname")?;
            let tip = parts.next().context("missing commit oid")?;
            let counts = parts.next().context("missing commit count")?;
            let (ahead, _) = counts.split_once(' ').context("missing behind count")?;
            Ok((
                branch.to_string(),
                (
                    tip.to_string(),
                    ahead.parse().context("invalid ahead count")?,
                ),
            ))
        })
        .collect()
}

/// Parse `git worktree list --porcelain` output into (path, branch) pairs.
pub fn worktree_list(dir: &Path) -> Result<Vec<(String, Option<String>)>> {
    Ok(worktree_details(dir)?
        .into_iter()
        .map(|worktree| (worktree.path, worktree.branch))
        .collect())
}

pub struct WorktreeDetails {
    pub path: String,
    pub branch: Option<String>,
    pub head: Option<String>,
}

pub fn worktree_details(dir: &Path) -> Result<Vec<WorktreeDetails>> {
    let raw = git_output_in(dir, &["worktree", "list", "--porcelain"])?;
    let mut result = Vec::new();
    let mut current_path = None;
    let mut current_head = None;

    for line in raw.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current_path = Some(path.to_string());
            current_head = None;
        } else if let Some(head) = line.strip_prefix("HEAD ") {
            current_head = Some(head.to_string());
        } else if let Some(branch_ref) = line.strip_prefix("branch ") {
            if let Some(path) = current_path.take() {
                let branch = branch_ref
                    .strip_prefix("refs/heads/")
                    .unwrap_or(branch_ref)
                    .to_string();
                result.push(WorktreeDetails {
                    path,
                    branch: Some(branch),
                    head: current_head.take(),
                });
            }
        } else if line.is_empty() {
            if let Some(path) = current_path.take() {
                result.push(WorktreeDetails {
                    path,
                    branch: None,
                    head: current_head.take(),
                });
            }
        }
    }
    if let Some(path) = current_path.take() {
        result.push(WorktreeDetails {
            path,
            branch: None,
            head: current_head,
        });
    }
    Ok(result)
}

/// Execute a command, replacing the current process (Unix exec).
pub fn exec_command(program: &str, args: &[&str], dir: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let err = Command::new(program).args(args).current_dir(dir).exec();
    bail!("exec {} failed: {}", program, err)
}

/// Run `git worktree <args>` as a passthrough, inheriting stdio.
pub fn git_passthrough(args: &[String]) -> Result<i32> {
    let mut child_args = vec!["worktree".to_string()];
    child_args.extend_from_slice(args);
    let status = Command::new("git")
        .args(&child_args)
        .status()
        .with_context(|| format!("failed to execute: git {}", child_args.join(" ")))?;
    Ok(status.code().unwrap_or(1))
}

/// Check whether HEAD points to an existing commit (false for an unborn branch).
pub fn has_head_commit(dir: &Path) -> Result<bool> {
    let error = match git_output_in(dir, &["rev-parse", "--verify", "HEAD^{commit}"]) {
        Ok(_) => return Ok(true),
        Err(error) => error,
    };
    let Ok(branch) = git_output_in(dir, &["symbolic-ref", "--quiet", "HEAD"]) else {
        return Err(error);
    };
    if !branch.starts_with("refs/heads/") {
        return Err(error);
    }
    let output = Command::new("git")
        .args(["show-ref", "--verify", "--quiet", &branch])
        .current_dir(dir)
        .output()
        .context("failed to check the current branch")?;
    if output.status.code() == Some(1) {
        Ok(false)
    } else {
        Err(error)
    }
}

pub fn git_common_dir(dir: &Path) -> Result<PathBuf> {
    let raw = git_output_in(dir, &["rev-parse", "--git-common-dir"])?;
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(dir.join(path))
    }
}

/// Parse a duration string like `300`, `60s`, `5m`, or `2h` into seconds.
pub fn parse_duration_secs(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let (number, unit) = match raw.char_indices().last()? {
        (i, 's') => (&raw[..i], 1),
        (i, 'm') => (&raw[..i], 60),
        (i, 'h') => (&raw[..i], 60 * 60),
        _ => (raw, 1),
    };
    number.parse::<u64>().ok()?.checked_mul(unit)
}

/// Seconds since this repository last fetched, from `FETCH_HEAD`'s mtime.
pub fn secs_since_last_fetch(dir: &Path) -> Option<u64> {
    let path = git_output_in(dir, &["rev-parse", "--git-path", "FETCH_HEAD"]).ok()?;
    let modified = std::fs::metadata(dir.join(path)).ok()?.modified().ok()?;
    SystemTime::now()
        .duration_since(modified)
        .ok()
        .map(|age| age.as_secs())
}

/// Seconds since each local branch ref last moved (read directly from reflogs).
pub fn ref_ages_secs(git_dir: &Path) -> HashMap<String, u64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut out = HashMap::new();
    walk_reflogs(&git_dir.join("logs/refs/heads"), "", now, &mut out);
    out
}

fn walk_reflogs(dir: &Path, prefix: &str, now: u64, out: &mut HashMap<String, u64>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        if path.is_dir() {
            let next = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            walk_reflogs(&path, &next, now, out);
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(line) = raw.lines().next_back() else {
            continue;
        };
        let Some(unix) = parse_reflog_line_unix(line) else {
            continue;
        };
        let key = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        if let Some(age) = now.checked_sub(unix) {
            out.insert(key, age);
        }
    }
}

pub fn parse_reflog_line_unix(line: &str) -> Option<u64> {
    let idx = line.find("> ")?;
    let rest = line.get(idx + 2..)?;
    rest.split_whitespace().next()?.parse().ok()
}

/// Format an age in seconds compactly (`<1m`, `5m`, `2h`, `9d`).
pub fn format_age(secs: Option<u64>) -> Option<String> {
    let secs = secs?;
    if secs < 60 {
        Some("<1m".into())
    } else if secs < 3600 {
        Some(format!("{}m", secs / 60))
    } else if secs < 86400 {
        Some(format!("{}h", secs / 3600))
    } else {
        Some(format!("{}d", secs / 86400))
    }
}

/// Match a branch name against a pattern supporting `*` wildcards.
pub fn wildcard_match(pattern: &str, name: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == name;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut rest = name;
    if !parts[0].is_empty() {
        if let Some(stripped) = rest.strip_prefix(parts[0]) {
            rest = stripped;
        } else {
            return false;
        }
    }
    for (i, part) in parts.iter().enumerate().skip(1) {
        if part.is_empty() {
            if i == parts.len() - 1 {
                return true;
            }
            continue;
        }
        if i == parts.len() - 1 {
            return rest.ends_with(part);
        }
        if let Some(idx) = rest.find(part) {
            rest = &rest[idx + part.len()..];
        } else {
            return false;
        }
    }
    true
}

/// Commits reachable from `revs` that no base ref or fetched remote ref can reach.
pub fn commits_on_no_remote(
    dir: &Path,
    exclude_refs: &[String],
    revs: &[String],
) -> Option<HashSet<String>> {
    if revs.is_empty() {
        return Some(HashSet::new());
    }
    let mut args = vec!["rev-list"];
    args.extend(revs.iter().map(String::as_str));
    args.push("--not");
    args.extend(exclude_refs.iter().map(String::as_str));
    args.extend([
        "--remotes",
        "--glob=refs/prefetch/*",
        "--glob=refs/pull/*",
        "--glob=refs/*/pull/*",
    ]);
    Some(
        git_output_in(dir, &args)
            .ok()?
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

/// Unique commit SHAs and count of non-merge unique commits for `rev` relative to `exclude_refs`.
pub fn unique_commits_and_non_merge(
    dir: &Path,
    rev: &str,
    exclude_refs: &[String],
) -> Option<(Vec<String>, usize)> {
    let mut args = vec!["log", "--format=%H%x00%P", rev, "--not"];
    args.extend(exclude_refs.iter().map(String::as_str));
    let raw = git_output_in(dir, &args).ok()?;
    let mut shas = Vec::new();
    let mut non_merge = 0usize;
    for line in raw.lines().filter(|line| !line.is_empty()) {
        let Some((sha, parents)) = line.split_once('\0') else {
            continue;
        };
        shas.push(sha.to_string());
        if parents.split_whitespace().count() <= 1 {
            non_merge += 1;
        }
    }
    Some((shas, non_merge))
}

/// True only when working files match `reference`, the index adds no unique
/// content beyond HEAD or `reference`, and there are no untracked non-artifact
/// files or dirty submodules.
pub fn worktree_matches_ref(dir: &Path, reference: &str, waku_artifacts: &[&str]) -> bool {
    let status = Command::new("git")
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
            "--no-renames",
        ])
        .current_dir(dir)
        .output();
    let Ok(status) = status else {
        return false;
    };
    if !status.status.success() {
        return false;
    }
    let Ok(text) = std::str::from_utf8(&status.stdout) else {
        return false;
    };
    let prefixes: Vec<String> = waku_artifacts.iter().map(|e| format!("{e}/")).collect();
    let is_artifact = |path: &str| {
        waku_artifacts.contains(&path) || prefixes.iter().any(|p| path.starts_with(p.as_str()))
    };
    for entry in text.split_terminator('\0') {
        let bytes = entry.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' {
            return false;
        }
        let path = &entry[3..];
        if is_artifact(path) {
            continue;
        }
        if bytes[0] == b'?'
            || bytes[1] == b'?'
            || bytes[0].is_ascii_lowercase()
            || bytes[1].is_ascii_lowercase()
        {
            return false;
        }
    }
    let exclusions: Vec<String> = waku_artifacts
        .iter()
        .filter(|e| e.split('/').all(|c| !c.is_empty() && c != "." && c != ".."))
        .map(|e| format!(":(top,literal,exclude){e}"))
        .collect();
    let diff_matches = |target: &str, cached: bool| {
        let mut diff = Command::new("git");
        diff.args([
            "--no-optional-locks",
            "diff",
            "--quiet",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
        ]);
        if cached {
            diff.arg("--cached");
        }
        diff.arg(target).arg("--");
        for excl in &exclusions {
            diff.arg(excl);
        }
        diff.current_dir(dir).status().is_ok_and(|s| s.success())
    };
    diff_matches(reference, false) && (diff_matches(reference, true) || diff_matches("HEAD", true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn fetch_retries_only_ref_value_races() {
        assert!(is_fetch_ref_update_race(
            "From /tmp/origin\nerror: cannot lock ref 'refs/remotes/origin/main': is at abc but expected def\n"
        ));
        for stderr in [
            "fatal: Authentication failed",
            "fatal: unable to access remote: Could not resolve host",
            "error: cannot lock ref 'refs/remotes/origin/main': Unable to create 'main.lock': File exists",
            "error: cannot lock ref 'refs/remotes/origin/main': Permission denied",
            "error: cannot lock ref 'refs/remotes/origin/topic/child': 'refs/remotes/origin/topic' exists; cannot create 'refs/remotes/origin/topic/child'",
            "error: cannot lock ref 'refs/remotes/origin/main': is at abc\nunrelated but expected def",
        ] {
            assert!(!is_fetch_ref_update_race(stderr), "{stderr}");
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        git_output_in(dir, args).unwrap()
    }

    fn setup_repo() -> TempDir {
        let tmp = TempDir::new().unwrap();
        git(tmp.path(), &["init", "-q", "-b", "main"]);
        git(tmp.path(), &["config", "user.email", "test@example.com"]);
        git(tmp.path(), &["config", "user.name", "Test"]);
        git(tmp.path(), &["commit", "--allow-empty", "-qm", "initial"]);
        tmp
    }

    #[test]
    fn branch_refs_exist_requires_exact_local_and_remote_names() {
        let tmp = setup_repo();
        let repo = tmp.path();
        git(repo, &["branch", "feature/nested"]);
        git(
            repo,
            &["update-ref", "refs/remotes/origin/feature/nested", "HEAD"],
        );
        assert_eq!(branch_refs_exist(repo, "feature").unwrap(), (false, false));
        assert_eq!(
            branch_refs_exist(repo, "feature/nested").unwrap(),
            (true, true)
        );
        git(repo, &["branch", "local-only"]);
        git(
            repo,
            &["update-ref", "refs/remotes/origin/remote-only", "HEAD"],
        );
        assert_eq!(
            branch_refs_exist(repo, "local-only").unwrap(),
            (true, false)
        );
        assert_eq!(
            branch_refs_exist(repo, "remote-only").unwrap(),
            (false, true)
        );
    }

    #[test]
    fn commit_and_worktree_metadata_include_detached_heads() {
        let tmp = setup_repo();
        let repo = tmp.path();
        let initial = git(repo, &["rev-parse", "HEAD"]);
        let worktree_root = TempDir::new().unwrap();
        let branch_path = worktree_root.path().join("branch");
        let detached_path = worktree_root.path().join("detached");
        git(
            repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                branch_path.to_str().unwrap(),
            ],
        );
        git(
            &branch_path,
            &[
                "commit",
                "--allow-empty",
                "-qm",
                "feature subject\ncontinued subject\n\nbody",
            ],
        );
        let feature = git(&branch_path, &["rev-parse", "HEAD"]);
        git(
            repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                detached_path.to_str().unwrap(),
                &initial,
            ],
        );
        git(repo, &["update-ref", "refs/remotes/origin/main", &initial]);

        let refs = ref_oids(repo).unwrap();
        assert_eq!(refs.get("refs/heads/feature"), Some(&feature));
        assert_eq!(refs.get("refs/remotes/origin/main"), Some(&initial));
        let details = worktree_details(repo).unwrap();
        let detached_path = detached_path.canonicalize().unwrap();
        let detached = details
            .iter()
            .find(|worktree| {
                worktree.path == detached_path.canonicalize().unwrap().to_string_lossy()
            })
            .unwrap();
        assert_eq!(detached.branch, None);
        assert_eq!(detached.head.as_ref(), Some(&initial));
        let branched = details
            .iter()
            .find(|worktree| worktree.branch.as_deref() == Some("feature"))
            .unwrap();
        assert_eq!(branched.head.as_ref(), Some(&feature));
        let commits = commit_info(repo, &[&initial, &feature]).unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits.get(&initial), last_commit_info(repo).as_ref());
        assert_eq!(
            commits.get(&feature),
            last_commit_info(&branch_path).as_ref()
        );
    }

    #[test]
    fn cached_merge_target_preserves_squash_and_conflict_checks() {
        let tmp = setup_repo();
        let repo = tmp.path();
        git(repo, &["checkout", "-qb", "feature"]);
        std::fs::write(repo.join("feature.txt"), "feature").unwrap();
        git(repo, &["add", "feature.txt"]);
        git(repo, &["commit", "-qm", "feature"]);
        git(repo, &["checkout", "-q", "main"]);
        let before_merge = merge_target(repo, "main").unwrap();
        assert!(!is_merge_noop_with_target(repo, &before_merge, "feature").unwrap());
        std::fs::write(repo.join("feature.txt"), "feature").unwrap();
        git(repo, &["add", "feature.txt"]);
        git(repo, &["commit", "-qm", "squash feature"]);
        let after_merge = merge_target(repo, "main").unwrap();
        assert!(is_merge_noop_with_target(repo, &after_merge, "feature").unwrap());
        std::fs::write(repo.join("feature.txt"), "conflict").unwrap();
        git(repo, &["commit", "-qam", "conflicting main change"]);
        assert!(
            !is_merge_noop_with_target(repo, &merge_target(repo, "main").unwrap(), "feature")
                .unwrap()
        );
    }

    #[test]
    fn config_get_regexp_in_preserves_newlines_in_values() {
        let tmp = TempDir::new().expect("failed to create tempdir");
        for args in [
            vec!["init", "-q"],
            vec!["config", "waku.command.editor", "nvim\n--clean"],
        ] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(tmp.path())
                .status()
                .expect("failed to run git");
            assert!(status.success(), "git {args:?} should succeed");
        }

        // The ambient global config may add unrelated waku.* entries; only
        // the key set above matters here.
        let entries = config_get_regexp_in(tmp.path(), r"^waku\.").unwrap();
        let value = entries
            .iter()
            .find(|(k, _)| k == "waku.command.editor")
            .map(|(_, v)| v.as_str());
        assert_eq!(value, Some("nvim\n--clean"));
    }

    #[test]
    fn unique_commit_counts_match_git_for_diverged_and_shared_branch_tips() {
        let tmp = setup_repo();
        let repo = tmp.path();
        if git_output_in(
            repo,
            &[
                "for-each-ref",
                "--format=%(ahead-behind:HEAD)",
                "refs/heads/main",
            ],
        )
        .is_err()
        {
            return;
        }
        git(repo, &["checkout", "-qb", "topic-a"]);
        git(repo, &["commit", "--allow-empty", "-qm", "a1"]);
        git(repo, &["commit", "--allow-empty", "-qm", "a2"]);
        git(repo, &["branch", "topic-alias"]);
        let topic_a = git(repo, &["rev-parse", "HEAD"]);
        git(repo, &["checkout", "-q", "main"]);
        git(repo, &["commit", "--allow-empty", "-qm", "main"]);
        let main = git(repo, &["rev-parse", "HEAD"]);
        git(repo, &["checkout", "-qb", "topic-b"]);
        git(repo, &["commit", "--allow-empty", "-qm", "b1"]);
        let topic_b = git(repo, &["rev-parse", "HEAD"]);

        let branches = ["topic-a", "topic-alias", "topic-b", "main", "missing"];
        let counts = unique_commit_counts(repo, &main, &branches).unwrap();
        assert_eq!(
            counts,
            HashMap::from([(topic_a, 2), (topic_b, 1), (main, 0)])
        );
        for branch in &branches[..4] {
            let tip = git(repo, &["rev-parse", branch]);
            let count: usize = git(repo, &["rev-list", "--count", branch, "--not", "main"])
                .parse()
                .unwrap();
            assert_eq!(counts.get(&tip), Some(&count));
        }
        assert!(unique_commit_counts(repo, "main", &[]).unwrap().is_empty());
    }

    #[test]
    fn unique_commit_count_excludes_union_of_target_histories() {
        let tmp = TempDir::new().expect("failed to create tempdir");
        let repo = tmp.path();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
            vec!["commit", "--allow-empty", "-q", "-m", "initial"],
            vec!["checkout", "-q", "-b", "target-a"],
            vec!["commit", "--allow-empty", "-q", "-m", "target a"],
            vec!["branch", "combined"],
            vec!["checkout", "-q", "main"],
            vec!["checkout", "-q", "-b", "target-b"],
            vec!["commit", "--allow-empty", "-q", "-m", "target b"],
            vec!["checkout", "-q", "combined"],
            vec!["merge", "-q", "--no-ff", "target-b", "-m", "merge targets"],
        ] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(repo)
                .status()
                .expect("failed to run git");
            assert!(status.success(), "git {args:?} should succeed");
        }

        assert_eq!(
            unique_commit_count(repo, &["target-a".to_string(), "target-b".to_string()]),
            Some(1)
        );
    }

    #[test]
    fn branch_refs_exist_fast_path_checks_loose_and_packed_refs() {
        let tmp = TempDir::new().expect("failed to create tempdir");
        let repo = tmp.path();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
            vec!["config", "commit.gpgsign", "false"],
            vec!["commit", "--allow-empty", "-q", "-m", "initial"],
            vec!["branch", "loose-only"],
            vec!["branch", "packed-branch"],
        ] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(repo)
                .status()
                .expect("failed to run git");
            assert!(status.success(), "git {args:?} should succeed");
        }
        let oid = git_output_in(repo, &["rev-parse", "HEAD"]).unwrap();
        let remote_ref = repo.join(".git/refs/remotes/origin/packed-branch");
        std::fs::create_dir_all(remote_ref.parent().unwrap()).unwrap();
        std::fs::write(&remote_ref, format!("{oid}\n")).unwrap();
        git_in(repo, &["pack-refs", "--all"]).unwrap();
        // Recreate a fresh loose-only branch after packing.
        git_in(repo, &["branch", "fresh-loose"]).unwrap();

        assert_eq!(
            try_branch_refs_exist_fast(repo, "fresh-loose"),
            Some((true, false))
        );
        assert_eq!(
            try_branch_refs_exist_fast(repo, "packed-branch"),
            Some((true, true))
        );
        assert_eq!(
            try_branch_refs_exist_fast(repo, "missing-branch"),
            Some((false, false))
        );
        assert_eq!(try_branch_refs_exist_fast(repo, "bad..name"), None);
    }
}
