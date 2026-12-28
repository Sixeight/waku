use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::{config::Config, git};

#[derive(Debug)]
pub(crate) struct AmbiguousWorktree {
    query: String,
    paths: Vec<String>,
}

impl fmt::Display for AmbiguousWorktree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "multiple worktrees match '{}':", self.query)?;
        for path in &self.paths {
            write!(f, "\n  {path}")?;
        }
        Ok(())
    }
}

impl std::error::Error for AmbiguousWorktree {}

/// Get the repository root (toplevel of the main worktree).
pub fn repo_root() -> Result<PathBuf> {
    Ok(repo_root_and_toplevel()?.0)
}

/// Fast spawn-free discovery of `(repo_root, current_toplevel)` when Git
/// environment override variables are unset. Returns `None` for bare repos,
/// submodules, inside `.git/`, custom `GIT_*` env vars, or any unexpected
/// layout so callers fall back to `git rev-parse`.
pub(crate) fn try_repo_root_and_toplevel_fast() -> Option<(PathBuf, PathBuf)> {
    const OVERRIDE_ENVS: &[&str] = &[
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_CEILING_DIRECTORIES",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM",
        "GIT_INDEX_FILE",
    ];
    if OVERRIDE_ENVS
        .iter()
        .any(|var| std::env::var_os(var).is_some())
    {
        return None;
    }

    let cwd = std::env::current_dir().ok()?.canonicalize().ok()?;
    #[cfg(unix)]
    let start_dev = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&cwd).ok()?.dev()
    };

    for dir in cwd.ancestors() {
        if dir.file_name() == Some(std::ffi::OsStr::new(".git")) {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if std::fs::metadata(dir).ok()?.dev() != start_dev {
                return None;
            }
        }
        let dot_git = dir.join(".git");
        match std::fs::symlink_metadata(&dot_git) {
            Ok(meta) if meta.is_dir() => {
                if dot_git.join("HEAD").is_file()
                    && dot_git.join("objects").is_dir()
                    && !dot_git.join("commondir").exists()
                {
                    let toplevel = dir.to_path_buf();
                    return Some((toplevel.clone(), toplevel));
                }
                return None;
            }
            Ok(meta) if meta.is_file() => {
                let content = std::fs::read_to_string(&dot_git).ok()?;
                let raw = content.trim().strip_prefix("gitdir:")?.trim();
                if raw.is_empty() {
                    return None;
                }
                let gitdir = if Path::new(raw).is_absolute() {
                    PathBuf::from(raw)
                } else {
                    dir.join(raw)
                }
                .canonicalize()
                .ok()?;
                let commondir_raw = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
                let commondir_trimmed = commondir_raw.trim();
                if commondir_trimmed.is_empty() {
                    return None;
                }
                let common_dir = if Path::new(commondir_trimmed).is_absolute() {
                    PathBuf::from(commondir_trimmed)
                } else {
                    gitdir.join(commondir_trimmed)
                }
                .canonicalize()
                .ok()?;
                if common_dir.file_name() != Some(std::ffi::OsStr::new(".git"))
                    || !common_dir.join("HEAD").is_file()
                    || !common_dir.join("objects").is_dir()
                {
                    return None;
                }
                let root = common_dir.parent()?.to_path_buf();
                return Some((root, dir.to_path_buf()));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            _ => return None,
        }
    }
    None
}

/// Get the repository root and the toplevel of the current worktree.
pub fn repo_root_and_toplevel() -> Result<(PathBuf, PathBuf)> {
    if let Some(found) = try_repo_root_and_toplevel_fast() {
        return Ok(found);
    }
    let output = git::git_output_in(
        Path::new("."),
        &["rev-parse", "--git-common-dir", "--show-toplevel"],
    )?;
    let mut lines = output.lines();
    let common_dir = lines.next().context("missing --git-common-dir output")?;
    let toplevel = lines.next().context("missing --show-toplevel output")?;

    if common_dir == ".git" {
        return Ok((PathBuf::from(toplevel), PathBuf::from(toplevel)));
    }

    let common_path = PathBuf::from(common_dir);
    let git_dir = if common_path.is_absolute() {
        common_path
    } else {
        PathBuf::from(toplevel).join(&common_path)
    };
    let root = git_dir
        .parent()
        .with_context(|| format!("cannot find parent of {}", git_dir.display()))?;
    Ok((root.to_path_buf(), PathBuf::from(toplevel)))
}

