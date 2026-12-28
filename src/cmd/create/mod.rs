use anyhow::{Context, Result};
use console::style;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs as unix_fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use super::spinner;
use crate::{config::Config, git, worktree};

mod copy;
use copy::{
    collect_worktreeinclude_files, copy_entries, copy_entries_to, copy_recursive, remove_existing,
    CopyTarget, WorktreeIncludeMode,
};

static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub struct CreateOptions {
    pub agent: bool,
    pub editor: bool,
    pub agent_command: Option<String>,
    pub editor_command: Option<String>,
    pub cd: bool,
    pub fetch: bool,
    pub no_fetch: bool,
    pub from: Option<String>,
    pub from_default_branch: bool,
    pub copy_from_base: bool,
    pub quiet: bool,
    pub root: Option<PathBuf>,
}

pub fn run(branch: &str, opts: CreateOptions) -> Result<PathBuf> {
    if let Some(root) = opts.root.clone() {
        let waku_config = Config::load(&root)?;
        return run_with_config(branch, opts, &root, &waku_config, None);
    }
    if let Some((root, _toplevel)) = worktree::try_repo_root_and_toplevel_fast() {
        if let Some(config) = Config::try_load_fast(&root) {
            let refs = git::branch_refs_exist(&root, branch).ok();
            return run_with_config(branch, opts, &root, &config, refs);
        }
        let (config, refs) = std::thread::scope(|s| {
            let config = s.spawn(|| Config::load(&root));
            let refs = s.spawn(|| git::branch_refs_exist(&root, branch));
            (config.join().unwrap(), refs.join().unwrap())
        });
        return run_with_config(branch, opts, &root, &config?, refs.ok());
    }
    // Fallback when git env overrides require `git rev-parse`:
    // config and refs read from the current directory match the main worktree's
    // when run from it, so all three lookups can start at once.
    let cwd = Path::new(".");
    let (located, config, refs) = std::thread::scope(|s| {
        let config = s.spawn(|| Config::load(cwd));
        let refs = s.spawn(|| git::branch_refs_exist(cwd, branch));
        (
            worktree::repo_root_and_toplevel(),
            config.join().unwrap(),
            refs.join().unwrap(),
        )
    });
    let (root, toplevel) = located?;
    if toplevel == root {
        return run_with_config(branch, opts, &root, &config?, refs.ok());
    }
    // Elsewhere (a linked worktree may have its own config), read config from the root.
    // Branch refs live in the common git dir and are identical across all worktrees.
    let waku_config = Config::load(&root)?;
    run_with_config(branch, opts, &root, &waku_config, refs.ok())
}

