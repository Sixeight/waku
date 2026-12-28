use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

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

fn run_waku(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git-waku"))
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(dir)
        .output()
        .expect("git-waku")
}

fn setup_repo_with_remote() -> (TempDir, PathBuf, PathBuf) {
    let tmp = TempDir::new().expect("tempdir");
    let bare = tmp.path().join("origin.git");
    fs::create_dir(&bare).unwrap();
    run_git(&bare, &["init", "--bare", "-b", "main"]);

    let seed = tmp.path().join("seed");
    fs::create_dir(&seed).unwrap();
    run_git(&seed, &["init", "-b", "main"]);
    run_git(&seed, &["config", "user.email", "test@test.com"]);
    run_git(&seed, &["config", "user.name", "Test"]);
    run_git(&seed, &["config", "commit.gpgsign", "false"]);
    fs::write(seed.join("README.md"), "# test\n").unwrap();
    run_git(&seed, &["add", "."]);
    run_git(&seed, &["commit", "-m", "initial"]);
    run_git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    run_git(&seed, &["push", "origin", "main"]);

    let repo = tmp.path().join("myrepo");
    run_git(
        tmp.path(),
        &["clone", bare.to_str().unwrap(), repo.to_str().unwrap()],
    );
    run_git(&repo, &["config", "user.email", "test@test.com"]);
    run_git(&repo, &["config", "user.name", "Test"]);
    run_git(&repo, &["config", "commit.gpgsign", "false"]);

    (tmp, repo, bare)
}

#[test]
fn clean_does_not_mark_branch_tracking_origin_main_as_closed() {
    let (_tmp, repo, _bare) = setup_repo_with_remote();

    let created = run_waku(
        &repo,
        &["create", "feature-from-main", "--from-default-branch"],
    );
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let wt_path = repo
        .parent()
        .unwrap()
        .join("myrepo-worktrees/feature-from-main");

    // Make a unique commit and explicitly track origin/main (same as background_fetch / autoSetupMerge).
    fs::write(wt_path.join("work.txt"), "wip\n").unwrap();
    run_git(&wt_path, &["add", "."]);
    run_git(&wt_path, &["commit", "-m", "work in progress"]);
    run_git(&wt_path, &["branch", "--set-upstream-to=origin/main"]);

    let dry = run_waku(&repo, &["clean", "--dry-run"]);
    assert!(dry.status.success());
    let stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(
        !stdout.contains("feature-from-main"),
        "branch tracking existing origin/main must not be marked closed: {stdout}"
    );
    assert!(wt_path.exists());
}

#[test]
fn clean_does_not_mark_non_origin_remote_branch_as_closed() {
    let (tmp, repo, _bare) = setup_repo_with_remote();

    let upstream_bare = tmp.path().join("upstream.git");
    fs::create_dir(&upstream_bare).unwrap();
    run_git(&upstream_bare, &["init", "--bare", "-b", "main"]);
    run_git(
        &repo,
        &["remote", "add", "upstream", upstream_bare.to_str().unwrap()],
    );

    let created = run_waku(&repo, &["create", "upstream-feat"]);
    assert!(created.status.success());
    let wt_path = repo
        .parent()
        .unwrap()
        .join("myrepo-worktrees/upstream-feat");
    fs::write(wt_path.join("u.txt"), "upstream work\n").unwrap();
    run_git(&wt_path, &["add", "."]);
    run_git(&wt_path, &["commit", "-m", "upstream commit"]);
    run_git(&wt_path, &["push", "-u", "upstream", "upstream-feat"]);

    let dry = run_waku(&repo, &["clean", "--dry-run"]);
    assert!(dry.status.success());
    let stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(
        !stdout.contains("upstream-feat"),
        "branch tracking existing upstream/upstream-feat must not be marked closed: {stdout}"
    );
}

#[test]
fn clean_yes_keeps_new_worktree_created_from_ahead_origin_main() {
    let (tmp, repo, bare) = setup_repo_with_remote();

    // Advance origin/main without advancing local main in `repo`.
    let pusher = tmp.path().join("pusher");
    run_git(
        tmp.path(),
        &["clone", bare.to_str().unwrap(), pusher.to_str().unwrap()],
    );
    run_git(&pusher, &["config", "user.email", "test@test.com"]);
    run_git(&pusher, &["config", "user.name", "Test"]);
    run_git(&pusher, &["config", "commit.gpgsign", "false"]);
    fs::write(pusher.join("ahead.txt"), "new main commit\n").unwrap();
    run_git(&pusher, &["add", "."]);
    run_git(&pusher, &["commit", "-m", "advance origin/main"]);
    run_git(&pusher, &["push", "origin", "main"]);
    run_git(&repo, &["fetch", "origin"]);

    // Create a brand-new worktree from origin/main (zero unique commits yet).
    let created = run_waku(&repo, &["create", "brand-new", "--from-default-branch"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let wt_path = repo.parent().unwrap().join("myrepo-worktrees/brand-new");
    assert!(wt_path.exists());

    // `clean --dry-run` should classify it as `unchanged`, NOT `merged`.
    let dry = run_waku(&repo, &["clean", "--dry-run"]);
    assert!(dry.status.success());
    let stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(
        stdout.contains("unchanged") && !stdout.contains("merged"),
        "brand-new branch at origin/main must be unchanged, not merged: {stdout}"
    );

    // `clean --yes` must keep the brand-new worktree!
    let cleaned = run_waku(&repo, &["clean", "--yes"]);
    assert!(cleaned.status.success());
    assert!(
        wt_path.exists(),
        "brand-new worktree created from origin/main must not be deleted by clean --yes"
    );
}

#[test]
fn create_rejects_traversal_branch_names() {
    let (tmp, repo, _bare) = setup_repo_with_remote();
    let sentinel = tmp.path().join(".env");
    fs::write(&sentinel, "original-outside\n").unwrap();
    fs::write(repo.join(".env"), "repo-env\n").unwrap();
    run_git(&repo, &["config", "waku.link.include", ".env"]);

    for bad in ["..", ".", ""] {
        let out = run_waku(&repo, &["create", bad]);
        assert!(
            !out.status.success(),
            "create {bad:?} must fail instead of escaping worktrees_base"
        );
    }
    assert!(!sentinel.is_symlink());
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "original-outside\n");
}

#[test]
fn path_and_remove_reject_unregistered_directories() {
    let (tmp, repo, _bare) = setup_repo_with_remote();
    let outside = tmp.path().join("unrelated-dir");
    fs::create_dir_all(outside.join("nested")).unwrap();
    fs::write(outside.join("nested/keep.txt"), "important\n").unwrap();

    let path_out = run_waku(&repo, &["path", outside.to_str().unwrap()]);
    assert!(
        !path_out.status.success(),
        "path must reject unregistered directory"
    );

    let rm_out = run_waku(&repo, &["remove", "--force", outside.to_str().unwrap()]);
    assert!(
        !rm_out.status.success(),
        "remove --force must reject unregistered directory"
    );
    assert_eq!(
        fs::read_to_string(outside.join("nested/keep.txt")).unwrap(),
        "important\n"
    );
}
