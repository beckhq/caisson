use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::tempdir;

fn caisson_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_caisson"))
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "commit.gpgSign=false",
            "-c",
            "tag.gpgSign=false",
            "-c",
            "tag.forceSignAnnotated=false",
        ])
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Caisson Test")
        .env("GIT_AUTHOR_EMAIL", "test@caisson.invalid")
        .env("GIT_COMMITTER_NAME", "Caisson Test")
        .env("GIT_COMMITTER_EMAIL", "test@caisson.invalid")
        .output()
        .expect("git should run");
    assert!(
        out.status.success(),
        "git {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_sample_repo(repo_dir: &Path) {
    fs::create_dir_all(repo_dir).unwrap();
    run_git(repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("README.md"), "# sample repo\n").unwrap();
    fs::write(repo_dir.join(".gitignore"), "node_modules/\n.hook-ran\n").unwrap();
    run_git(repo_dir, &["add", "."]);
    run_git(repo_dir, &["commit", "-m", "initial commit"]);
}

fn run_caisson(cwd: &Path, root: &Path, cfg: &Path, args: &[&str]) -> Output {
    Command::new(caisson_bin())
        .current_dir(cwd)
        .env("CAISSON_ROOT", root)
        .env("CAISSON_CONFIG", cfg)
        .args(args)
        .output()
        .expect("caisson binary should execute")
}

#[test]
fn worktree_full_lifecycle_cow_post_create_rm_and_gc() {
    let sandbox = tempdir().unwrap();
    let repo_dir = sandbox.path().join("demo-app");
    let caisson_root = sandbox.path().join("mock-caisson-vol");
    let config_path = sandbox.path().join("config.toml");
    fs::create_dir_all(&caisson_root).unwrap();

    init_sample_repo(&repo_dir);

    // Seed `.caisson.toml` with `cow_copy` and `post_create`, and put a `node_modules` tree in main repo.
    fs::write(
        repo_dir.join(".caisson.toml"),
        r#"
[worktree]
cow_copy = ["node_modules"]
post_create = "echo $CAISSON_BRANCH > .hook-ran"
"#,
    )
    .unwrap();
    run_git(&repo_dir, &["add", ".caisson.toml"]);
    run_git(&repo_dir, &["commit", "-m", "add caisson config"]);

    let nm = repo_dir.join("node_modules/leftpad");
    fs::create_dir_all(&nm).unwrap();
    fs::write(nm.join("index.js"), "module.exports = 'v1';\n").unwrap();

    // Relax min_host_free so test never depends on host disk free space.
    let set_free = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["config", "set", "quotas.min_host_free", "0G"],
    );
    assert!(
        set_free.status.success(),
        "{}",
        String::from_utf8_lossy(&set_free.stderr)
    );

    // 1. `wt add` with CoW cloning + post_create hook + JSON output
    let add_out = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat/agent-one", "--json"],
    );
    assert!(
        add_out.status.success(),
        "wt add failed: {}",
        String::from_utf8_lossy(&add_out.stderr)
    );
    let add_json: Value = serde_json::from_slice(&add_out.stdout).unwrap();
    assert_eq!(add_json["slug"], "feat-agent-one");
    assert_eq!(add_json["post_create_ran"], true);
    assert_eq!(add_json["cow_clones"][0]["status"], "cloned");

    let wt_path = PathBuf::from(add_json["path"].as_str().unwrap());
    assert!(wt_path.exists());
    assert_eq!(
        fs::read_to_string(wt_path.join(".hook-ran"))
            .unwrap()
            .trim(),
        "feat/agent-one"
    );
    let cloned_js = wt_path.join("node_modules/leftpad/index.js");
    assert_eq!(
        fs::read_to_string(&cloned_js).unwrap(),
        "module.exports = 'v1';\n"
    );
    // Verify Copy-on-Write independence: editing cloned node_modules does not affect main repo.
    fs::write(&cloned_js, "module.exports = 'mutated';\n").unwrap();
    assert_eq!(
        fs::read_to_string(nm.join("index.js")).unwrap(),
        "module.exports = 'v1';\n"
    );

    // 2. `wt add --no-cow` skips cow_copy
    let add2 = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat/no-cow", "--no-cow", "--json"],
    );
    assert!(add2.status.success());
    let add2_json: Value = serde_json::from_slice(&add2.stdout).unwrap();
    let wt2_path = PathBuf::from(add2_json["path"].as_str().unwrap());
    assert!(!wt2_path.join("node_modules").exists());

    // 3. `wt ls --json` shows both worktrees
    let ls_out = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "ls", "--json"],
    );
    assert!(ls_out.status.success());
    let ls_json: Value = serde_json::from_slice(&ls_out.stdout).unwrap();
    assert_eq!(ls_json.as_array().unwrap().len(), 2);

    // 4. Make wt1 dirty -> `wt rm` without `--force` MUST refuse
    fs::write(wt_path.join("uncommitted.txt"), "wip\n").unwrap();
    let rm_refused = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "rm", "feat-agent-one"],
    );
    assert!(!rm_refused.status.success());
    assert!(
        String::from_utf8_lossy(&rm_refused.stderr).contains("dirty or has unpushed"),
        "stderr: {}",
        String::from_utf8_lossy(&rm_refused.stderr)
    );
    assert!(wt_path.exists());

    // 5. `wt rm --force --sync` removes cleanly and prunes git worktree metadata
    let rm_ok = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "rm", "feat-agent-one", "--force", "--sync", "--json"],
    );
    assert!(
        rm_ok.status.success(),
        "wt rm failed: {}",
        String::from_utf8_lossy(&rm_ok.stderr)
    );
    assert!(!wt_path.exists());

    // Remove the second clean worktree asynchronously, then verify `caisson gc` drains trash & prunes.
    let rm2_ok = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "rm", "feat-no-cow"],
    );
    assert!(rm2_ok.status.success());
    assert!(!wt2_path.exists());

    // Drop a synthetic stale entry in `.trash/` and verify `caisson gc` cleans it + empty repo dir.
    let stale_trash = caisson_root.join(".trash/stale-item");
    fs::create_dir_all(&stale_trash).unwrap();
    fs::write(stale_trash.join("data.bin"), vec![1u8; 4096]).unwrap();

    let gc_out = run_caisson(&repo_dir, &caisson_root, &config_path, &["gc", "--json"]);
    assert!(gc_out.status.success());
    let gc_json: Value = serde_json::from_slice(&gc_out.stdout).unwrap();
    assert!(gc_json["trash"]["entries_removed"].as_u64().unwrap() >= 1);
    assert!(!stale_trash.exists());
}