/// Compute the default base directory for worktrees: `{parent}/{repo-name}-worktrees/`
fn worktrees_base(root: &Path) -> Result<PathBuf> {
    let repo_name = root
        .file_name()
        .with_context(|| format!("cannot get repo name from {}", root.display()))?
        .to_string_lossy();
    let parent = root
        .parent()
        .with_context(|| format!("cannot get parent of {}", root.display()))?;
    Ok(parent.join(format!("{repo_name}-worktrees")))
}

/// Compute the base directory for worktrees using config override.
/// Uses the last `waku.worktrees.path` value, matching `git config --get`.
pub fn worktrees_base_with_config(root: &Path, config: &Config) -> Result<PathBuf> {
    if let Some(path) = config.last("waku.worktrees.path") {
        let p = PathBuf::from(path);
        if p.is_absolute() {
            return Ok(p);
        }
        return Ok(root.join(p));
    }
    worktrees_base(root)
}

/// Compute the worktree path using config override.
/// Rejects branch names that would escape `worktrees_base` (empty, `.`, `..`, NUL).
pub fn worktree_path_with_config(root: &Path, branch: &str, config: &Config) -> Result<PathBuf> {
    let dir_name = branch.replace('/', "-");
    if dir_name.is_empty()
        || dir_name == "."
        || dir_name == ".."
        || dir_name.contains('\0')
        || !matches!(
            Path::new(&dir_name)
                .components()
                .collect::<Vec<_>>()
                .as_slice(),
            [std::path::Component::Normal(_)]
        )
    {
        bail!("invalid branch name '{branch}'");
    }
    Ok(worktrees_base_with_config(root, config)?.join(dir_name))
}

/// Read the branch checked out in a worktree by following its `.git` file,
/// verifying the worktree belongs to the repository at `root` via both
/// admin-directory location and back-pointer.
/// Returns None for the main worktree (`.git` is a directory), detached HEAD,
/// reftable repositories, and worktrees linked to another repository.
/// Pure file reads — no git process spawn.
fn worktree_branch(root: &Path, wt_path: &Path) -> Option<String> {
    if std::env::var_os("GIT_DIR").is_some()
        || std::env::var_os("GIT_COMMON_DIR").is_some()
        || root.join(".git/reftable").exists()
    {
        return None;
    }
    let dot_git = wt_path.join(".git");
    let content = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = content.strip_prefix("gitdir:")?.trim();
    if gitdir.is_empty() {
        return None;
    }
    let gitdir_path = if Path::new(gitdir).is_absolute() {
        PathBuf::from(gitdir)
    } else {
        wt_path.join(gitdir)
    };
    let gitdir_canon = gitdir_path.canonicalize().ok()?;
    // A shared worktrees base can hold same-named worktrees of other repos;
    // only trust worktree metadata stored directly under this repo's .git/worktrees.
    let owned = root.join(".git").join("worktrees").canonicalize().ok()?;
    if gitdir_canon.parent() != Some(owned.as_path()) {
        return None;
    }
    // Verify back-pointer when present so a copied/stale `.git` file cannot spoof
    // a registered worktree. (Hand-crafted minimal layouts in tests may omit it
    // only when the file doesn't exist; if `gitdir` exists it must match `dot_git`.)
    let back_file = gitdir_canon.join("gitdir");
    if let Ok(back_raw) = std::fs::read_to_string(&back_file) {
        let back_trimmed = back_raw.trim();
        let back_path = if Path::new(back_trimmed).is_absolute() {
            PathBuf::from(back_trimmed)
        } else {
            gitdir_canon.join(back_trimmed)
        };
        if back_path.canonicalize().ok()? != dot_git.canonicalize().ok()? {
            return None;
        }
    }
    let head = std::fs::read_to_string(gitdir_canon.join("HEAD")).ok()?;
    Some(head.trim().strip_prefix("ref: refs/heads/")?.to_string())
}

/// Resolve a query to a worktree path using pre-loaded waku config.
/// Accepts: registered absolute path, branch name, or worktree directory name.
/// When the branch lives at its conventional path (verified against the
/// worktree's checked-out branch), this avoids spawning `git worktree list`.
pub fn resolve(root: &Path, query: &str, config: &Config) -> Result<PathBuf> {
    let query_path = PathBuf::from(query);
    if query_path.is_absolute() && query_path.is_dir() {
        if worktree_branch(root, &query_path).is_some()
            || query_path.canonicalize().ok() == root.canonicalize().ok()
        {
            return Ok(query_path);
        }
    } else if let Ok(candidate) = worktree_path_with_config(root, query, config) {
        if candidate.is_dir() && worktree_branch(root, &candidate).as_deref() == Some(query) {
            // Match the canonicalized paths `git worktree list` reports.
            return Ok(candidate.canonicalize().unwrap_or(candidate));
        }
    }

    resolve_from_list(query, &git::worktree_list(root)?)
}