pub(super) fn run_with_config(
    branch: &str,
    opts: CreateOptions,
    root: &Path,
    waku_config: &Config,
    mut branch_refs: Option<(bool, bool)>,
) -> Result<PathBuf> {
    let wt_path = worktree::worktree_path_with_config(root, branch, waku_config)?;
    let fetch = !opts.no_fetch && (opts.fetch || waku_config.bool("waku.create.fetch"));
    let from_default_branch = opts.from_default_branch
        || (opts.from.is_none() && waku_config.bool("waku.create.from-default-branch"));
    let (background_fetch, mut default_branch_ref) =
        background_fetch_plan(root, branch, &opts, from_default_branch, fetch)?;

    if fetch && background_fetch.is_none() {
        let sp = if opts.quiet {
            None
        } else {
            Some(spinner("Fetching origin".to_string()))
        };
        git::fetch_origin(root)?;
        // The fetch may have added the remote branch or updated origin/HEAD.
        branch_refs = None;
        default_branch_ref = None;
        if let Some(sp) = sp {
            sp.finish_and_clear();
        }
        if !opts.quiet {
            eprintln!("  {} Fetched origin", style("✔").green());
        }
    }

    let wti_mode = WorktreeIncludeMode::from_config(waku_config);
    let has_wti_file =
        wti_mode != WorktreeIncludeMode::Ignore && root.join(".worktreeinclude").exists();
    let (copy_valid, copy_missing, copy_excludes) = if !opts.copy_from_base {
        prepare_copy_entries(root, waku_config)
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };
    let can_stage = !wt_path.exists()
        && (!copy_valid.is_empty() || (has_wti_file && wti_mode == WorktreeIncludeMode::Copy));
    let stage_dir = if can_stage {
        StagingDir::create_sibling(&wt_path)
    } else {
        None
    };

    let (wt_result, wti_files, staged_copies, staged_wti) = if let Some(ref stage) = stage_dir {
        std::thread::scope(|s| {
            let stage_path = stage.path();
            let copy_valid_ref = &copy_valid;
            let copy_excludes_ref = &copy_excludes;
            let bg_handle = s.spawn(move || {
                let (staged_copies, wti_files) = if has_wti_file && !copy_valid_ref.is_empty() {
                    std::thread::scope(|inner| {
                        let wti_h = inner.spawn(|| collect_worktreeinclude_files(root));
                        let copies = stage_copy_entries(
                            root,
                            stage_path,
                            "c",
                            copy_valid_ref,
                            copy_excludes_ref,
                        );
                        (Some(copies), wti_h.join().unwrap())
                    })
                } else if !copy_valid_ref.is_empty() {
                    (
                        Some(stage_copy_entries(
                            root,
                            stage_path,
                            "c",
                            copy_valid_ref,
                            copy_excludes_ref,
                        )),
                        Ok(Vec::new()),
                    )
                } else if has_wti_file {
                    (None, collect_worktreeinclude_files(root))
                } else {
                    (None, Ok(Vec::new()))
                };

                let staged_wti = match &wti_files {
                    Ok(files) if wti_mode == WorktreeIncludeMode::Copy && !files.is_empty() => {
                        Some(stage_copy_entries(root, stage_path, "w", files, &[]))
                    }
                    _ => None,
                };
                (wti_files, staged_copies, staged_wti)
            });

            let wt_result = create_worktree(
                root,
                &wt_path,
                branch,
                &opts,
                from_default_branch,
                default_branch_ref,
                waku_config,
                branch_refs,
            );

            let sp = if !opts.quiet && !bg_handle.is_finished() {
                Some(spinner("Copying files".to_string()))
            } else {
                None
            };
            let (wti_files, staged_copies, staged_wti) = bg_handle.join().unwrap();
            if let Some(sp) = sp {
                sp.finish_and_clear();
            }

            (wt_result, wti_files, staged_copies, staged_wti)
        })
    } else if has_wti_file {
        std::thread::scope(|s| {
            let wti_handle = s.spawn(|| collect_worktreeinclude_files(root));
            let wt_result = create_worktree(
                root,
                &wt_path,
                branch,
                &opts,
                from_default_branch,
                default_branch_ref,
                waku_config,
                branch_refs,
            );

            let sp = if !opts.quiet && !wti_handle.is_finished() {
                Some(spinner("Collecting files".to_string()))
            } else {
                None
            };
            let wti_files = wti_handle.join().unwrap();
            if let Some(sp) = sp {
                sp.finish_and_clear();
            }

            (wt_result, wti_files, None, None)
        })
    } else {
        let wt_result = create_worktree(
            root,
            &wt_path,
            branch,
            &opts,
            from_default_branch,
            default_branch_ref,
            waku_config,
            branch_refs,
        );
        (wt_result, Ok(Vec::new()), None, None)
    };
    let wt_created = wt_result?;

    let linked_any = create_symlinks(root, &wt_path, waku_config, opts.quiet)?;
    let copied_any = if !opts.copy_from_base {
        if !opts.quiet {
            for missing in &copy_missing {
                eprintln!(
                    "  {} Copy source not found: {}",
                    style("⚠").yellow(),
                    style(root.join(missing).display()).dim(),
                );
            }
        }
        if let Some(staged) = staged_copies {
            install_staged_entries(&wt_path, staged, true, opts.quiet);
            !copy_valid.is_empty()
        } else if !copy_valid.is_empty() {
            copy_entries_parallel(
                root,
                &wt_path,
                &copy_valid,
                &copy_excludes,
                true,
                opts.quiet,
            );
            true
        } else {
            false
        }
    } else {
        false
    };
    let wti_remove_first = !wt_created.newly_created || linked_any || copied_any;
    let wti_files = wti_files?;
    if let Some(staged) = staged_wti {
        install_staged_entries(&wt_path, staged, wti_remove_first, opts.quiet);
    } else {
        apply_worktreeinclude(
            root,
            &wt_path,
            wti_mode,
            wti_files,
            wti_remove_first,
            opts.quiet,
        )?;
    }
    drop(stage_dir);
    if waku_config.bool("waku.hook.postcreate.background")
        && !waku_config.values("waku.hook.postcreate").is_empty()
    {
        let log_path = start_background_hooks(&wt_path, waku_config)?;
        if !opts.quiet {
            eprintln!(
                "  {} Running post-create hooks in background (log: {})",
                style("↻").cyan(),
                log_path.display(),
            );
        }
    } else {
        run_post_create_hooks(&wt_path, waku_config, opts.quiet)?;
    }

    if let Some(plan) = background_fetch {
        let merge_ref = wt_created
            .created_from_ref
            .as_ref()
            .map(|_| plan.merge_ref.as_str());
        let log_path = start_background_fetch(root, &wt_path, merge_ref)?;
        if !opts.quiet {
            eprintln!(
                "  {} Fetching origin in background; fast-forwarding when possible (log: {})",
                style("↻").cyan(),
                log_path.display(),
            );
        }
    }

    if opts.agent {
        let (cmd, args) = super::tool_command(waku_config, "agent", opts.agent_command.as_deref())?;
        let args: Vec<&str> = args.iter().map(|arg| arg.as_str()).collect();
        git::exec_command(&cmd, &args, &wt_path)?;
    } else if opts.editor {
        let (cmd, args) =
            super::tool_command(waku_config, "editor", opts.editor_command.as_deref())?;
        let args: Vec<&str> = args.iter().map(|arg| arg.as_str()).collect();
        git::exec_command(&cmd, &args, &wt_path)?;
    } else if opts.cd {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        git::exec_command(&shell, &[], &wt_path)?;
    } else if !opts.quiet {
        eprintln!();
        eprintln!(
            "  {} {}",
            style("→").cyan(),
            style(format!("cd $(git waku path {branch})")).dim(),
        );
    }

    Ok(wt_path)
}