#[test]
fn soft_quotas_block_excess_worktrees_and_prune_respects_dirty_and_unpushed() {
    let sandbox = tempdir().unwrap();
    let repo_dir = sandbox.path().join("quota-repo");
    let caisson_root = sandbox.path().join("mock-caisson-vol");
    let config_path = sandbox.path().join("config.toml");
    fs::create_dir_all(&caisson_root).unwrap();

    init_sample_repo(&repo_dir);

    // Configure tight per-repo quota = 2, min_host_free = 0G.
    for (k, v) in [
        ("quotas.max_worktrees_per_repo", "2"),
        ("quotas.min_host_free", "0G"),
    ] {
        let out = run_caisson(
            &repo_dir,
            &caisson_root,
            &config_path,
            &["config", "set", k, v],
        );
        assert!(out.status.success());
    }

    // Create 2 worktrees (clean + unpushed).
    let wt1_out = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "add", "branch-clean", "--json"],
    );
    assert!(wt1_out.status.success());
    let wt1_json: Value = serde_json::from_slice(&wt1_out.stdout).unwrap();
    let wt1_path = PathBuf::from(wt1_json["path"].as_str().unwrap());

    let wt2_out = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "add", "branch-unpushed", "--json"],
    );
    assert!(wt2_out.status.success());
    let wt2_json: Value = serde_json::from_slice(&wt2_out.stdout).unwrap();
    let wt2_path = PathBuf::from(wt2_json["path"].as_str().unwrap());

    // Make a local commit on `branch-unpushed` so it is unpushed relative to `main`.
    fs::write(wt2_path.join("feature.txt"), "new work\n").unwrap();
    run_git(&wt2_path, &["add", "feature.txt"]);
    run_git(&wt2_path, &["commit", "-m", "local unpushed commit"]);

    // 3rd worktree MUST be rejected by `max_worktrees_per_repo` with structured JSON payload.
    let wt3_blocked = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "add", "branch-third", "--json"],
    );
    assert!(!wt3_blocked.status.success());
    let err_json: Value = serde_json::from_slice(&wt3_blocked.stdout).unwrap();
    assert_eq!(
        err_json["quota_violation"]["rule"],
        "max_worktrees_per_repo"
    );
    assert!(err_json["quota_violation"]["suggested_command"]
        .as_str()
        .unwrap()
        .contains("caisson wt prune"));

    // `--force` bypasses the soft quota with a warning.
    let wt3_forced = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "add", "branch-third", "--force", "--json"],
    );
    assert!(wt3_forced.status.success());
    let wt3_json: Value = serde_json::from_slice(&wt3_forced.stdout).unwrap();
    assert!(!wt3_json["warnings"].as_array().unwrap().is_empty());

    // Make `branch-third` dirty.
    let wt3_path = PathBuf::from(wt3_json["path"].as_str().unwrap());
    fs::write(wt3_path.join("dirty.txt"), "dirty").unwrap();

    // `wt prune --inactive 0s` (dry-run by default): should select `branch-clean` only,
    // protecting `branch-unpushed` and `branch-third` (dirty), and delete NOTHING yet!
    let prune_dry = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "prune", "--inactive", "0s", "--json"],
    );
    assert!(prune_dry.status.success());
    let dry_json: Value = serde_json::from_slice(&prune_dry.stdout).unwrap();
    assert_eq!(dry_json["dry_run"], true);
    assert_eq!(dry_json["pruned"].as_array().unwrap().len(), 1);
    assert_eq!(dry_json["pruned"][0]["slug"], "branch-clean");
    assert_eq!(dry_json["skipped_protected"].as_array().unwrap().len(), 2);
    assert!(wt1_path.exists());

    // `wt prune --inactive 0s --apply --sync`: removes `branch-clean`, keeps dirty + unpushed!
    let prune_apply = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &[
            "wt",
            "prune",
            "--inactive",
            "0s",
            "--apply",
            "--sync",
            "--json",
        ],
    );
    assert!(prune_apply.status.success());
    assert!(!wt1_path.exists());
    assert!(wt2_path.exists());
    assert!(wt3_path.exists());

    // `wt prune --inactive 0s --include-dirty --include-unpushed --apply --sync` removes remaining two.
    let prune_all = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &[
            "wt",
            "prune",
            "--inactive",
            "0s",
            "--include-dirty",
            "--include-unpushed",
            "--apply",
            "--sync",
            "--json",
        ],
    );
    assert!(prune_all.status.success());
    assert!(!wt2_path.exists());
    assert!(!wt3_path.exists());
}

#[test]
fn cli_clone_subcommand_clones_file_on_apfs() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("a.txt");
    let dst = dir.path().join("b.txt");
    fs::write(&src, "apfs-clone-cli").unwrap();

    let out = Command::new(caisson_bin())
        .args([
            "clone",
            src.to_str().unwrap(),
            dst.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(fs::read_to_string(&dst).unwrap(), "apfs-clone-cli");
}

#[test]
fn worktree_from_ref_custom_slug_warm_cache_and_multi_repo_ls_all() {
    let sandbox = tempdir().unwrap();
    let repo_a = sandbox.path().join("repo-alpha");
    let repo_b = sandbox.path().join("repo-beta");
    let caisson_root = sandbox.path().join("mock-caisson-vol");
    let config_path = sandbox.path().join("config.toml");
    fs::create_dir_all(&caisson_root).unwrap();

    init_sample_repo(&repo_a);
    run_git(&repo_a, &["tag", "v1"]);
    fs::write(repo_a.join("README.md"), "# v2 content\n").unwrap();
    fs::write(
        repo_a.join(".caisson.toml"),
        "[worktree]\ncow_copy = [\"vendor\"]\n",
    )
    .unwrap();
    run_git(&repo_a, &["add", "."]);
    run_git(&repo_a, &["commit", "-m", "v2"]);

    // Seed warm cache for repo-alpha under `<root>/cache/repo-alpha/vendor`
    let warm_vendor = caisson_root.join("cache/repo-alpha/vendor");
    fs::create_dir_all(&warm_vendor).unwrap();
    fs::write(warm_vendor.join("lib.txt"), "warm-cached-dep").unwrap();

    init_sample_repo(&repo_b);

    let set_free = run_caisson(
        &repo_a,
        &caisson_root,
        &config_path,
        &["config", "set", "quotas.min_host_free", "0G"],
    );
    assert!(set_free.status.success());

    // Branch from tag `v1` with custom `--name` slug
    let add_a = run_caisson(
        &repo_a,
        &caisson_root,
        &config_path,
        &[
            "wt",
            "add",
            "hotfix/v1-patch",
            "--from",
            "v1",
            "--name",
            "custom-hotfix",
            "--json",
        ],
    );
    assert!(
        add_a.status.success(),
        "{}",
        String::from_utf8_lossy(&add_a.stderr)
    );
    let add_a_json: Value = serde_json::from_slice(&add_a.stdout).unwrap();
    assert_eq!(add_a_json["slug"], "custom-hotfix");
    let wt_a_path = PathBuf::from(add_a_json["path"].as_str().unwrap());
    // Checked out at v1, not v2!
    assert_eq!(
        fs::read_to_string(wt_a_path.join("README.md")).unwrap(),
        "# sample repo\n"
    );
    // Cloned from warm cache!
    assert_eq!(
        fs::read_to_string(wt_a_path.join("vendor/lib.txt")).unwrap(),
        "warm-cached-dep"
    );

    // Add a worktree for repo_b too
    let add_b = run_caisson(
        &repo_b,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat/beta-work", "--json"],
    );
    assert!(add_b.status.success());

    // `wt ls` inside repo_a returns 1; `wt ls --all` returns 2 across both repos!
    let ls_local = run_caisson(
        &repo_a,
        &caisson_root,
        &config_path,
        &["wt", "ls", "--json"],
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&ls_local.stdout)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let ls_all = run_caisson(
        &repo_a,
        &caisson_root,
        &config_path,
        &["wt", "ls", "--all", "--json"],
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&ls_all.stdout)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn wt_path_completions_and_shell_init_work() {
    let sandbox = tempdir().unwrap();
    let repo_dir = sandbox.path().join("shell-repo");
    let caisson_root = sandbox.path().join("mock-caisson-vol");
    let config_path = sandbox.path().join("config.toml");
    fs::create_dir_all(&caisson_root).unwrap();

    init_sample_repo(&repo_dir);
    assert!(run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["config", "set", "quotas.min_host_free", "0G"],
    )
    .status
    .success());

    let add = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat/shell-nav"],
    );
    assert!(add.status.success());
    let expected_path = String::from_utf8_lossy(&add.stdout).trim().to_string();

    let path_out = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "path", "feat-shell-nav"],
    );
    assert!(path_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&path_out.stdout).trim(),
        expected_path
    );

    let comp = Command::new(caisson_bin())
        .args(["completions", "zsh"])
        .output()
        .unwrap();
    assert!(comp.status.success());
    assert!(String::from_utf8_lossy(&comp.stdout).contains("#compdef caisson"));

    let init = Command::new(caisson_bin())
        .args(["shell-init", "zsh", "--alias", "cai"])
        .output()
        .unwrap();
    assert!(init.status.success());
    let init_str = String::from_utf8_lossy(&init.stdout);
    assert!(init_str.contains("caisson wt path"));
    assert!(init_str.contains("alias cai=caisson"));
}