/// Resolve a query to `(worktree_path, checked_out_branch)` using pre-loaded waku config,
/// avoiding `git worktree list` when the query resolves via the conventional path or an
/// owned linked worktree path.
pub fn resolve_with_branch(
    root: &Path,
    query: &str,
    config: &Config,
) -> Result<(PathBuf, Option<String>)> {
    let query_path = PathBuf::from(query);
    if query_path.is_absolute() && query_path.is_dir() {
        if let Some(branch) = worktree_branch(root, &query_path) {
            return Ok((query_path, Some(branch)));
        }
    } else if let Ok(candidate) = worktree_path_with_config(root, query, config) {
        if candidate.is_dir() && worktree_branch(root, &candidate).as_deref() == Some(query) {
            return Ok((
                candidate.canonicalize().unwrap_or(candidate),
                Some(query.to_string()),
            ));
        }
    }

    let worktrees = git::worktree_list(root)?;
    let path = resolve_from_list(query, &worktrees)?;
    let path_str = path.to_string_lossy();
    let branch = worktrees
        .iter()
        .find(|(p, _)| p == path_str.as_ref())
        .and_then(|(_, b)| b.clone());
    Ok((path, branch))
}

pub fn resolve_from_list(query: &str, worktrees: &[(String, Option<String>)]) -> Result<PathBuf> {
    // 1. Registered absolute path match (never accept arbitrary unregistered directories).
    let query_path = Path::new(query);
    if query_path.is_absolute() {
        for (path, _) in worktrees {
            if path == query {
                return Ok(PathBuf::from(path));
            }
        }
        if let Ok(query_canon) = query_path.canonicalize() {
            for (path, _) in worktrees {
                if Path::new(path).canonicalize().ok().as_ref() == Some(&query_canon) {
                    return Ok(PathBuf::from(path));
                }
            }
        }
    }

    // 2. Branch name match
    for (path, wt_branch) in worktrees {
        if let Some(b) = wt_branch {
            if b == query {
                return Ok(PathBuf::from(path));
            }
        }
    }

    // 3. Worktree directory name match.
    let mut dir_matches = Vec::new();
    for (path, _) in worktrees {
        let p = PathBuf::from(path);
        if p.file_name()
            .is_some_and(|name| name.to_string_lossy() == query)
        {
            dir_matches.push(p);
        }
    }
    match dir_matches.as_slice() {
        [] => {}
        [one] => return Ok(one.clone()),
        _ => {
            return Err(AmbiguousWorktree {
                query: query.to_string(),
                paths: dir_matches
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect(),
            }
            .into());
        }
    }

    bail!("no worktree found for '{query}'")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args([
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .status()
            .expect("failed to run git");
        assert!(status.success(), "git {args:?} should succeed");
    }

    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "--initial-branch=main"]);
        git(dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
    }

    fn init_repo_with_worktree(branch: &str, wt_dir: &str) -> (TempDir, PathBuf, PathBuf) {
        let tmp = TempDir::new().expect("failed to create tempdir");
        let root = tmp.path().join("repo");
        init_repo(&root);
        let wt_path = tmp.path().join(wt_dir);
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                wt_path.to_str().unwrap(),
            ],
        );
        (tmp, root, wt_path)
    }

    fn config_for(base: &Path) -> Config {
        Config::from_entries(vec![(
            "waku.worktrees.path".to_string(),
            base.to_string_lossy().to_string(),
        )])
    }

    #[test]
    fn worktree_branch_reads_checked_out_branch() {
        let (_tmp, root, wt_path) = init_repo_with_worktree("feature/foo", "wt/feature-foo");
        assert_eq!(
            worktree_branch(&root, &wt_path).as_deref(),
            Some("feature/foo")
        );
        // The main worktree has a .git directory, not a file — must not resolve.
        assert_eq!(worktree_branch(&root, &root), None);
    }

    #[test]
    fn worktree_branch_returns_none_for_detached_head() {
        let (_tmp, root, wt_path) = init_repo_with_worktree("feature/foo", "wt/feature-foo");
        git(&wt_path, &["checkout", "-q", "--detach"]);
        assert_eq!(worktree_branch(&root, &wt_path), None);
    }

    #[test]
    fn worktree_branch_rejects_worktree_of_another_repo() {
        let (tmp, _root, wt_path) = init_repo_with_worktree("feature/foo", "wt/feature-foo");
        let other_root = tmp.path().join("other");
        init_repo(&other_root);
        // Give the other repo its own worktree so .git/worktrees exists and
        // the ownership check exercises the path-prefix comparison.
        git(
            &other_root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "unrelated",
                tmp.path().join("wt/unrelated").to_str().unwrap(),
            ],
        );
        assert_eq!(worktree_branch(&other_root, &wt_path), None);
    }

    #[test]
    fn resolve_hits_conventional_path() {
        let (tmp, root, wt_path) = init_repo_with_worktree("feature/foo", "wt/feature-foo");
        let config = config_for(&tmp.path().join("wt"));
        let resolved = resolve(&root, "feature/foo", &config).unwrap();
        // The fast path canonicalizes to match `git worktree list` output.
        assert_eq!(resolved, wt_path.canonicalize().unwrap());
    }

    #[test]
    fn resolve_errors_for_foreign_repo_worktree() {
        // Two repos share the same worktrees base; the query branch only has a
        // worktree in the OTHER repo. Resolution must not cross repositories.
        let (tmp, _root, _wt_path) = init_repo_with_worktree("feature/foo", "wt/feature-foo");
        let other_root = tmp.path().join("other");
        init_repo(&other_root);
        let config = config_for(&tmp.path().join("wt"));
        assert!(resolve(&other_root, "feature/foo", &config).is_err());
    }

    #[test]
    fn resolve_accepts_absolute_path_query() {
        let (tmp, root, wt_path) = init_repo_with_worktree("feature/foo", "wt/feature-foo");
        let config = config_for(&tmp.path().join("wt"));
        let resolved = resolve(&root, wt_path.to_str().unwrap(), &config).unwrap();
        assert_eq!(resolved, wt_path);
    }

    #[test]
    fn resolve_fast_path_spawns_no_git() {
        // Hand-crafted worktree layout with NO functioning git repo: the
        // fallback (`git worktree list`) would fail here, so success proves
        // the fast path resolved via file reads alone.
        let tmp = TempDir::new().expect("failed to create tempdir");
        let root = tmp.path().join("repo");
        let gitdir = root.join(".git/worktrees/feature-foo");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/feature/foo\n").unwrap();
        let wt_path = tmp.path().join("wt/feature-foo");
        std::fs::create_dir_all(&wt_path).unwrap();
        std::fs::write(
            wt_path.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();

        let config = config_for(&tmp.path().join("wt"));
        let resolved = resolve(&root, "feature/foo", &config).unwrap();
        assert_eq!(resolved, wt_path.canonicalize().unwrap());
    }

    #[test]
    fn resolve_falls_back_when_dir_has_other_branch() {
        // The worktree lives at a non-conventional path, while the conventional
        // path is occupied by a worktree with a different branch.
        let (tmp, root, wt_path) = init_repo_with_worktree("feature/foo", "elsewhere");
        let status = Command::new("git")
            .args(["worktree", "add", "-q", "-b", "other"])
            .arg(tmp.path().join("wt/feature-foo"))
            .current_dir(&root)
            .status()
            .expect("failed to run git worktree add");
        assert!(status.success());

        let config = config_for(&tmp.path().join("wt"));
        let resolved = resolve(&root, "feature/foo", &config).unwrap();
        // git worktree list reports canonicalized paths (/var → /private/var on macOS)
        assert_eq!(resolved, wt_path.canonicalize().unwrap());
    }

    #[test]
    fn resolve_falls_back_to_dir_name_match() {
        let (tmp, root, wt_path) = init_repo_with_worktree("feature/foo", "wt/custom-name");
        let config = config_for(&tmp.path().join("wt"));
        let resolved = resolve(&root, "custom-name", &config).unwrap();
        assert_eq!(resolved, wt_path.canonicalize().unwrap());
    }

    #[test]
    fn resolve_errors_for_unknown_query() {
        let (tmp, root, _wt_path) = init_repo_with_worktree("feature/foo", "wt/feature-foo");
        let config = config_for(&tmp.path().join("wt"));
        assert!(resolve(&root, "nope", &config).is_err());
    }

    #[test]
    fn resolve_from_list_accepts_a_unique_directory_name() {
        let worktrees = vec![
            ("/wt/a/same".to_string(), Some("branch-a".to_string())),
            ("/wt/b/other".to_string(), Some("branch-b".to_string())),
        ];
        let path = resolve_from_list("same", &worktrees).unwrap();
        assert_eq!(path, PathBuf::from("/wt/a/same"));
    }

    #[test]
    fn resolve_from_list_prefers_exact_branch_over_directory_names() {
        let worktrees = vec![
            ("/wt/a/same".to_string(), Some("branch-a".to_string())),
            ("/wt/literal".to_string(), Some("same".to_string())),
            ("/wt/b/same".to_string(), Some("branch-b".to_string())),
        ];
        let path = resolve_from_list("same", &worktrees).unwrap();
        assert_eq!(path, PathBuf::from("/wt/literal"));
    }

    #[test]
    fn resolve_from_list_rejects_duplicate_directory_names() {
        let worktrees = vec![
            ("/wt/a/same".to_string(), Some("branch-a".to_string())),
            ("/wt/b/same".to_string(), None),
            ("/wt/c/same".to_string(), Some("branch-c".to_string())),
        ];
        let err = resolve_from_list("same", &worktrees).unwrap_err();
        let ambiguous = err.downcast_ref::<AmbiguousWorktree>().unwrap();
        assert_eq!(ambiguous.query, "same");
        assert_eq!(
            ambiguous.paths,
            vec![
                "/wt/a/same".to_string(),
                "/wt/b/same".to_string(),
                "/wt/c/same".to_string(),
            ]
        );
        let message = err.to_string();
        assert!(message.contains("multiple worktrees match 'same'"));
        assert!(message.contains("/wt/b/same"));
    }

    #[test]
    fn worktrees_base_default_without_config() {
        let root = Path::new("/home/user/myrepo");
        let config = Config::empty();
        let base = worktrees_base_with_config(root, &config).unwrap();
        assert_eq!(base, PathBuf::from("/home/user/myrepo-worktrees"));
    }

    #[test]
    fn worktrees_base_absolute_path_from_config() {
        let root = Path::new("/home/user/myrepo");
        let config = Config::from_entries(vec![(
            "waku.worktrees.path".to_string(),
            "/tmp/worktrees".to_string(),
        )]);
        let base = worktrees_base_with_config(root, &config).unwrap();
        assert_eq!(base, PathBuf::from("/tmp/worktrees"));
    }

    #[test]
    fn worktrees_base_relative_path_from_config() {
        let root = Path::new("/home/user/myrepo");
        let config = Config::from_entries(vec![(
            "waku.worktrees.path".to_string(),
            "../worktrees".to_string(),
        )]);
        let base = worktrees_base_with_config(root, &config).unwrap();
        assert_eq!(base, PathBuf::from("/home/user/myrepo/../worktrees"));
    }

    #[test]
    fn worktree_path_with_config_uses_custom_base() {
        let root = Path::new("/home/user/myrepo");
        let config = Config::from_entries(vec![(
            "waku.worktrees.path".to_string(),
            "/tmp/wt".to_string(),
        )]);
        let path = worktree_path_with_config(root, "feature/foo", &config).unwrap();
        assert_eq!(path, PathBuf::from("/tmp/wt/feature-foo"));
    }

    #[test]
    fn worktrees_base_uses_last_path_when_duplicated() {
        let root = Path::new("/home/user/myrepo");
        let config = Config::from_entries(vec![
            (
                "waku.worktrees.path".to_string(),
                "/first/worktrees".to_string(),
            ),
            (
                "waku.worktrees.path".to_string(),
                "/last/worktrees".to_string(),
            ),
        ]);
        let base = worktrees_base_with_config(root, &config).unwrap();
        assert_eq!(base, PathBuf::from("/last/worktrees"));
    }

    #[test]
    fn resolve_with_branch_fast_path_spawns_no_git() {
        let tmp = TempDir::new().expect("failed to create tempdir");
        let root = tmp.path().join("repo");
        let gitdir = root.join(".git/worktrees/feature-bar");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/feature/bar\n").unwrap();
        let wt_path = tmp.path().join("wt/feature-bar");
        std::fs::create_dir_all(&wt_path).unwrap();
        std::fs::write(
            wt_path.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();

        let config = config_for(&tmp.path().join("wt"));
        let (resolved, branch) = resolve_with_branch(&root, "feature/bar", &config).unwrap();
        assert_eq!(resolved, wt_path.canonicalize().unwrap());
        assert_eq!(branch.as_deref(), Some("feature/bar"));
    }

    #[test]
    fn worktree_branch_rejects_copied_dot_git_with_mismatched_back_pointer() {
        let (tmp, root, wt_path) = init_repo_with_worktree("feature/foo", "wt/feature-foo");
        let spoof = tmp.path().join("wt/spoof");
        std::fs::create_dir_all(&spoof).unwrap();
        std::fs::copy(wt_path.join(".git"), spoof.join(".git")).unwrap();

        assert_eq!(worktree_branch(&root, &spoof), None);
    }
}