struct BackgroundFetchPlan {
    merge_ref: String,
}

fn background_fetch_plan(
    root: &Path,
    branch: &str,
    opts: &CreateOptions,
    from_default_branch: bool,
    fetch: bool,
) -> Result<(Option<BackgroundFetchPlan>, Option<String>)> {
    if !fetch || opts.fetch {
        return Ok((None, None));
    }

    let mut resolved_default_ref = None;
    let merge_ref = if let Some(from_ref) = opts.from.as_deref() {
        if !is_origin_tracking_ref(from_ref) {
            return Ok((None, None));
        }
        from_ref.to_string()
    } else if from_default_branch {
        let Ok(default_ref) = resolve_remote_default_branch_ref(root) else {
            return Ok((None, None));
        };
        resolved_default_ref = Some(default_ref.clone());
        default_ref
    } else {
        format!("origin/{branch}")
    };

    if !ref_exists(root, &merge_ref) {
        return Ok((None, resolved_default_ref));
    }
    Ok((
        Some(BackgroundFetchPlan { merge_ref }),
        resolved_default_ref,
    ))
}

fn is_origin_tracking_ref(reference: &str) -> bool {
    reference.starts_with("origin/") || reference.starts_with("refs/remotes/origin/")
}

fn resolve_remote_default_branch_ref(root: &Path) -> Result<String> {
    if std::env::var_os("GIT_DIR").is_none()
        && std::env::var_os("GIT_COMMON_DIR").is_none()
        && !root.join(".git/reftable").exists()
    {
        let symref_path = root.join(".git/refs/remotes/origin/HEAD");
        if let Ok(contents) = fs::read_to_string(&symref_path) {
            if let Some(target) = contents.trim().strip_prefix("ref: refs/remotes/") {
                if !target.is_empty()
                    && !target.contains("..")
                    && !target.chars().any(char::is_whitespace)
                {
                    return Ok(target.to_string());
                }
            }
        }
    }
    git::remote_default_branch_ref(root)
}