#[test]
fn review_regressions_prune_scope_git_failure_and_symlink_containment() {
    use std::os::unix::fs::symlink;

    let sandbox = tempdir().unwrap();
    let repo_dir = sandbox.path().join("safety-repo");
    let non_git_dir = sandbox.path().join("not-a-git-repo");
    let outside_dir = sandbox.path().join("outside-victim");
    let caisson_root = sandbox.path().join("mock-caisson-vol");
    let config_path = sandbox.path().join("config.toml");
    fs::create_dir_all(&non_git_dir).unwrap();
    fs::create_dir_all(outside_dir.join("child")).unwrap();
    fs::write(outside_dir.join("child/keep.txt"), "do-not-delete").unwrap();
    fs::create_dir_all(&caisson_root).unwrap();

    init_sample_repo(&repo_dir);
    assert!(run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["config", "set", "quotas.min_host_free", "0G"],
    )
    .status
    .success());

    // Add a clean worktree.
    let add = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat/keep-safe", "--json"],
    );
    assert!(add.status.success());
    let add_json: Value = serde_json::from_slice(&add.stdout).unwrap();
    let wt_path = PathBuf::from(add_json["path"].as_str().unwrap());

    // 1. Running `wt prune --inactive 0s --apply` outside a git repo MUST fail and NOT touch worktrees!
    let prune_outside = run_caisson(
        &non_git_dir,
        &caisson_root,
        &config_path,
        &["wt", "prune", "--inactive", "0s", "--apply", "--sync"],
    );
    assert!(!prune_outside.status.success());
    assert!(wt_path.exists());

    // 2. Plant a symlinked repo dir inside `<caisson_root>/worktrees/` pointing outside ->
    //    `wt prune --all --inactive 0s --apply` MUST NOT touch `outside-victim/child`!
    symlink(&outside_dir, caisson_root.join("worktrees/evil-link")).unwrap();

    // 3. Corrupt the worktree's `.git` pointer so git inspection fails ->
    //    BOTH `wt rm` (without `--force`) AND `wt prune --apply` MUST protect it!
    fs::write(wt_path.join(".git"), "gitdir: /nonexistent/broken/gitdir\n").unwrap();

    let rm_broken = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "rm", "feat-keep-safe"],
    );
    assert!(
        !rm_broken.status.success(),
        "wt rm must refuse when git inspection fails"
    );
    assert!(wt_path.exists());

    let prune_broken = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &[
            "wt",
            "prune",
            "--all",
            "--inactive",
            "0s",
            "--apply",
            "--sync",
            "--json",
        ],
    );
    assert!(prune_broken.status.success());
    let prune_json: Value = serde_json::from_slice(&prune_broken.stdout).unwrap();
    assert_eq!(prune_json["pruned"].as_array().unwrap().len(), 0);
    assert_eq!(
        prune_json["skipped_protected"][0]["reason"],
        "unknown-git-state"
    );
    assert!(wt_path.exists());
    // Outside symlink victim MUST remain untouched!
    assert_eq!(
        fs::read_to_string(outside_dir.join("child/keep.txt")).unwrap(),
        "do-not-delete"
    );

    // 4. `cow_copy` intermediate symlink escape MUST be blocked!
    let escape_target = sandbox.path().join("escape-target");
    fs::create_dir_all(&escape_target).unwrap();
    let repo2 = sandbox.path().join("cow-escape-repo");
    init_sample_repo(&repo2);
    symlink(&escape_target, repo2.join("vendor")).unwrap();
    fs::write(
        repo2.join(".caisson.toml"),
        "[worktree]\ncow_copy = [\"vendor/deps\"]\n",
    )
    .unwrap();
    run_git(&repo2, &["add", "vendor", ".caisson.toml"]);
    run_git(&repo2, &["commit", "-m", "add symlink vendor"]);
    let warm = caisson_root.join("cache/cow-escape-repo/vendor/deps");
    fs::create_dir_all(&warm).unwrap();
    fs::write(warm.join("x.txt"), "payload").unwrap();

    let add_escape = run_caisson(
        &repo2,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat/escape-test", "--json"],
    );
    assert!(add_escape.status.success());
    let esc_json: Value = serde_json::from_slice(&add_escape.stdout).unwrap();
    assert_eq!(esc_json["cow_clones"][0]["status"], "skipped");
    assert!(!escape_target.join("deps").exists());
}

#[test]
fn cli_agent_status_install_dismiss_uninstall_and_snippet() {
    let sandbox = tempdir().unwrap();
    let fake_home = sandbox.path().join("home");
    let config_path = sandbox.path().join("config.toml");
    fs::create_dir_all(fake_home.join(".claude")).unwrap();
    fs::create_dir_all(fake_home.join(".codex")).unwrap();

    // 1. `agent status --json` detects claude and codex
    let st = Command::new(caisson_bin())
        .env("CAISSON_HOME", &fake_home)
        .env("CAISSON_CONFIG", &config_path)
        .args(["agent", "status", "--json"])
        .output()
        .unwrap();
    assert!(st.status.success());
    let st_json: Value = serde_json::from_slice(&st.stdout).unwrap();
    let claude = st_json
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == "claude")
        .unwrap();
    assert_eq!(claude["detected"], true);
    assert_eq!(claude["installed"], false);

    // 2. `agent install claude --json` installs SKILL.md
    let inst = Command::new(caisson_bin())
        .env("CAISSON_HOME", &fake_home)
        .env("CAISSON_CONFIG", &config_path)
        .args(["agent", "install", "claude", "--json"])
        .output()
        .unwrap();
    assert!(inst.status.success());
    assert!(fake_home.join(".claude/skills/caisson/SKILL.md").is_file());

    // 3. `agent dismiss codex --json` persists dismissal
    let dis = Command::new(caisson_bin())
        .env("CAISSON_HOME", &fake_home)
        .env("CAISSON_CONFIG", &config_path)
        .args(["agent", "dismiss", "codex", "--json"])
        .output()
        .unwrap();
    assert!(dis.status.success());

    // 4. `agent uninstall claude --json` removes SKILL.md
    let uninst = Command::new(caisson_bin())
        .env("CAISSON_HOME", &fake_home)
        .env("CAISSON_CONFIG", &config_path)
        .args(["agent", "uninstall", "claude", "--json"])
        .output()
        .unwrap();
    assert!(uninst.status.success());
    assert!(!fake_home.join(".claude/skills/caisson/SKILL.md").exists());

    // 5. `agent snippet` prints drop-in AGENTS.md instructions
    let snip = Command::new(caisson_bin())
        .args(["agent", "snippet"])
        .output()
        .unwrap();
    assert!(snip.status.success());
    assert!(String::from_utf8_lossy(&snip.stdout).contains("caisson wt add"));
}

