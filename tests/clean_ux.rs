use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

fn git_waku_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_git-waku"))
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn run_waku(dir: &Path, args: &[&str], state_dir: &Path) -> Output {
    Command::new(git_waku_bin())
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("XDG_STATE_HOME", state_dir)
        .env("NO_COLOR", "1")
        .current_dir(dir)
        .output()
        .expect("git-waku")
}

fn setup_repo() -> (TempDir, PathBuf, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("myrepo");
    let state = tmp.path().join("state");
    fs::create_dir(&repo).unwrap();
    fs::create_dir(&state).unwrap();
    run_git(&repo, &["init", "-q", "-b", "main"]);
    run_git(&repo, &["config", "user.email", "test@test.com"]);
    run_git(&repo, &["config", "user.name", "Test"]);
    run_git(&repo, &["config", "commit.gpgsign", "false"]);
    fs::write(repo.join("README.md"), "# test\n").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-q", "-m", "initial"]);
    (tmp, repo, state)
}

fn setup_repo_with_remote() -> (TempDir, PathBuf, PathBuf, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let bare = tmp.path().join("origin.git");
    let state = tmp.path().join("state");
    fs::create_dir(&bare).unwrap();
    fs::create_dir(&state).unwrap();
    run_git(&bare, &["init", "--bare", "-q", "-b", "main"]);

    let repo = tmp.path().join("myrepo");
    fs::create_dir(&repo).unwrap();
    run_git(&repo, &["init", "-q", "-b", "main"]);
    run_git(&repo, &["config", "user.email", "test@test.com"]);
    run_git(&repo, &["config", "user.name", "Test"]);
    run_git(&repo, &["config", "commit.gpgsign", "false"]);
    fs::write(repo.join("README.md"), "# test\n").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-q", "-m", "initial"]);
    run_git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    run_git(&repo, &["push", "-qu", "origin", "main"]);
    (tmp, repo, bare, state)
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    Command::new("git")
        .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
        .current_dir(repo)
        .output()
        .unwrap()
        .status
        .success()
}

fn add_wt(repo: &Path, branch: &str) -> PathBuf {
    let wt = repo
        .parent()
        .unwrap()
        .join(format!("myrepo-worktrees/{branch}"));
    fs::create_dir_all(wt.parent().unwrap()).unwrap();
    run_git(
        repo,
        &["worktree", "add", "-q", "-b", branch, wt.to_str().unwrap()],
    );
    wt
}

#[test]
fn clean_json_outputs_structured_judgments_without_deleting() {
    let (_tmp, repo, state) = setup_repo();
    let merged = add_wt(&repo, "feat-merged");
    fs::write(merged.join("a.txt"), "a\n").unwrap();
    run_git(&merged, &["add", "."]);
    run_git(&merged, &["commit", "-q", "-m", "land a"]);
    run_git(
        &repo,
        &["merge", "--no-ff", "-q", "feat-merged", "-m", "merge"],
    );

    let kept = add_wt(&repo, "feat-wip");
    fs::write(kept.join("b.txt"), "b\n").unwrap();
    run_git(&kept, &["add", "."]);
    run_git(&kept, &["commit", "-q", "-m", "wip b"]);

    // --json conflicts with --yes
    let conflict = run_waku(&repo, &["clean", "--json", "--yes"], &state);
    assert!(!conflict.status.success());

    let output = run_waku(&repo, &["clean", "--json", "--no-fetch"], &state);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let items: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid json output");
    let arr = items.as_array().expect("json array");
    assert_eq!(arr.len(), 2);

    let m = arr
        .iter()
        .find(|v| v["branch"] == "feat-merged")
        .expect("merged item");
    assert_eq!(m["verdict"], "delete");
    assert_eq!(m["reason"], "merged");
    assert_eq!(m["selected"], true);
    assert!(m["sha"].as_str().is_some_and(|s| s.len() >= 7));

    let k = arr
        .iter()
        .find(|v| v["branch"] == "feat-wip")
        .expect("wip item");
    assert_eq!(k["verdict"], "keep");
    assert_eq!(k["reason"], "kept");
    assert_eq!(k["selected"], false);
    assert_eq!(k["unique_commits"], 1);
    assert_eq!(k["local_only_commits"], 1);

    assert!(merged.exists(), "--json must not delete");
    assert!(kept.exists(), "--json must not delete");
}