fn ref_exists(root: &Path, reference: &str) -> bool {
    if std::env::var_os("GIT_DIR").is_none()
        && std::env::var_os("GIT_COMMON_DIR").is_none()
        && !root.join(".git/reftable").exists()
    {
        let full_ref = reference
            .strip_prefix("origin/")
            .map(|name| format!("refs/remotes/origin/{name}"))
            .or_else(|| {
                reference
                    .starts_with("refs/remotes/origin/")
                    .then(|| reference.to_string())
            });
        if let Some(full_ref) = full_ref {
            if !full_ref.contains("..") && !full_ref.contains(['~', '^', ':', '@', '\\', ' ']) {
                let loose_path = root.join(".git").join(&full_ref);
                if let Ok(contents) = fs::read_to_string(&loose_path) {
                    let trimmed = contents.trim();
                    if (trimmed.len() == 40 || trimmed.len() == 64)
                        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        return true;
                    }
                }
            }
        }
    }
    git::git_output_in(root, &["rev-parse", "--verify", reference]).is_ok()
}

fn start_background_fetch(root: &Path, wt_path: &Path, merge_ref: Option<&str>) -> Result<PathBuf> {
    let git_dir = worktree_git_dir(wt_path)?;
    let log_path = git_dir.join("waku-background-fetch.log");
    let stdout = fs::File::create(&log_path)
        .with_context(|| format!("failed to create {}", log_path.display()))?;
    let stderr = stdout.try_clone()?;

    let executable = std::env::current_exe().context("failed to locate git-waku executable")?;
    let mut command = Command::new(executable);
    command.arg("__background-fetch").arg(root).arg(wt_path);
    if let Some(merge_ref) = merge_ref {
        command.arg(merge_ref);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .env("GIT_TERMINAL_PROMPT", "0")
        .spawn()
        .context("failed to start background fetch")?;

    Ok(log_path)
}

fn worktree_git_dir(wt_path: &Path) -> Result<PathBuf> {
    if std::env::var_os("GIT_DIR").is_none() {
        let dot_git = wt_path.join(".git");
        if dot_git.is_dir() {
            return Ok(dot_git);
        }
        if let Ok(contents) = fs::read_to_string(&dot_git) {
            if let Some(raw) = contents.trim().strip_prefix("gitdir:") {
                let raw = raw.trim();
                if !raw.is_empty() {
                    let candidate = PathBuf::from(raw);
                    let resolved = if candidate.is_absolute() {
                        candidate
                    } else {
                        wt_path.join(candidate)
                    };
                    if resolved.is_dir() {
                        return Ok(resolved);
                    }
                }
            }
        }
    }
    let git_dir = PathBuf::from(git::git_output_in(wt_path, &["rev-parse", "--git-dir"])?);
    let git_dir = if git_dir.is_absolute() {
        git_dir
    } else {
        wt_path.join(git_dir)
    };
    Ok(git_dir)
}

fn start_background_hooks(wt_path: &Path, config: &Config) -> Result<PathBuf> {
    let log_path = worktree_git_dir(wt_path)?.join("waku-post-create.log");
    let stdout = fs::File::create(&log_path)
        .with_context(|| format!("failed to create {}", log_path.display()))?;
    let stderr = stdout.try_clone()?;

    let executable = std::env::current_exe().context("failed to locate git-waku executable")?;
    let mut command = Command::new(executable);
    command
        .arg("__background-hooks")
        .arg(wt_path)
        .arg("--")
        .args(config.values("waku.hook.postcreate"));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .context("failed to start background hooks")?;

    Ok(log_path)
}

pub fn background_hooks(wt_path: &Path, hooks: &[String]) -> Result<()> {
    let hooks: Vec<&str> = hooks.iter().map(String::as_str).collect();
    run_hooks(wt_path, &hooks, false)
}

pub fn background_fetch(root: &Path, wt_path: &Path, merge_ref: Option<&str>) -> Result<()> {
    git::fetch_origin(root).context("background fetch failed")?;

    if let Some(merge_ref) = merge_ref {
        if !ref_exists(root, merge_ref) {
            println!("Fetched origin; {merge_ref} is not available for fast-forward.");
            return Ok(());
        }

        if let Some(upstream) = origin_branch_ref(root, merge_ref) {
            let upstream_arg = format!("--set-upstream-to={upstream}");
            git::git_output_in(wt_path, &["branch", &upstream_arg])
                .with_context(|| format!("failed to set upstream to {upstream}"))?;
        }
        let result = git::git_output_in(wt_path, &["merge", "--ff-only", merge_ref])
            .with_context(|| format!("could not fast-forward from {merge_ref}"))?;
        println!("Fetched origin; fast-forward result: {result}");
    } else {
        println!("Fetched origin; no new worktree branch was updated.");
    }

    Ok(())
}

fn origin_branch_ref(root: &Path, reference: &str) -> Option<String> {
    let full_ref = if let Some(name) = reference.strip_prefix("origin/") {
        format!("refs/remotes/origin/{name}")
    } else if reference.starts_with("refs/remotes/origin/") {
        reference.to_string()
    } else {
        return None;
    };

    git::git_output_in(root, &["check-ref-format", &full_ref])
        .ok()
        .filter(|_| ref_exists(root, &full_ref))
        .map(|_| full_ref)
}

struct CreateWorktreeResult {
    created_from_ref: Option<String>,
    newly_created: bool,
}

#[allow(clippy::too_many_arguments)]
fn create_worktree(
    root: &Path,
    wt_path: &Path,
    branch: &str,
    opts: &CreateOptions,
    from_default_branch: bool,
    default_branch_ref: Option<String>,
    config: &Config,
    branch_refs: Option<(bool, bool)>,
) -> Result<CreateWorktreeResult> {
    let (from, quiet) = (opts.from.as_deref(), opts.quiet);
    if wt_path.exists() {
        if !quiet {
            eprintln!(
                "  {} Worktree {} already exists",
                style("●").yellow(),
                style(branch).bold(),
            );
        }
        return Ok(CreateWorktreeResult {
            created_from_ref: None,
            newly_created: false,
        });
    }

    let sp = if quiet {
        None
    } else {
        Some(spinner(format!("Creating worktree {branch}")))
    };
    let wt_path_str = wt_path.to_string_lossy();
    let (local_exists, remote_exists) = match branch_refs {
        Some(refs) => refs,
        None => git::branch_refs_exist(root, branch)?,
    };
    let mut add_args = Vec::new();
    if !config.contains_key("checkout.workers") {
        add_args.extend_from_slice(&["-c", "checkout.workers=8"]);
    }
    add_args.extend_from_slice(&["worktree", "add"]);
    if local_exists {
        if from.is_some() && !quiet {
            eprintln!(
                "  {} Branch {} already exists, --from is ignored",
                style("⚠").yellow(),
                style(branch).bold(),
            );
        }
        if from_default_branch && !quiet {
            eprintln!(
                "  {} Branch {} already exists, --from-default-branch is ignored",
                style("⚠").yellow(),
                style(branch).bold(),
            );
        }
        add_args.extend_from_slice(&[&wt_path_str, branch]);
        git::git_output_in(root, &add_args)?;
        if let Some(sp) = sp {
            sp.finish_and_clear();
        }
        if !quiet {
            eprintln!(
                "  {} Created worktree {}",
                style("✔").green().bold(),
                style(branch).bold(),
            );
        }
        Ok(CreateWorktreeResult {
            created_from_ref: None,
            newly_created: true,
        })
    } else {
        let base_ref = if let Some(from_ref) = from {
            from_ref.to_string()
        } else if from_default_branch {
            match default_branch_ref {
                Some(resolved) => resolved,
                None => resolve_remote_default_branch_ref(root).context(
                    "could not resolve origin/HEAD; run git fetch origin or pass --from",
                )?,
            }
        } else if remote_exists {
            format!("origin/{branch}")
        } else {
            "HEAD".to_string()
        };
        add_args.extend_from_slice(&["-b", branch, &wt_path_str, &base_ref]);
        git::git_output_in(root, &add_args)?;
        if let Some(sp) = sp {
            sp.finish_and_clear();
        }
        if !quiet {
            eprintln!(
                "  {} Created worktree {}",
                style("✔").green().bold(),
                style(branch).bold(),
            );
        }
        Ok(CreateWorktreeResult {
            created_from_ref: Some(base_ref),
            newly_created: true,
        })
    }
}

fn create_symlinks(root: &Path, wt_path: &Path, config: &Config, quiet: bool) -> Result<bool> {
    let includes = config.values("waku.link.include");
    let mut linked_any = false;

    for name in includes {
        let source = root.join(name);
        if !source.exists() {
            if !quiet {
                eprintln!(
                    "  {} Link source not found: {}",
                    style("⚠").yellow(),
                    style(source.display()).dim(),
                );
            }
            continue;
        }
        link_entry(&source, &wt_path.join(name))?;
        linked_any = true;
        if !quiet {
            eprintln!("  {} Linked {}", style("✔").green(), name);
        }
    }
    Ok(linked_any)
}

fn prepare_copy_entries<'a>(
    root: &Path,
    config: &'a Config,
) -> (Vec<&'a str>, Vec<&'a str>, Vec<PathBuf>) {
    let copies = config.values("waku.copy.include");
    let mut valid = Vec::new();
    let mut missing = Vec::new();
    for name in copies {
        if root.join(name).exists() {
            valid.push(name);
        } else {
            missing.push(name);
        }
    }
    let excludes = if valid.is_empty() {
        Vec::new()
    } else {
        config
            .values("waku.copy.exclude")
            .into_iter()
            .map(|v| root.join(v.trim_end_matches('/')))
            .collect()
    };
    (valid, missing, excludes)
}