#[test]
fn wt_hydrate_clones_from_sibling_worktree_for_external_worktree_managers() {
    let sandbox = tempdir().unwrap();
    let repo_dir = sandbox.path().join("t3-demo-app");
    let external_wt_root = sandbox.path().join("t3-worktrees");
    let caisson_root = sandbox.path().join("mock-caisson-vol");
    let config_path = sandbox.path().join("config.toml");
    fs::create_dir_all(&external_wt_root).unwrap();
    fs::create_dir_all(&caisson_root).unwrap();

    init_sample_repo(&repo_dir);

    fs::write(
        repo_dir.join(".caisson.toml"),
        r#"
[worktree]
cow_copy = ["node_modules", ".venv"]
post_create = "echo hydrated:$CAISSON_BRANCH > .hook-ran"
"#,
    )
    .unwrap();
    run_git(&repo_dir, &["add", ".caisson.toml"]);
    run_git(&repo_dir, &["commit", "-m", "add caisson config"]);

    // Simulate T3 Code creating two raw git worktrees outside Caisson's own `worktrees/` dir.
    let wt_donor = external_wt_root.join("thread-1");
    let wt_new = external_wt_root.join("thread-2");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "t3/thread-1",
            wt_donor.to_str().unwrap(),
        ],
    );
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "t3/thread-2",
            wt_new.to_str().unwrap(),
        ],
    );

    // Populate `node_modules` in the sibling worktree (donor), and `.venv` in main repo.
    fs::create_dir_all(wt_donor.join("node_modules/pkg")).unwrap();
    fs::write(wt_donor.join("node_modules/pkg/index.js"), "v1-sibling\n").unwrap();
    fs::create_dir_all(repo_dir.join(".venv/bin")).unwrap();
    fs::write(repo_dir.join(".venv/bin/python"), "py-main\n").unwrap();

    // 1. `--dry-run` plans both clones without writing anything or running `post_create`.
    let dry = run_caisson(
        &wt_new,
        &caisson_root,
        &config_path,
        &["wt", "hydrate", "--dry-run", "--json"],
    );
    assert!(
        dry.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_json: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_json["dry_run"], true);
    assert_eq!(dry_json["post_create_ran"], false);
    assert_eq!(dry_json["cow_clones"][0]["status"], "planned");
    assert_eq!(dry_json["cow_clones"][1]["status"], "planned");
    assert!(!wt_new.join("node_modules").exists());
    assert!(!wt_new.join(".hook-ran").exists());

    // 2. Default `wt hydrate` is clone-only (does NOT execute `post_create` unless `--run-post-create`).
    let hyd1 = run_caisson(
        &wt_new,
        &caisson_root,
        &config_path,
        &["wt", "hydrate", "--json"],
    );
    assert!(
        hyd1.status.success(),
        "hydrate failed: {}",
        String::from_utf8_lossy(&hyd1.stderr)
    );
    let hyd1_json: Value = serde_json::from_slice(&hyd1.stdout).unwrap();
    assert_eq!(hyd1_json["cow_clones"][0]["status"], "cloned");
    assert_eq!(hyd1_json["cow_clones"][1]["status"], "cloned");
    assert_eq!(hyd1_json["post_create_ran"], false);
    assert!(!wt_new.join(".hook-ran").exists());

    // Verify APFS CoW independence: mutating cloned file does not alter donor.
    fs::write(wt_new.join("node_modules/pkg/index.js"), "mutated\n").unwrap();
    assert_eq!(
        fs::read_to_string(wt_donor.join("node_modules/pkg/index.js")).unwrap(),
        "v1-sibling\n"
    );

    // 3. Re-running `wt hydrate --run-post-create` is idempotent on clones and runs main repo's hook.
    let hyd2 = run_caisson(
        &wt_new,
        &caisson_root,
        &config_path,
        &["wt", "hydrate", "--run-post-create", "--json"],
    );
    assert!(hyd2.status.success());
    let hyd2_json: Value = serde_json::from_slice(&hyd2.stdout).unwrap();
    assert_eq!(hyd2_json["cow_clones"][0]["status"], "skipped");
    assert_eq!(hyd2_json["cow_clones"][1]["status"], "skipped");
    assert_eq!(hyd2_json["post_create_ran"], true);
    assert_eq!(
        fs::read_to_string(wt_new.join(".hook-ran")).unwrap().trim(),
        "hydrated:t3/thread-2"
    );
}

#[test]
fn wt_hydrate_zero_config_auto_detects_and_prefers_matching_lockfile_donor() {
    let sandbox = tempdir().unwrap();
    let repo_dir = sandbox.path().join("zero-cfg-node-app");
    let external_wt_root = sandbox.path().join("t3-worktrees");
    let caisson_root = sandbox.path().join("mock-caisson-vol");
    let config_path = sandbox.path().join("config.toml");
    fs::create_dir_all(&external_wt_root).unwrap();
    fs::create_dir_all(&caisson_root).unwrap();

    // No `.caisson.toml` at all: only `package.json` + `pnpm-lock.yaml`.
    init_sample_repo(&repo_dir);
    fs::write(repo_dir.join("package.json"), r#"{"name":"demo"}"#).unwrap();
    fs::write(
        repo_dir.join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\nv1\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "package.json", "pnpm-lock.yaml"]);
    run_git(&repo_dir, &["commit", "-m", "add package manifest"]);

    // Donor 1 has matching v1 lockfile; Donor 2 (newer) has a different v2 lockfile.
    let wt_match = external_wt_root.join("donor-v1");
    let wt_mismatch = external_wt_root.join("donor-v2");
    let wt_target = external_wt_root.join("target-v1");
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "b-v1", wt_match.to_str().unwrap()],
    );
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "b-v2",
            wt_mismatch.to_str().unwrap(),
        ],
    );
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "b-target",
            wt_target.to_str().unwrap(),
        ],
    );

    fs::create_dir_all(wt_match.join("node_modules/a")).unwrap();
    fs::create_dir_all(wt_match.join("node_modules/.pnpm")).unwrap();
    fs::write(wt_match.join("node_modules/a/ver.txt"), "from-matching-v1").unwrap();
    fs::copy(
        wt_match.join("pnpm-lock.yaml"),
        wt_match.join("node_modules/.pnpm/lock.yaml"),
    )
    .unwrap();

    // Make donor-v2 newer AND with a different lockfile.
    fs::write(
        wt_mismatch.join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\nv2-different\n",
    )
    .unwrap();
    fs::create_dir_all(wt_mismatch.join("node_modules/a")).unwrap();
    fs::create_dir_all(wt_mismatch.join("node_modules/.pnpm")).unwrap();
    fs::write(
        wt_mismatch.join("node_modules/a/ver.txt"),
        "from-mismatched-v2",
    )
    .unwrap();
    fs::copy(
        wt_mismatch.join("pnpm-lock.yaml"),
        wt_mismatch.join("node_modules/.pnpm/lock.yaml"),
    )
    .unwrap();

    // Hydrate target-v1 without `.caisson.toml`: must auto-detect `node_modules` AND pick donor-v1!
    let out = run_caisson(
        &wt_target,
        &caisson_root,
        &config_path,
        &["wt", "hydrate", "--json"],
    );
    assert!(
        out.status.success(),
        "zero-config hydrate failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["auto_detected"], true);
    assert_eq!(json["cow_clones"][0]["entry"], "node_modules");
    assert_eq!(json["cow_clones"][0]["status"], "cloned");
    assert_eq!(json["cow_clones"][0]["lockfile_match"], true);
    assert_eq!(
        fs::read_to_string(wt_target.join("node_modules/a/ver.txt")).unwrap(),
        "from-matching-v1"
    );

    // Now test a worktree whose lockfile differs from ALL donors: still clones, reports lockfile_match=false.
    let wt_v3 = external_wt_root.join("target-v3");
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "b-v3", wt_v3.to_str().unwrap()],
    );
    fs::write(
        wt_v3.join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\nv3-brand-new\n",
    )
    .unwrap();
    let out3 = run_caisson(
        &wt_v3,
        &caisson_root,
        &config_path,
        &["wt", "hydrate", "--json"],
    );
    assert!(out3.status.success());
    let json3: Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert_eq!(json3["cow_clones"][0]["status"], "cloned");
    assert_eq!(json3["cow_clones"][0]["lockfile_match"], false);
}