#[test]
fn clean_no_fetch_and_fetch_max_age_skip_remote_fetch() {
    let (_tmp, repo, _bare, state) = setup_repo_with_remote();
    let wt = add_wt(&repo, "feat-fetch");
    fs::write(wt.join("f.txt"), "f\n").unwrap();
    run_git(&wt, &["add", "."]);
    run_git(&wt, &["commit", "-q", "-m", "work"]);
    run_git(
        &repo,
        &["merge", "--no-ff", "-q", "feat-fetch", "-m", "merge"],
    );

    // --no-fetch skips `git fetch --prune`
    let trace_no_fetch = repo.join(".git/trace-no-fetch");
    let out = Command::new(git_waku_bin())
        .args(["clean", "--dry-run", "--no-fetch"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("XDG_STATE_HOME", &state)
        .env("GIT_TRACE", &trace_no_fetch)
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(out.status.success());
    let trace = fs::read_to_string(&trace_no_fetch).unwrap();
    assert!(!trace.contains("fetch --prune"), "{trace}");

    // Seed FETCH_HEAD and configure waku.clean.fetchMaxAge 5m
    run_git(&repo, &["fetch", "origin"]);
    run_git(&repo, &["config", "waku.clean.fetchMaxAge", "5m"]);

    let trace_max_age = repo.join(".git/trace-max-age");
    let out = Command::new(git_waku_bin())
        .args(["clean", "--dry-run"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("XDG_STATE_HOME", &state)
        .env("GIT_TRACE", &trace_max_age)
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(out.status.success());
    let trace = fs::read_to_string(&trace_max_age).unwrap();
    assert!(!trace.contains("fetch --prune"), "{trace}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("fetch skipped"), "{stderr}");
}

#[test]
fn clean_keep_pattern_protects_matching_branches_and_show_kept_lists_them() {
    let (_tmp, repo, state) = setup_repo();
    run_git(&repo, &["config", "--add", "waku.clean.keep", "release-*"]);

    let kept = add_wt(&repo, "release-1");
    fs::write(kept.join("r.txt"), "r\n").unwrap();
    run_git(&kept, &["add", "."]);
    run_git(&kept, &["commit", "-q", "-m", "release work"]);
    run_git(
        &repo,
        &["merge", "--no-ff", "-q", "release-1", "-m", "merge"],
    );

    // Hidden from default dry-run, with a kept count note on stderr
    let dry = run_waku(&repo, &["clean", "--dry-run", "--no-fetch"], &state);
    assert!(dry.status.success());
    assert!(String::from_utf8_lossy(&dry.stdout).contains("No worktrees to clean."));
    assert!(String::from_utf8_lossy(&dry.stderr).contains("1 kept worktree"));

    // Shown with --show-kept
    let shown = run_waku(
        &repo,
        &["clean", "--dry-run", "--show-kept", "--no-fetch"],
        &state,
    );
    assert!(shown.status.success());
    let stdout = String::from_utf8_lossy(&shown.stdout);
    assert!(
        stdout.contains("release-1") && stdout.contains("config"),
        "{stdout}"
    );

    // Protected even with --yes --force
    let yes = run_waku(&repo, &["clean", "--yes", "--force", "--no-fetch"], &state);
    assert!(yes.status.success());
    assert!(
        kept.exists(),
        "waku.clean.keep branch must survive --yes --force"
    );
    assert!(branch_exists(&repo, "release-1"));
}

#[test]
fn clean_stale_days_classifies_and_respects_unpushed_and_zero_disable() {
    let (_tmp, repo, _bare, state) = setup_repo_with_remote();

    // Branch 1: pushed to remote (then remote deleted or ref in prefetch), no live upstream, old reflog
    let stale_pushed = add_wt(&repo, "stale-pushed");
    fs::write(stale_pushed.join("p.txt"), "p\n").unwrap();
    run_git(&stale_pushed, &["add", "."]);
    run_git(&stale_pushed, &["commit", "-q", "-m", "pushed commit"]);
    // Push commit to another remote ref so it is NOT local-only, without configuring a live upstream
    run_git(
        &stale_pushed,
        &["push", "-q", "origin", "HEAD:refs/heads/archived-stale"],
    );
    run_git(&repo, &["fetch", "-q", "origin"]);

    // Branch 2: unpushed local-only commit, old reflog
    let stale_local = add_wt(&repo, "stale-local");
    fs::write(stale_local.join("l.txt"), "l\n").unwrap();
    run_git(&stale_local, &["add", "."]);
    run_git(&stale_local, &["commit", "-q", "-m", "local commit"]);

    // Backdate both reflogs to 20 days ago
    let old_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 20 * 86400;
    for branch in ["stale-pushed", "stale-local"] {
        let log_path = repo.join(".git/logs/refs/heads").join(branch);
        let content = fs::read_to_string(&log_path).unwrap();
        let last = content.lines().last().unwrap();
        let prefix = &last[..last.find("> ").unwrap() + 2];
        let rewritten = format!("{prefix}{old_ts} +0000\tcommit: aged\n");
        fs::write(&log_path, rewritten).unwrap();
    }

    // With default 7d staleDays: dry-run shows both as `stale` with IDLE column
    let dry = run_waku(&repo, &["clean", "--dry-run", "--no-fetch"], &state);
    assert!(dry.status.success());
    let stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(stdout.contains("IDLE"), "{stdout}");
    assert!(
        stdout.contains("stale-pushed") && stdout.contains("stale-local"),
        "{stdout}"
    );

    // With staleDays = 0: stale detection is disabled
    run_git(&repo, &["config", "waku.clean.staleDays", "0"]);
    let disabled = run_waku(&repo, &["clean", "--dry-run", "--no-fetch"], &state);
    assert!(disabled.status.success());
    assert!(String::from_utf8_lossy(&disabled.stdout).contains("No worktrees to clean."));

    // Re-enable staleDays = 7: --yes deletes stale-pushed (0 unpushed, no live upstream)
    // and keeps stale-local (1 unpushed commit)
    run_git(&repo, &["config", "waku.clean.staleDays", "7"]);
    let cleaned = run_waku(&repo, &["clean", "--yes", "--no-fetch"], &state);
    assert!(
        cleaned.status.success(),
        "{}",
        String::from_utf8_lossy(&cleaned.stderr)
    );
    assert!(
        !stale_pushed.exists(),
        "stale branch without local-only commits should be deleted"
    );
    assert!(
        stale_local.exists(),
        "stale branch with unpushed commits should be kept by --yes"
    );
}

#[test]
fn clean_detects_merge_only_unique_commits() {
    let (_tmp, repo, state) = setup_repo();
    let wt = add_wt(&repo, "merge-only-branch");
    // Advance main and merge it into the branch with --no-ff (only a merge commit on the branch)
    fs::write(repo.join("main.txt"), "m\n").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-q", "-m", "advance main"]);
    run_git(&wt, &["merge", "--no-ff", "-q", "main", "-m", "Merge main"]);
    // Advance main again so the branch isn't an ancestor of main
    fs::write(repo.join("main2.txt"), "m2\n").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-q", "-m", "advance main again"]);
    // Also modify main.txt differently on main so merge-tree isn't a noop
    fs::write(repo.join("main.txt"), "m-updated\n").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-q", "-m", "update main.txt"]);

    let dry = run_waku(&repo, &["clean", "--dry-run", "--no-fetch"], &state);
    assert!(dry.status.success());
    let stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(
        stdout.contains("merge-only-branch") && stdout.contains("merge-only"),
        "{stdout}"
    );

    let cleaned = run_waku(&repo, &["clean", "--yes", "--no-fetch"], &state);
    assert!(cleaned.status.success());
    assert!(!wt.exists(), "merge-only worktree should be deleted");
}

#[test]
fn clean_dirty_matching_default_is_auto_selected_and_removed() {
    let (_tmp, repo, state) = setup_repo();
    let wt = add_wt(&repo, "feat-match-default");
    fs::write(wt.join("README.md"), "# feature\n").unwrap();
    run_git(&wt, &["add", "."]);
    run_git(&wt, &["commit", "-q", "-m", "feature change"]);
    run_git(
        &repo,
        &[
            "merge",
            "--no-ff",
            "-q",
            "feat-match-default",
            "-m",
            "merge",
        ],
    );
    // Update README.md on main after merge
    fs::write(repo.join("README.md"), "# main latest\n").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-q", "-m", "main update"]);
    // Edit tracked README.md in the worktree so it matches main's content (dirty, no untracked files)
    fs::write(wt.join("README.md"), "# main latest\n").unwrap();

    let cleaned = run_waku(&repo, &["clean", "--yes", "--no-fetch"], &state);
    assert!(
        cleaned.status.success(),
        "{}",
        String::from_utf8_lossy(&cleaned.stderr)
    );
    assert!(
        !wt.exists(),
        "dirty worktree matching default branch should be removed without --force"
    );
}

#[test]
fn clean_github_pr_rules_protect_open_and_delete_merged_or_closed() {
    let (tmp, repo, state) = setup_repo();
    run_git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/test/repo.git",
        ],
    );

    // 1. Open PR (even if merged into main -> protected!)
    let open_wt = add_wt(&repo, "pr-open");
    fs::write(open_wt.join("o.txt"), "o\n").unwrap();
    run_git(&open_wt, &["add", "."]);
    run_git(&open_wt, &["commit", "-q", "-m", "open"]);
    let open_sha = run_git(&open_wt, &["rev-parse", "HEAD"]);
    run_git(
        &repo,
        &["merge", "--no-ff", "-q", "pr-open", "-m", "merge open"],
    );

    // 2. Merged PR at head SHA (not merged locally into main)
    let merged_wt = add_wt(&repo, "pr-merged");
    fs::write(merged_wt.join("m.txt"), "m\n").unwrap();
    run_git(&merged_wt, &["add", "."]);
    run_git(&merged_wt, &["commit", "-q", "-m", "merged pr work"]);
    let merged_sha = run_git(&merged_wt, &["rev-parse", "HEAD"]);

    // 3. Closed PR at head SHA
    let closed_wt = add_wt(&repo, "pr-closed");
    fs::write(closed_wt.join("c.txt"), "c\n").unwrap();
    run_git(&closed_wt, &["add", "."]);
    run_git(&closed_wt, &["commit", "-q", "-m", "closed pr work"]);
    let closed_sha = run_git(&closed_wt, &["rev-parse", "HEAD"]);

    // 4. Merged PR whose local branch moved on past the PR head
    let moved_wt = add_wt(&repo, "pr-moved");
    fs::write(moved_wt.join("v.txt"), "v\n").unwrap();
    run_git(&moved_wt, &["add", "."]);
    run_git(&moved_wt, &["commit", "-q", "-m", "moved work"]);

    // Fake `gh` binary returning GraphQL data for these branches
    let bin = tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let payload = serde_json::json!([
        {"headRefName": "pr-open", "state": "OPEN", "title": "Open PR", "mergedAt": null, "headRefOid": open_sha, "number": 1},
        {"headRefName": "pr-merged", "state": "MERGED", "title": "Merged PR", "mergedAt": "2026-01-01T00:00:00Z", "headRefOid": merged_sha, "number": 2},
        {"headRefName": "pr-closed", "state": "CLOSED", "title": "Closed PR", "mergedAt": null, "headRefOid": closed_sha, "number": 3},
        {"headRefName": "pr-moved", "state": "MERGED", "title": "Old PR", "mergedAt": "2026-01-01T00:00:00Z", "headRefOid": "0000000000000000000000000000000000000000", "number": 4},
    ]);
    let payload_path = tmp.path().join("prs.json");
    fs::write(&payload_path, serde_json::to_string(&payload).unwrap()).unwrap();
    let gh_script = format!(
        "#!/bin/sh\nif [ \"$1\" = api ]; then exit 1; fi\ncat '{}'\n",
        payload_path.display()
    );
    let gh = bin.join("gh");
    fs::write(&gh, gh_script).unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    let path_env = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());

    let dry = Command::new(git_waku_bin())
        .args(["clean", "--dry-run", "--show-kept", "--no-fetch"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("XDG_STATE_HOME", &state)
        .env("NO_COLOR", "1")
        .env("PATH", &path_env)
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(dry.status.success());
    let stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(stdout.contains("PR"), "{stdout}");
    assert!(stdout.contains("open PR"), "{stdout}");
    assert!(stdout.contains("merged PR"), "{stdout}");
    assert!(stdout.contains("closed PR"), "{stdout}");
    assert!(stdout.contains("~merged"), "{stdout}");

    let cleaned = Command::new(git_waku_bin())
        .args(["clean", "--yes", "--no-fetch"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("XDG_STATE_HOME", &state)
        .env("PATH", &path_env)
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        cleaned.status.success(),
        "{}",
        String::from_utf8_lossy(&cleaned.stderr)
    );
    assert!(open_wt.exists(), "open PR must be protected");
    assert!(!merged_wt.exists(), "merged PR at head must be deleted");
    assert!(!closed_wt.exists(), "closed PR at head must be deleted");
    assert!(
        moved_wt.exists(),
        "branch moved past PR head with local commits must be kept"
    );
}

#[test]
fn clean_and_remove_print_recovery_short_sha() {
    let (_tmp, repo, state) = setup_repo();

    let wt_rm = add_wt(&repo, "feat-rm-sha");
    let sha_rm = run_git(&wt_rm, &["rev-parse", "--short=7", "HEAD"]);
    let out_rm = run_waku(&repo, &["remove", "feat-rm-sha"], &state);
    assert!(out_rm.status.success());
    let stderr_rm = String::from_utf8_lossy(&out_rm.stderr);
    assert!(
        stderr_rm.contains(&format!("({sha_rm})")),
        "remove should print short commit SHA for recovery: {stderr_rm}"
    );

    let wt_clean = add_wt(&repo, "feat-clean-sha");
    fs::write(wt_clean.join("c.txt"), "c\n").unwrap();
    run_git(&wt_clean, &["add", "."]);
    run_git(&wt_clean, &["commit", "-q", "-m", "commit for recovery"]);
    let sha_clean = run_git(&wt_clean, &["rev-parse", "--short=7", "HEAD"]);
    run_git(
        &repo,
        &["merge", "--no-ff", "-q", "feat-clean-sha", "-m", "merge"],
    );

    let out_clean = run_waku(&repo, &["clean", "--yes", "--no-fetch"], &state);
    assert!(out_clean.status.success());
    let stderr_clean = String::from_utf8_lossy(&out_clean.stderr);
    assert!(
        stderr_clean.contains(&format!("({sha_clean})")),
        "clean should print short commit SHA for recovery: {stderr_clean}"
    );
}

#[test]
fn clean_handles_unborn_repo_gracefully() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("empty");
    let state = tmp.path().join("state");
    fs::create_dir(&repo).unwrap();
    fs::create_dir(&state).unwrap();
    run_git(&repo, &["init", "-q", "-b", "main"]);

    let out = run_waku(&repo, &["clean", "--no-fetch"], &state);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no commits"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn background_trash_deletes_staged_worktrees_serially_and_dry_run_skips_it() {
    let (tmp, repo, state) = setup_repo();
    let bin = tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fs::create_dir(tmp.path().join("started")).unwrap();
    fs::write(
        bin.join("rm"),
        r#"#!/bin/sh
echo "$PPID" > "$WAKU_TEST_DIR/started/$$"
if ! mkdir "$WAKU_TEST_DIR/active" 2>/dev/null; then touch "$WAKU_TEST_DIR/overlap"; fi
while [ ! -e "$WAKU_TEST_DIR/release" ]; do sleep 0.02; done
/bin/rm "$@"
status=$?
rmdir "$WAKU_TEST_DIR/active"
exit "$status"
"#,
    )
    .unwrap();
    fs::set_permissions(bin.join("rm"), fs::Permissions::from_mode(0o755)).unwrap();

    // Create 4 merged worktrees with subdirectories so staging + background trash triggers
    for i in 0..4 {
        let name = format!("topic-{i}");
        let wt = add_wt(&repo, &name);
        fs::create_dir_all(wt.join("deps")).unwrap();
        fs::write(wt.join(format!("deps/file-{i}.txt")), format!("{i}\n")).unwrap();
        run_git(&wt, &["add", "."]);
        run_git(&wt, &["commit", "-q", "-m", &format!("add {i}")]);
        run_git(&repo, &["merge", "--no-ff", "-q", &name, "-m", "merge"]);
    }

    let path_env = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());

    // First verify --dry-run and --json do NOT create or drain trash
    let leftover = tmp.path().join(".waku-trash-999-0-preexisting");
    fs::create_dir(&leftover).unwrap();
    for flag in ["--dry-run", "--json"] {
        let out = Command::new(git_waku_bin())
            .args(["clean", flag, "--no-fetch"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("XDG_STATE_HOME", &state)
            .env("WAKU_TEST_DIR", tmp.path())
            .env("PATH", &path_env)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.status.success());
    }
    assert!(
        leftover.exists(),
        "preview modes must not sweep or drain trash"
    );
    assert!(fs::read_dir(tmp.path().join("started"))
        .unwrap()
        .next()
        .is_none());

    // Run `clean --yes --no-fetch`: must return immediately without waiting for `rm`!
    let mut child = Command::new(git_waku_bin())
        .args(["clean", "--yes", "--no-fetch"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("XDG_STATE_HOME", &state)
        .env("WAKU_TEST_DIR", tmp.path())
        .env("PATH", &path_env)
        .current_dir(&repo)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "clean waited for background rm");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success());
    // Worktrees base dir is already removed even while background rm is blocked!
    assert!(!tmp.path().join("myrepo-worktrees").exists());

    // Wait for first rm to start, confirm only 1 rm runs at a time
    let wait_deadline = Instant::now() + Duration::from_secs(10);
    while fs::read_dir(tmp.path().join("started"))
        .unwrap()
        .next()
        .is_none()
    {
        assert!(
            Instant::now() < wait_deadline,
            "background rm did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        fs::read_dir(tmp.path().join("started")).unwrap().count(),
        1,
        "only one rm should run at a time"
    );

    // Release rm and wait for all 5 trash dirs (4 worktrees + 1 swept leftover) to disappear
    fs::write(tmp.path().join("release"), "").unwrap();
    let drain_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let remaining: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".waku-trash-"))
            .collect();
        if remaining.is_empty() {
            break;
        }
        assert!(
            Instant::now() < drain_deadline,
            "trash dirs not drained: {remaining:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !tmp.path().join("overlap").exists(),
        "rm processes overlapped!"
    );
    assert_eq!(
        fs::read_dir(tmp.path().join("started")).unwrap().count(),
        5,
        "4 worktrees + 1 swept leftover should all be deleted"
    );
}