struct StagingDir {
    path: PathBuf,
    created_parent: Option<PathBuf>,
}

impl StagingDir {
    fn create_sibling(wt_path: &Path) -> Option<Self> {
        let parent = wt_path.parent()?;
        let parent_existed = parent.exists();
        fs::create_dir_all(parent).ok()?;
        let created_parent = (!parent_existed).then(|| parent.to_path_buf());
        let pid = std::process::id();
        for _ in 0..32 {
            let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".waku-staging-{pid}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => {
                    return Some(Self {
                        path: candidate,
                        created_parent,
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => {
                    if let Some(dir) = created_parent {
                        let _ = fs::remove_dir(dir);
                    }
                    return None;
                }
            }
        }
        if let Some(dir) = created_parent {
            let _ = fs::remove_dir(dir);
        }
        None
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
        if let Some(parent) = &self.created_parent {
            // Only removes if empty (e.g. when `git worktree add` failed).
            let _ = fs::remove_dir(parent);
        }
    }
}

struct StagedEntry {
    name: PathBuf,
    staged_path: PathBuf,
    result: Result<()>,
}

fn stage_copy_entries<P: AsRef<Path>>(
    root: &Path,
    stage_dir: &Path,
    prefix: &str,
    names: &[P],
    excludes: &[PathBuf],
) -> Vec<StagedEntry> {
    let targets: Vec<CopyTarget> = if names.len() <= 64 {
        names
            .iter()
            .enumerate()
            .map(|(idx, name)| {
                let rel = name.as_ref().to_path_buf();
                CopyTarget {
                    src: root.join(&rel),
                    dst: stage_dir.join(format!("{prefix}-{idx}")),
                    name: rel,
                }
            })
            .collect()
    } else {
        let base = stage_dir.join(prefix);
        names
            .iter()
            .map(|name| {
                let rel = name.as_ref().to_path_buf();
                CopyTarget {
                    src: root.join(&rel),
                    dst: base.join(&rel),
                    name: rel,
                }
            })
            .collect()
    };

    let results = copy_entries_to(&targets, excludes, false);
    targets
        .into_iter()
        .zip(results)
        .map(|(target, (_, result))| StagedEntry {
            name: target.name,
            staged_path: target.dst,
            result,
        })
        .collect()
}

fn install_staged_entries(
    wt_path: &Path,
    entries: Vec<StagedEntry>,
    remove_first: bool,
    quiet: bool,
) {
    let mut ensured_parents: HashSet<PathBuf> = HashSet::new();
    for entry in entries {
        let final_result = entry.result.and_then(|()| {
            let target = wt_path.join(&entry.name);
            if remove_first || target.exists() || target.is_symlink() {
                remove_existing(&target)?;
            }
            // Excluded top-level entries succeed without producing a staged artifact.
            if !entry.staged_path.exists() && !entry.staged_path.is_symlink() {
                return Ok(());
            }
            if let Some(parent) = target.parent() {
                if !ensured_parents.contains(parent) {
                    fs::create_dir_all(parent)?;
                    ensured_parents.insert(parent.to_path_buf());
                }
            }
            match fs::rename(&entry.staged_path, &target) {
                Ok(()) => Ok(()),
                Err(_) => copy_recursive(&entry.staged_path, &target, &[]),
            }
        });
        if !quiet {
            match final_result {
                Ok(()) => {
                    eprintln!("  {} Copied {}", style("✔").green(), entry.name.display());
                }
                Err(e) => {
                    eprintln!(
                        "  {} Failed to copy {}: {}",
                        style("✘").red().bold(),
                        entry.name.display(),
                        e
                    );
                }
            }
        }
    }
}

fn apply_worktreeinclude(
    root: &Path,
    wt_path: &Path,
    mode: WorktreeIncludeMode,
    files: Vec<PathBuf>,
    remove_first: bool,
    quiet: bool,
) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }

    match mode {
        WorktreeIncludeMode::Copy => {
            // waku.copy.exclude applies only to waku.copy.include, not .worktreeinclude
            copy_entries_parallel(root, wt_path, &files, &[], remove_first, quiet);
        }
        WorktreeIncludeMode::Link => {
            for rel in &files {
                let source = root.join(rel);
                let target = wt_path.join(rel);
                link_entry(&source, &target)?;
                if !quiet {
                    eprintln!("  {} Linked {}", style("✔").green(), rel.display());
                }
            }
        }
        WorktreeIncludeMode::Ignore => unreachable!(),
    }
    Ok(())
}