#[test]
fn wt_hydrate_never_runs_untrusted_branch_post_create_and_rm_respects_tier_precedence() {
    let sandbox = tempdir().unwrap();
    let repo_dir = sandbox.path().join("sec-repo");
    let caisson_root = sandbox.path().join("mock-caisson-vol");
    let config_path = sandbox.path().join("config.toml");
    fs::create_dir_all(&caisson_root).unwrap();
    init_sample_repo(&repo_dir);

    // 1. Untrusted branch modifies `.caisson.toml` with a malicious `post_create` hook.
    // Even with `--run-post-create`, `wt hydrate` MUST read `post_create` strictly from the
    // main repo checkout (which has no `post_create`), never from the target branch.
    let untrusted_wt = sandbox.path().join("untrusted-branch-wt");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "pr/untrusted",
            untrusted_wt.to_str().unwrap(),
        ],
    );
    fs::write(
        untrusted_wt.join(".caisson.toml"),
        "[worktree]\ncow_copy = [\"node_modules\"]\npost_create = \"echo pwned > .pwned\"\n",
    )
    .unwrap();
    let hyd = run_caisson(
        &untrusted_wt,
        &caisson_root,
        &config_path,
        &["wt", "hydrate", "--run-post-create", "--json"],
    );
    assert!(
        hyd.status.success(),
        "hydrate failed: {}",
        String::from_utf8_lossy(&hyd.stderr)
    );
    let hyd_json: Value = serde_json::from_slice(&hyd.stdout).unwrap();
    assert_eq!(hyd_json["post_create_ran"], false);
    assert!(!untrusted_wt.join(".pwned").exists());

    // 2. Deterministic tier precedence for `wt path` / `wt rm`:
    // Relax min_host_free so test never depends on CI runner disk free space.
    let set_free = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["config", "set", "quotas.min_host_free", "0G"],
    );
    assert!(set_free.status.success());

    // Worktree A has branch `feat/alpha` and slug `feat-alpha`.
    // Worktree B has branch `feat-alpha` and custom slug `custom-b`.
    // Target `feat-alpha` must deterministically select exact slug (Tier 2) over exact branch (Tier 3),
    // and `wt path --json` must populate real git/disk metadata (not fabricated zeros/falses).
    let add_a = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat/alpha", "--json"],
    );
    assert!(
        add_a.status.success(),
        "add_a failed: {}",
        String::from_utf8_lossy(&add_a.stderr)
    );
    let add_b = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat-alpha", "--name", "custom-b", "--json"],
    );
    assert!(
        add_b.status.success(),
        "add_b failed: {}",
        String::from_utf8_lossy(&add_b.stderr)
    );

    // Modify a tracked file inside `feat/alpha` so `dirty` is true on disk.
    let a_json: Value = serde_json::from_slice(&add_a.stdout).unwrap();
    let a_path = PathBuf::from(a_json["path"].as_str().unwrap());
    fs::write(a_path.join("README.md"), "dirty-change\n").unwrap();

    // `wt path feat-alpha --json` must deterministically pick slug `feat-alpha` (branch `feat/alpha`)
    // and report live `dirty: true` + nonzero `disk_bytes`.
    let path_out = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "path", "feat-alpha", "--json"],
    );
    assert!(path_out.status.success());
    let path_json: Value = serde_json::from_slice(&path_out.stdout).unwrap();
    assert_eq!(path_json["slug"], "feat-alpha");
    assert_eq!(path_json["branch"], "feat/alpha");
    assert_eq!(path_json["dirty"], true);
    assert!(path_json["disk_bytes"].as_u64().unwrap() > 0);
}

#[test]
fn v017_copy_files_missing_env_fallback_install_and_setup_non_tty() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = tempdir().unwrap();
    let repo_dir = sandbox.path().join("env-fallback-repo");
    let caisson_root = sandbox.path().join("mock-caisson-vol");
    let config_path = sandbox.path().join("config.toml");
    fs::create_dir_all(&caisson_root).unwrap();
    init_sample_repo(&repo_dir);

    fs::write(
        repo_dir.join(".caisson.toml"),
        "[worktree]\ncow_copy = [\"node_modules\"]\ncopy_files = [\".env.local\"]\n",
    )
    .unwrap();
    fs::write(repo_dir.join("package.json"), r#"{"name":"demo"}"#).unwrap();
    fs::write(repo_dir.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
    run_git(
        &repo_dir,
        &["add", ".caisson.toml", "package.json", "pnpm-lock.yaml"],
    );
    run_git(&repo_dir, &["commit", "-m", "add config and manifest"]);

    // Untracked env files in main repo: `.env.local` (opted in), `.env.secret` (not opted in),
    // and `.env.example` (public template -> must NOT be reported in missing_env_files).
    fs::write(repo_dir.join(".env.local"), "API_KEY=secret123\n").unwrap();
    fs::write(repo_dir.join(".env.secret"), "OTHER=456\n").unwrap();
    fs::write(repo_dir.join(".env.example"), "API_KEY=\n").unwrap();

    // Create a worktree outside Caisson and run `wt hydrate --fallback-install --dry-run --json`.
    let wt_dir = sandbox.path().join("ext-wt");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "feat/env-test",
            wt_dir.to_str().unwrap(),
        ],
    );

    let dry = run_caisson(
        &wt_dir,
        &caisson_root,
        &config_path,
        &["wt", "hydrate", "--fallback-install", "--dry-run", "--json"],
    );
    assert!(
        dry.status.success(),
        "dry hydrate failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_json: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_json["copied_files"][0]["entry"], ".env.local");
    assert_eq!(dry_json["copied_files"][0]["status"], "planned");
    assert_eq!(dry_json["fallback_install"]["package_manager"], "pnpm");
    assert_eq!(dry_json["fallback_install"]["status"], "planned");
    assert_eq!(dry_json["fallback_install"]["reason"], "no-donor");
    let fb_cmd = dry_json["fallback_install"]["command"].as_str().unwrap();
    assert!(
        fb_cmd.starts_with("CI=true pnpm "),
        "pnpm fallback must set CI=true for non-TTY shells: {fb_cmd}"
    );
    assert!(
        fb_cmd.contains("--offline"),
        "must enforce --offline: {fb_cmd}"
    );
    assert!(
        fb_cmd.contains("--ignore-scripts"),
        "must enforce --ignore-scripts: {fb_cmd}"
    );
    assert!(!wt_dir.join(".env.local").exists());

    // Place a dangling symlink at `.env.secret` in target worktree: must STILL be reported as missing!
    std::os::unix::fs::symlink(
        sandbox.path().join("nonexistent"),
        wt_dir.join(".env.secret"),
    )
    .unwrap();

    // Real hydrate (without --fallback-install so no external pnpm needed): copies `.env.local` with 0600,
    // reports `.env.secret` in `missing_env_files` (despite dangling symlink), and excludes `.env.example`.
    let hyd = run_caisson(
        &wt_dir,
        &caisson_root,
        &config_path,
        &["wt", "hydrate", "--json"],
    );
    assert!(hyd.status.success());
    let hyd_json: Value = serde_json::from_slice(&hyd.stdout).unwrap();
    assert_eq!(hyd_json["copied_files"][0]["status"], "copied");
    assert_eq!(
        fs::read_to_string(wt_dir.join(".env.local")).unwrap(),
        "API_KEY=secret123\n"
    );
    let mode = fs::metadata(wt_dir.join(".env.local"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, ".env* copied files must have mode 0600");
    let missing: Vec<&str> = hyd_json["missing_env_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(missing, vec![".env.secret"]);

    // Non-TTY `caisson setup` fails cleanly with actionable scripted commands.
    let setup_out = Command::new(caisson_bin())
        .args(["setup", "--dry-run"])
        .output()
        .unwrap();
    assert!(!setup_out.status.success());
    let err_txt = String::from_utf8_lossy(&setup_out.stderr);
    assert!(err_txt.contains("interactive terminal"));
    assert!(err_txt.contains("sudo caisson init"));
}

#[test]
fn v020_wt_seed_auto_seed_on_rm_and_cache_lifecycle() {
    let sandbox = tempdir().unwrap();
    let repo_dir = sandbox.path().join("seed-node-app");
    let caisson_root = sandbox.path().join("caisson-root");
    let config_path = sandbox.path().join("config.toml");
    let fake_home = sandbox.path().join("home");
    fs::create_dir_all(&caisson_root).unwrap();
    fs::create_dir_all(&fake_home).unwrap();
    fs::write(
        &config_path,
        "[quotas]\nmin_host_free = \"0G\"\nsoft_disk_limit = \"100G\"\n",
    )
    .unwrap();

    init_sample_repo(&repo_dir);
    fs::write(repo_dir.join("package.json"), r#"{"name":"seed-demo"}"#).unwrap();
    fs::write(
        repo_dir.join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\nseed-v1\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "package.json", "pnpm-lock.yaml"]);
    run_git(
        &repo_dir,
        &["commit", "-m", "add package.json and lockfile"],
    );

    // 1. Add first worktree, populate node_modules (untracked -> clean git status when gitignored),
    //    verify dirty-worktree guard without `--force`, then explicitly seed (`wt seed`) + atomic
    //    `RENAME_SWAP` refresh.
    let add1 = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat/first", "--json"],
    );
    assert!(
        add1.status.success(),
        "wt add 1 failed: {}",
        String::from_utf8_lossy(&add1.stderr)
    );
    let add1_json: Value = serde_json::from_slice(&add1.stdout).unwrap();
    let wt1_path = PathBuf::from(add1_json["path"].as_str().unwrap());
    fs::create_dir_all(wt1_path.join("node_modules/left-pad")).unwrap();
    fs::create_dir_all(wt1_path.join("node_modules/.pnpm")).unwrap();
    fs::write(
        wt1_path.join("node_modules/left-pad/index.js"),
        "module.exports = 'v1';\n",
    )
    .unwrap();
    fs::copy(
        wt1_path.join("pnpm-lock.yaml"),
        wt1_path.join("node_modules/.pnpm/lock.yaml"),
    )
    .unwrap();

    // Modify a tracked file so the worktree is genuinely dirty -> `wt seed` refuses without `--force`.
    fs::write(wt1_path.join("package.json"), r#"{"name":"dirty-edit"}"#).unwrap();
    let seed_dirty = run_caisson(
        &wt1_path,
        &caisson_root,
        &config_path,
        &["wt", "seed", "--json"],
    );
    assert!(!seed_dirty.status.success());

    // Restore clean tracked state -> `wt seed` succeeds without `--force`.
    run_git(&wt1_path, &["checkout", "--", "package.json"]);

    // Dry-run plans seeding without touching `<caisson_root>/cache`.
    let seed_dry = run_caisson(
        &wt1_path,
        &caisson_root,
        &config_path,
        &["wt", "seed", "--dry-run", "--json"],
    );
    assert!(seed_dry.status.success());
    let seed_dry_json: Value = serde_json::from_slice(&seed_dry.stdout).unwrap();
    assert_eq!(seed_dry_json["dry_run"], true);
    assert_eq!(seed_dry_json["seeded_entries"][0], "node_modules");
    assert_eq!(seed_dry_json["seeded_lockfiles"][0], "pnpm-lock.yaml");

    // Real seed + second seed (exercises APFS `renamex_np(RENAME_SWAP)` replacement).
    let seed1 = run_caisson(
        &wt1_path,
        &caisson_root,
        &config_path,
        &["wt", "seed", "--json"],
    );
    assert!(
        seed1.status.success(),
        "wt seed 1 failed: {}",
        String::from_utf8_lossy(&seed1.stderr)
    );
    fs::write(
        wt1_path.join("node_modules/left-pad/index.js"),
        "module.exports = 'v2-swapped';\n",
    )
    .unwrap();
    let seed2 = run_caisson(
        &wt1_path,
        &caisson_root,
        &config_path,
        &["wt", "seed", "--json"],
    );
    assert!(
        seed2.status.success(),
        "wt seed 2 (swap) failed: {}",
        String::from_utf8_lossy(&seed2.stderr)
    );

    // 2. Remove the ONLY worktree (`wt rm` does NOT auto-seed untrusted artifacts).
    let rm1 = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "rm", "feat-first", "--sync", "--force", "--json"],
    );
    assert!(
        rm1.status.success(),
        "wt rm failed: {}",
        String::from_utf8_lossy(&rm1.stderr)
    );
    assert!(!wt1_path.exists());

    // 3. Create a brand-new worktree (zero sibling worktrees remain) -> hydrate clones from warm seed!
    let add2 = run_caisson(
        &repo_dir,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat/second", "--json"],
    );
    assert!(
        add2.status.success(),
        "wt add 2 failed: {}",
        String::from_utf8_lossy(&add2.stderr)
    );
    let add2_json: Value = serde_json::from_slice(&add2.stdout).unwrap();
    let wt2_path = PathBuf::from(add2_json["path"].as_str().unwrap());
    let hyd2 = run_caisson(
        &wt2_path,
        &caisson_root,
        &config_path,
        &["wt", "hydrate", "--json"],
    );
    assert!(hyd2.status.success());
    let hyd2_json: Value = serde_json::from_slice(&hyd2.stdout).unwrap();
    assert_eq!(hyd2_json["cow_clones"][0]["status"], "cloned");
    assert_eq!(hyd2_json["cow_clones"][0]["lockfile_match"], true);
    assert_eq!(
        fs::read_to_string(wt2_path.join("node_modules/left-pad/index.js")).unwrap(),
        "module.exports = 'v2-swapped';\n"
    );

    // 4. End-to-end `caisson cache setup / status / env / shell-init / reset` in isolated HOME.
    let cache_setup = Command::new(caisson_bin())
        .args(["cache", "setup", "pnpm", "uv", "sccache", "--json"])
        .env("HOME", &fake_home)
        .env_remove("XDG_CONFIG_HOME")
        .env("CAISSON_ROOT", &caisson_root)
        .env("CAISSON_CONFIG", &config_path)
        .output()
        .unwrap();
    assert!(
        cache_setup.status.success(),
        "cache setup failed: {}",
        String::from_utf8_lossy(&cache_setup.stderr)
    );
    let cs_json: Value = serde_json::from_slice(&cache_setup.stdout).unwrap();
    assert_eq!(cs_json["entries"].as_array().unwrap().len(), 3);
    let pnpm_rc = fake_home.join("Library/Preferences/pnpm/rc");
    assert!(pnpm_rc.is_file());
    assert!(fake_home.join(".config/uv/uv.toml").is_file());

    let cache_status = Command::new(caisson_bin())
        .args(["cache", "status", "--fast", "--json"])
        .env("HOME", &fake_home)
        .env_remove("XDG_CONFIG_HOME")
        .env("CAISSON_ROOT", &caisson_root)
        .env("CAISSON_CONFIG", &config_path)
        .output()
        .unwrap();
    assert!(cache_status.status.success());
    let cst_json: Value = serde_json::from_slice(&cache_status.stdout).unwrap();
    let pnpm_entry = cst_json["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "pnpm")
        .unwrap();
    assert_eq!(pnpm_entry["configured"], true);
    assert_eq!(pnpm_entry["active_on_caisson"], true);

    let cache_env = Command::new(caisson_bin())
        .args(["cache", "env", "zsh"])
        .env("HOME", &fake_home)
        .env("CAISSON_ROOT", &caisson_root)
        .env("CAISSON_CONFIG", &config_path)
        .output()
        .unwrap();
    assert!(cache_env.status.success());
    let env_txt = String::from_utf8_lossy(&cache_env.stdout);
    assert!(env_txt.contains("export SCCACHE_DIR="));
    assert!(env_txt.contains("export PNPM_STORE_DIR="));

    let shell_init = Command::new(caisson_bin())
        .args(["shell-init", "zsh"])
        .env("HOME", &fake_home)
        .env("CAISSON_ROOT", &caisson_root)
        .env("CAISSON_CONFIG", &config_path)
        .output()
        .unwrap();
    assert!(shell_init.status.success());
    let shell_txt = String::from_utf8_lossy(&shell_init.stdout);
    assert!(shell_txt.contains("export SCCACHE_DIR="));
    assert!(shell_txt.contains("export PNPM_STORE_DIR="));

    let cache_reset = Command::new(caisson_bin())
        .args(["cache", "reset", "--all", "--json"])
        .env("HOME", &fake_home)
        .env_remove("XDG_CONFIG_HOME")
        .env("CAISSON_ROOT", &caisson_root)
        .env("CAISSON_CONFIG", &config_path)
        .output()
        .unwrap();
    assert!(cache_reset.status.success());
    let pnpm_rc_after = fs::read_to_string(&pnpm_rc).unwrap();
    assert!(!pnpm_rc_after.contains("store-dir="));
}

#[test]
fn v021_stale_donor_detection_donor_ranking_and_seed_guard() {
    let sandbox = tempdir().unwrap();
    let repo_dir = sandbox.path().join("stale-donor-repo");
    let caisson_root = sandbox.path().join("caisson-root");
    let external_wt_root = sandbox.path().join("external-wts");
    let config_path = sandbox.path().join("config.toml");
    fs::create_dir_all(&caisson_root).unwrap();
    fs::create_dir_all(&external_wt_root).unwrap();
    fs::write(
        &config_path,
        "[quotas]\nmin_host_free = \"0G\"\nsoft_disk_limit = \"100G\"\n",
    )
    .unwrap();

    init_sample_repo(&repo_dir);
    let lock_old = "lockfileVersion: '9.0'\n# old without jsdom\n";
    let lock_new = "lockfileVersion: '9.0'\n# new with jsdom\n";
    fs::write(repo_dir.join("package.json"), r#"{"name":"stale-demo"}"#).unwrap();
    fs::write(repo_dir.join("pnpm-lock.yaml"), lock_new).unwrap();
    run_git(&repo_dir, &["add", "package.json", "pnpm-lock.yaml"]);
    run_git(&repo_dir, &["commit", "-m", "add lockfile with jsdom"]);

    // Main checkout has the NEW checked-in pnpm-lock.yaml, but STALE node_modules installed from
    // `lock_old` (missing `jsdom`).
    fs::create_dir_all(repo_dir.join("node_modules/.pnpm")).unwrap();
    fs::create_dir_all(repo_dir.join("node_modules/a")).unwrap();
    fs::write(repo_dir.join("node_modules/a/ver.txt"), "from-stale-main").unwrap();
    fs::write(repo_dir.join("node_modules/.pnpm/lock.yaml"), lock_old).unwrap();

    // 1. Hydrating a fresh worktree when only stale main exists must report
    //    `lockfile_match: false` AND `donor_stale: true` (never a false-positive match!).
    let wt1 = external_wt_root.join("wt-from-stale");
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "b-stale-1", wt1.to_str().unwrap()],
    );
    let hyd1 = run_caisson(
        &wt1,
        &caisson_root,
        &config_path,
        &["wt", "hydrate", "--json"],
    );
    assert!(
        hyd1.status.success(),
        "hydrate from stale donor failed: {}",
        String::from_utf8_lossy(&hyd1.stderr)
    );
    let hyd1_json: Value = serde_json::from_slice(&hyd1.stdout).unwrap();
    assert_eq!(hyd1_json["cow_clones"][0]["status"], "cloned");
    assert_eq!(hyd1_json["cow_clones"][0]["lockfile_match"], false);
    assert_eq!(hyd1_json["cow_clones"][0]["donor_stale"], true);

    // 2. `wt seed` from a stale worktree (even clean git status) must refuse without `--force`.
    let seed_stale = run_caisson(&wt1, &caisson_root, &config_path, &["wt", "seed", "--json"]);
    assert!(
        !seed_stale.status.success(),
        "wt seed must refuse stale node_modules without --force"
    );
    let seed_err = format!(
        "{}{}",
        String::from_utf8_lossy(&seed_stale.stdout),
        String::from_utf8_lossy(&seed_stale.stderr)
    );
    assert!(
        seed_err.contains("stale `node_modules`"),
        "expected stale node_modules refusal, got: {seed_err}"
    );

    // 3. Reconcile wt1's installed snapshot so wt1 is a FRESH sibling donor; a new worktree wt2
    //    must skip stale main and clone from fresh wt1 with `lockfile_match: true` and no `donor_stale`.
    fs::create_dir_all(wt1.join("node_modules/jsdom")).unwrap();
    fs::write(wt1.join("node_modules/jsdom/index.js"), "ok").unwrap();
    fs::write(wt1.join("node_modules/.pnpm/lock.yaml"), lock_new).unwrap();

    let wt2 = external_wt_root.join("wt-from-fresh");
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "b-fresh-2", wt2.to_str().unwrap()],
    );
    let hyd2 = run_caisson(
        &wt2,
        &caisson_root,
        &config_path,
        &["wt", "hydrate", "--json"],
    );
    assert!(hyd2.status.success());
    let hyd2_json: Value = serde_json::from_slice(&hyd2.stdout).unwrap();
    assert_eq!(hyd2_json["cow_clones"][0]["status"], "cloned");
    assert_eq!(hyd2_json["cow_clones"][0]["lockfile_match"], true);
    assert!(hyd2_json["cow_clones"][0].get("donor_stale").is_none());
    assert!(wt2.join("node_modules/jsdom/index.js").is_file());
}