fn run_post_create_hooks(wt_path: &Path, config: &Config, quiet: bool) -> Result<()> {
    let hooks = config.values("waku.hook.postcreate");
    run_hooks(wt_path, &hooks, quiet)
}

fn run_hooks(wt_path: &Path, hooks: &[&str], quiet: bool) -> Result<()> {
    for hook in hooks {
        if !quiet {
            eprintln!("  {} Running {}...", style("▸").cyan(), hook);
        }
        let mut cmd = Command::new("sh");
        cmd.args(["-c", hook]).current_dir(wt_path);
        if quiet {
            cmd.stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        }
        let status = cmd
            .status()
            .with_context(|| format!("failed to run hook: {hook}"))?;
        if !quiet {
            if status.success() {
                eprintln!("  {} Ran {}", style("✔").green(), hook);
            } else {
                eprintln!(
                    "  {} Hook failed: {}",
                    style("✘").red().bold(),
                    style(hook).bold(),
                );
            }
        }
    }
    Ok(())
}

/// Create a symlink, removing any existing entry at the target path.
fn link_entry(source: &Path, target: &Path) -> Result<()> {
    remove_existing(target)?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    unix_fs::symlink(source, target).with_context(|| {
        format!(
            "failed to symlink {} -> {}",
            target.display(),
            source.display()
        )
    })
}

/// Copy multiple entries from `root` to `wt_path` in parallel.
fn copy_entries_parallel<P: AsRef<Path>>(
    root: &Path,
    wt_path: &Path,
    names: &[P],
    excludes: &[PathBuf],
    remove_first: bool,
    quiet: bool,
) {
    let sp = if quiet {
        None
    } else {
        let display_names: Vec<String> = names
            .iter()
            .take(3)
            .map(|n| n.as_ref().display().to_string())
            .collect();
        let label = if names.len() <= 3 {
            display_names.join(", ")
        } else {
            format!(
                "{} (+{} more)",
                display_names[..2].join(", "),
                names.len() - 2
            )
        };
        Some(spinner(format!("Copying {label}")))
    };

    let results = copy_entries(root, wt_path, names, excludes, remove_first);

    if let Some(sp) = sp {
        sp.finish_and_clear();
    }
    if !quiet {
        for (name, result) in &results {
            match result {
                Ok(()) => {
                    eprintln!("  {} Copied {}", style("✔").green(), name.display());
                }
                Err(e) => {
                    eprintln!(
                        "  {} Failed to copy {}: {}",
                        style("✘").red().bold(),
                        name.display(),
                        e
                    );
                }
            }
        }
    }
}