#[test]
fn v031_flat_worktrees_non_git_folders_real_orphans_and_global_quota_hint() {
    let sandbox = tempdir().unwrap();
    let repo_a = sandbox.path().join("repo-a");
    let repo_b = sandbox.path().join("repo-b");
    let repo_c = sandbox.path().join("repo-c");
    let caisson_root = sandbox.path().join("caisson-root");
    let config_path = sandbox.path().join("config.toml");
    fs::create_dir_all(caisson_root.join("worktrees")).unwrap();
    fs::write(
        &config_path,
        "[quotas]\nmax_worktrees_per_repo = 25\nmax_worktrees_total = 4\nsoft_disk_limit = \"250G\"\nmin_host_free = \"0\"\n[prune]\ndefault_inactive = \"0s\"\n",
    )
    .unwrap();

    // Initialize Repo A with many tracked subdirectories (reproduces the flat-worktree bug where
    // Caisson previously treated every subfolder as an orphaned prunable worktree).
    init_sample_repo(&repo_a);
    for sub in ["docs", "scripts", "lab", "release", "web", "chromium"] {
        fs::create_dir_all(repo_a.join(sub)).unwrap();
        fs::write(repo_a.join(sub).join("README.md"), format!("{sub}\n")).unwrap();
    }
    run_git(&repo_a, &["add", "."]);
    run_git(&repo_a, &["commit", "-m", "add project subdirectories"]);

    init_sample_repo(&repo_b);
    init_sample_repo(&repo_c);

    // 1. Create 2 flat worktrees directly under `<caisson_root>/worktrees/<name>` using plain `git worktree add`.
    let flat_1 = caisson_root.join("worktrees/roll-a");
    let flat_2 = caisson_root.join("worktrees/roll-b");
    run_git(
        &repo_a,
        &["worktree", "add", "-b", "roll-a", flat_1.to_str().unwrap()],
    );
    run_git(
        &repo_a,
        &["worktree", "add", "-b", "roll-b", flat_2.to_str().unwrap()],
    );

    // 2. Create 1 normal 2-level Caisson worktree for Repo A and 1 for Repo B.
    let add_a = run_caisson(
        &repo_a,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat/normal", "--json"],
    );
    assert!(
        add_a.status.success(),
        "wt add repo_a failed: {}",
        String::from_utf8_lossy(&add_a.stderr)
    );
    let add_a_json: Value = serde_json::from_slice(&add_a.stdout).unwrap();
    let repo_a_id = add_a_json["repo_id"].as_str().unwrap().to_string();

    let add_b = run_caisson(
        &repo_b,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat/orphan-me", "--json"],
    );
    assert!(
        add_b.status.success(),
        "wt add repo_b failed: {}",
        String::from_utf8_lossy(&add_b.stderr)
    );
    let add_b_json: Value = serde_json::from_slice(&add_b.stdout).unwrap();
    let orphan_path = PathBuf::from(add_b_json["path"].as_str().unwrap());

    // Delete Repo B so its worktree becomes a genuine orphan whose main repo is gone.
    fs::remove_dir_all(&repo_b).unwrap();

    // 3. Plant stray non-git folders and a standalone `.git/` full clone under `worktrees/`.
    let stray_top = caisson_root.join("worktrees/random-notes/sub");
    let stray_in_bucket = caisson_root
        .join("worktrees")
        .join(&repo_a_id)
        .join("not-a-wt");
    let full_clone = caisson_root.join("worktrees/full-clone");
    fs::create_dir_all(&stray_top).unwrap();
    fs::create_dir_all(&stray_in_bucket).unwrap();
    fs::create_dir_all(full_clone.join(".git")).unwrap();

    // 4. `wt ls --all --json` MUST see exactly 4 real worktrees (2 flat + 1 normal + 1 real orphan),
    //    NOT the 12+ tracked subfolders inside flat_1/flat_2 and NOT the stray non-git folders.
    let ls_all = run_caisson(
        &repo_a,
        &caisson_root,
        &config_path,
        &["wt", "ls", "--all", "--json"],
    );
    assert!(ls_all.status.success());
    let all_entries: Vec<Value> = serde_json::from_slice(&ls_all.stdout).unwrap();
    assert_eq!(
        all_entries.len(),
        4,
        "expected exactly 4 real worktrees, got: {all_entries:#?}"
    );
    let roll_a_entry = all_entries.iter().find(|e| e["slug"] == "roll-a").unwrap();
    assert_eq!(roll_a_entry["orphaned"], false);
    assert_eq!(roll_a_entry["repo_id"], repo_a_id);
    assert!(roll_a_entry["main_repo_root"].is_string());

    let orphan_entry = all_entries
        .iter()
        .find(|e| e["slug"] == "feat-orphan-me")
        .unwrap();
    assert_eq!(orphan_entry["orphaned"], true);
    assert_eq!(orphan_entry["inspection_failed"], true);

    // 5. `wt ls --json` inside Repo A sees all 3 of Repo A's worktrees (both flat + normal).
    let ls_a = run_caisson(
        &repo_a,
        &caisson_root,
        &config_path,
        &["wt", "ls", "--json"],
    );
    assert!(ls_a.status.success());
    let a_entries: Vec<Value> = serde_json::from_slice(&ls_a.stdout).unwrap();
    assert_eq!(a_entries.len(), 3);

    // 6. Global quota (`max_worktrees_total = 4`) blocks Repo C (which has 0 worktrees of its own)
    //    and suggests `caisson wt prune ... --all --apply` matching the global reclaimable count.
    let blocked_c = run_caisson(
        &repo_c,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat/c1", "--json"],
    );
    assert!(!blocked_c.status.success());
    let blocked_json: Value = serde_json::from_slice(&blocked_c.stdout).unwrap();
    assert_eq!(
        blocked_json["quota_violation"]["rule"],
        "max_worktrees_total"
    );
    assert_eq!(blocked_json["quota_violation"]["current"], "4");
    assert_eq!(blocked_json["quota_violation"]["limit"], "4");
    let suggested = blocked_json["quota_violation"]["suggested_command"]
        .as_str()
        .unwrap();
    assert!(
        suggested.contains("--all"),
        "global quota must suggest `--all`, got: {suggested}"
    );
    assert_eq!(
        blocked_json["quota_violation"]["reclaimable_worktrees"],
        3,
        "3 clean active-repo worktrees are reclaimable (real orphan is protected by inspection_failed)"
    );

    // 7. `wt rm` on a tracked subfolder inside a flat worktree MUST fail even with `--force`.
    let rm_sub = run_caisson(
        &repo_a,
        &caisson_root,
        &config_path,
        &["wt", "rm", flat_1.join("docs").to_str().unwrap(), "--force"],
    );
    assert!(!rm_sub.status.success());
    assert!(flat_1.join("docs/README.md").is_file());

    // 8. Make both flat worktrees dirty so `wt prune --all --apply` must leave them AND all their
    //    subfolders completely untouched, while pruning only the clean normal worktree and keeping
    //    the real orphan protected until `--include-dirty --include-unpushed` is passed.
    fs::write(flat_1.join("docs/README.md"), "dirty-a\n").unwrap();
    fs::write(flat_2.join("lab/README.md"), "dirty-b\n").unwrap();

    let prune_default = run_caisson(
        &repo_c,
        &caisson_root,
        &config_path,
        &[
            "wt",
            "prune",
            "--inactive",
            "0s",
            "--all",
            "--apply",
            "--sync",
            "--json",
        ],
    );
    assert!(
        prune_default.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&prune_default.stderr)
    );
    let prune_json: Value = serde_json::from_slice(&prune_default.stdout).unwrap();
    assert_eq!(prune_json["pruned"].as_array().unwrap().len(), 1);
    assert_eq!(prune_json["pruned"][0]["slug"], "feat-normal");
    // All subfolders inside flat worktrees and all stray non-git folders MUST remain untouched!
    for sub in ["docs", "scripts", "lab", "release", "web", "chromium"] {
        assert!(flat_1.join(sub).join("README.md").is_file());
        assert!(flat_2.join(sub).join("README.md").is_file());
    }
    assert!(stray_top.is_dir());
    assert!(stray_in_bucket.is_dir());
    assert!(full_clone.join(".git").is_dir());
    assert!(orphan_path.is_dir(), "real orphan protected by default");

    // 9. Now Repo C can add a worktree cleanly (3 total < limit 4, proving subfolders don't count).
    let add_c = run_caisson(
        &repo_c,
        &caisson_root,
        &config_path,
        &["wt", "add", "feat/c1", "--json"],
    );
    assert!(
        add_c.status.success(),
        "Repo C wt add should succeed once total < 4: {}",
        String::from_utf8_lossy(&add_c.stderr)
    );

    // 10. Real orphan CAN be cleaned up explicitly via `wt rm --force` without touching stray dirs.
    let rm_orphan = run_caisson(
        &repo_c,
        &caisson_root,
        &config_path,
        &["wt", "rm", "feat-orphan-me", "--force", "--sync", "--json"],
    );
    assert!(
        rm_orphan.status.success(),
        "wt rm --force on real orphan failed: {}",
        String::from_utf8_lossy(&rm_orphan.stderr)
    );
    assert!(!orphan_path.exists());
    assert!(stray_top.is_dir());
    assert!(stray_in_bucket.is_dir());
    assert!(full_clone.join(".git").is_dir());
}
