use crate::apfs::clonefile::clone_path;
use crate::apfs::shield::inspect_shields;
use crate::apfs::statfs::{same_volume, statfs_path};
use crate::config::{CaissonConfig, RepoConfig};
use crate::error::{CaissonError, Result};
use crate::units::{format_age, parse_duration};
use crate::worktree::activity::{compute_last_activity, inactive_duration};
use crate::worktree::git::{
    add_git_worktree, discover_repo, has_dot_git_entry, inspect_worktree_git_state,
    is_linked_worktree_root, list_git_worktrees, owner_repo_root_from_worktree,
    prune_git_worktrees, read_worktree_gitdir, repo_id_for_root, sanitize_slug,
    worktree_current_branch, worktree_toplevel, GitRepoContext,
};
use crate::worktree::quotas::{evaluate_add_quotas, measure_root_usage, QuotaSnapshot};
use crate::worktree::trash::{
    allocated_dir_bytes, drain_trash, ensure_safe_trash_dir, trash_worktree, TrashDrainReport,
    TrashResult,
};
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

#[derive(Debug, Clone)]
pub struct WtAddOptions {
    pub branch: String,
    pub from_ref: Option<String>,
    pub name: Option<String>,
    pub repo_path: Option<PathBuf>,
    pub no_cow: bool,
    pub force: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CowCloneOutcome {
    pub entry: String,
    pub source: Option<String>,
    pub status: String,
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lockfile_match: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub donor_stale: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CopiedFileOutcome {
    pub entry: String,
    pub source: Option<String>,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FallbackInstallOutcome {
    pub package_manager: String,
    pub command: String,
    pub reason: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WtAddReport {
    pub repo_id: String,
    pub main_repo_root: String,
    pub branch: String,
    pub slug: String,
    pub path: String,
    pub cow_clones: Vec<CowCloneOutcome>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub copied_files: Vec<CopiedFileOutcome>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_env_files: Vec<String>,
    pub post_create_ran: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeEntry {
    pub repo_id: String,
    pub slug: String,
    pub path: String,
    pub main_repo_root: Option<String>,
    pub branch: Option<String>,
    pub last_activity_utc: Option<String>,
    pub inactive_secs: u64,
    pub inactive_human: String,
    pub dirty: bool,
    pub unpushed: bool,
    pub inspection_failed: bool,
    pub disk_bytes: u64,
    pub orphaned: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WtRmReport {
    pub slug: String,
    pub path: String,
    pub trash_path: String,
    pub rename_ms: f64,
    pub cleaned_sync: bool,
    pub pruned_repo: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WtPruneOptions {
    pub inactive: Option<String>,
    pub include_dirty: bool,
    pub include_unpushed: bool,
    pub all: bool,
    pub repo_path: Option<PathBuf>,
    pub apply: bool,
    pub sync: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PruneSkipped {
    pub slug: String,
    pub path: String,
    pub inactive_human: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct WtPruneReport {
    pub dry_run: bool,
    pub inactive_threshold: String,
    pub pruned: Vec<WorktreeEntry>,
    pub skipped_protected: Vec<PruneSkipped>,
    pub active_count: usize,
    pub reclaimed_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct GcReport {
    pub trash: TrashDrainReport,
    pub pruned_repos: Vec<String>,
    pub removed_empty_repo_dirs: usize,
}

#[derive(Debug, Clone)]
pub struct WtHydrateOptions {
    pub path: Option<PathBuf>,
    pub dry_run: bool,
    pub run_post_create: bool,
    pub fallback_install: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WtHydrateReport {
    pub repo_id: String,
    pub main_repo_root: String,
    pub worktree_path: String,
    pub branch: Option<String>,
    pub volume_mount: Option<String>,
    pub volume_shielded: bool,
    pub auto_detected: bool,
    pub dry_run: bool,
    pub cow_clones: Vec<CowCloneOutcome>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub copied_files: Vec<CopiedFileOutcome>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_env_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_install: Option<FallbackInstallOutcome>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub warm_seed_updated: bool,
    pub post_create_ran: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_create_command: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WtSeedOptions {
    pub path: Option<PathBuf>,
    pub force: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WtSeedReport {
    pub repo_id: String,
    pub source_worktree: String,
    pub seed_path: String,
    pub dry_run: bool,
    pub seeded_entries: Vec<String>,
    pub seeded_lockfiles: Vec<String>,
    pub skipped_entries: Vec<String>,
}

fn ensure_non_symlink_dir(path: &Path, label: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(CaissonError::Message(format!(
                    "refusing to use symlink or non-directory for {label}: {}",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(path)?;
            Ok(())
        }
        Err(e) => Err(CaissonError::Io(e)),
    }
}

fn ensure_caisson_root_ready(caisson_root: &Path) -> Result<()> {
    if !caisson_root.exists() {
        return Err(CaissonError::Message(format!(
            "Caisson root '{}' does not exist. Run `sudo caisson init` once to create `/Volumes/caisson`, or set `CAISSON_ROOT`.",
            caisson_root.display()
        )));
    }
    ensure_non_symlink_dir(&caisson_root.join("worktrees"), "worktrees root")?;
    let _ = ensure_safe_trash_dir(caisson_root)?;
    Ok(())
}

/// Shared containment & worktree-identity validation + atomic trashing routine used by BOTH
/// `wt rm` and `wt prune` (enforced unconditionally, even when `--force` or `--include-dirty` is set).
///
/// Safety invariants:
/// 1. Rejects symlinks at every managed component (`worktrees/`, parent, `<wt>/`, `<wt>/.git`).
/// 2. Enforces canonical containment inside `<caisson_root>/worktrees/` at depth 1 (flat worktree)
///    or depth 2 (`<repo-id>/<slug>` where `<repo-id>` itself has NO `.git` entry).
/// 3. Requires `<wt>/.git` to be a regular linked-worktree pointer file (`gitdir: ...`).
/// 4. Requires `git rev-parse --show-toplevel` to equal `<wt>`, unless `<wt>/.git`'s `gitdir:`
///    target genuinely no longer exists on disk (a verified orphaned worktree).
fn validate_and_trash_managed_worktree(
    caisson_root: &Path,
    wt_path: &Path,
    sync: bool,
) -> Result<TrashResult> {
    let worktrees_base = caisson_root.join("worktrees");
    let base_meta = fs::symlink_metadata(&worktrees_base)?;
    if base_meta.file_type().is_symlink() || !base_meta.is_dir() {
        return Err(CaissonError::Message(format!(
            "refusing to operate on symlinked worktrees root: {}",
            worktrees_base.display()
        )));
    }

    let wt_meta = fs::symlink_metadata(wt_path)?;
    if wt_meta.file_type().is_symlink() || !wt_meta.is_dir() {
        return Err(CaissonError::Message(format!(
            "refusing to remove symlink or non-directory worktree: {}",
            wt_path.display()
        )));
    }

    let parent_dir = wt_path.parent().ok_or_else(|| {
        CaissonError::Message(format!(
            "invalid managed worktree path: {}",
            wt_path.display()
        ))
    })?;
    let parent_meta = fs::symlink_metadata(parent_dir)?;
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        return Err(CaissonError::Message(format!(
            "refusing to remove worktree under symlinked directory: {}",
            parent_dir.display()
        )));
    }

    let canonical_base = fs::canonicalize(&worktrees_base)?;
    let canonical_parent = fs::canonicalize(parent_dir)?;
    let canonical_wt = fs::canonicalize(wt_path)?;

    if !canonical_wt.starts_with(&canonical_base)
        || canonical_wt.parent() != Some(canonical_parent.as_path())
    {
        return Err(CaissonError::Message(format!(
            "refusing to remove path outside Caisson worktrees root: {}",
            canonical_wt.display()
        )));
    }

    let is_depth_one = canonical_parent == canonical_base;
    let is_depth_two = canonical_parent.parent() == Some(canonical_base.as_path());
    if !is_depth_one && !is_depth_two {
        return Err(CaissonError::Message(format!(
            "refusing to remove nested path inside Caisson worktrees root: {}",
            canonical_wt.display()
        )));
    }

    // Never delete anything inside a parent directory that is itself a git repository/worktree.
    if is_depth_two && has_dot_git_entry(&canonical_parent) {
        return Err(CaissonError::Message(format!(
            "refusing to remove '{}': parent '{}' is itself a git worktree or repository",
            canonical_wt.display(),
            canonical_parent.display()
        )));
    }

    // Target must have its own regular `.git` linked-worktree pointer file (`gitdir: ...`).
    let Some(gitdir) = read_worktree_gitdir(&canonical_wt) else {
        return Err(CaissonError::Message(format!(
            "refusing to remove '{}': not a linked git worktree root (missing regular `.git` gitdir file)",
            canonical_wt.display()
        )));
    };

    // Final git toplevel check: `git rev-parse --show-toplevel` must equal `canonical_wt`.
    // Only permit a failed `rev-parse` when the linked `gitdir:` target genuinely does not exist
    // (a real orphaned worktree whose main repository was deleted).
    match worktree_toplevel(&canonical_wt) {
        Ok(toplevel) => {
            if toplevel != canonical_wt {
                return Err(CaissonError::Message(format!(
                    "refusing to remove '{}': git worktree toplevel is '{}' (not its own worktree root)",
                    canonical_wt.display(),
                    toplevel.display()
                )));
            }
        }
        Err(err) => {
            if gitdir.exists() {
                return Err(CaissonError::Message(format!(
                    "refusing to remove '{}': could not verify git worktree toplevel ({err})",
                    canonical_wt.display()
                )));
            }
        }
    }

    trash_worktree(caisson_root, &canonical_wt, sync)
}

#[derive(Debug, Clone, Copy)]
struct ScanOptions {
    include_disk_bytes: bool,
    include_git_state: bool,
    include_activity: bool,
}

/// Scan managed worktrees under `<caisson_root>/worktrees/` with full disk, git, and activity data.
/// Never follows symlinked `worktrees/`, `<repo-id>/`, or `<slug>/` directories.
pub fn scan_managed_worktrees(
    caisson_root: &Path,
    repo_filter: Option<&str>,
    now: SystemTime,
) -> Result<Vec<WorktreeEntry>> {
    scan_managed_worktrees_with_options(
        caisson_root,
        repo_filter,
        now,
        ScanOptions {
            include_disk_bytes: true,
            include_git_state: true,
            include_activity: true,
        },
    )
}

fn build_worktree_entry(
    repo_id: String,
    slug: String,
    wt_path: &Path,
    owner_root: Option<PathBuf>,
    now: SystemTime,
    opts: ScanOptions,
) -> WorktreeEntry {
    let orphaned = owner_root.as_ref().map(|r| !r.exists()).unwrap_or(true);
    let branch = worktree_current_branch(wt_path);
    let git_state = if opts.include_git_state {
        inspect_worktree_git_state(wt_path, owner_root.as_deref())
    } else {
        crate::worktree::git::WorktreeGitState::default()
    };

    let (last_activity_utc, inactive_secs, inactive_human) = if opts.include_activity {
        let last_activity = compute_last_activity(wt_path);
        let inactive = last_activity
            .map(|t| inactive_duration(t, now))
            .unwrap_or_default();
        let utc = last_activity.map(|t| DateTime::<Utc>::from(t).to_rfc3339());
        (utc, inactive.as_secs(), format_age(inactive))
    } else {
        (None, 0, "0m".to_string())
    };
    let disk_bytes = if opts.include_disk_bytes {
        allocated_dir_bytes(wt_path)
    } else {
        0
    };

    WorktreeEntry {
        repo_id,
        slug,
        path: wt_path.display().to_string(),
        main_repo_root: owner_root.map(|p| p.display().to_string()),
        branch,
        last_activity_utc,
        inactive_secs,
        inactive_human,
        dirty: git_state.dirty,
        unpushed: git_state.unpushed,
        inspection_failed: git_state.inspection_failed,
        disk_bytes,
        orphaned,
    }
}

fn scan_managed_worktrees_with_options(
    caisson_root: &Path,
    repo_filter: Option<&str>,
    now: SystemTime,
    opts: ScanOptions,
) -> Result<Vec<WorktreeEntry>> {
    let worktrees_base = caisson_root.join("worktrees");
    match fs::symlink_metadata(&worktrees_base) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
        Ok(_) => {
            return Err(CaissonError::Message(format!(
                "refusing to scan symlink or non-directory worktrees root: {}",
                worktrees_base.display()
            )));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(CaissonError::Io(e)),
    }

    let mut results = Vec::new();
    let top_dirs: Vec<(String, PathBuf)> = fs::read_dir(&worktrees_base)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            let p = e.path();
            let meta = fs::symlink_metadata(&p).ok()?;
            if !meta.file_type().is_symlink() && meta.is_dir() {
                Some((name, p))
            } else {
                None
            }
        })
        .collect();

    for (top_name, top_path) in top_dirs {
        // If a top-level entry under `worktrees/` carries `.git` of its own (e.g. a flat worktree
        // created with plain `git worktree add /Volumes/caisson/worktrees/<name>` or a full clone),
        // NEVER descend into its subdirectories. Count it once if it is a linked worktree root.
        if has_dot_git_entry(&top_path) {
            if is_linked_worktree_root(&top_path) {
                let owner_root = owner_repo_root_from_worktree(&top_path);
                let repo_id = owner_root
                    .as_deref()
                    .map(repo_id_for_root)
                    .unwrap_or_else(|| top_name.clone());
                if repo_filter.is_none_or(|rid| rid == repo_id) {
                    results.push(build_worktree_entry(
                        repo_id, top_name, &top_path, owner_root, now, opts,
                    ));
                }
            }
            continue;
        }

        // Standard 2-level `<caisson_root>/worktrees/<repo_id>/<slug>/` layout.
        if repo_filter.is_some_and(|rid| rid != top_name) {
            continue;
        }
        let Ok(slug_entries) = fs::read_dir(&top_path) else {
            continue;
        };
        for entry in slug_entries.flatten() {
            let slug = entry.file_name().to_string_lossy().into_owned();
            if slug.starts_with('.') {
                continue;
            }
            let wt_path = entry.path();
            let Ok(wt_meta) = fs::symlink_metadata(&wt_path) else {
                continue;
            };
            if wt_meta.file_type().is_symlink() || !wt_meta.is_dir() {
                continue;
            }
            // Only treat a folder as a worktree when it has its own linked-worktree `.git` file.
            if !is_linked_worktree_root(&wt_path) {
                continue;
            }
            let owner_root = owner_repo_root_from_worktree(&wt_path);
            results.push(build_worktree_entry(
                top_name.clone(),
                slug,
                &wt_path,
                owner_root,
                now,
                opts,
            ));
        }
    }

    // Most recently active first
    results.sort_by(|a, b| {
        a.inactive_secs
            .cmp(&b.inactive_secs)
            .then_with(|| a.repo_id.cmp(&b.repo_id))
            .then_with(|| a.slug.cmp(&b.slug))
    });
    Ok(results)
}

/// Create a new CoW-enabled git worktree on `<caisson_root>` with soft quota enforcement.
pub fn wt_add(config: &CaissonConfig, opts: &WtAddOptions) -> Result<WtAddReport> {
    let cwd = match opts.repo_path {
        Some(ref p) => p.clone(),
        None => std::env::current_dir()?,
    };
    let repo = discover_repo(&cwd)?;
    let caisson_root = config.resolve_root();
    ensure_caisson_root_ready(&caisson_root)?;

    let now = SystemTime::now();
    // Fast metadata-only scan: never walk `allocated_dir_bytes` or run `git status` on sibling
    // worktrees on the happy path (prevents O(N^2 * files) slowdown with large `node_modules`).
    let all_wts = scan_managed_worktrees_with_options(
        &caisson_root,
        None,
        now,
        ScanOptions {
            include_disk_bytes: false,
            include_git_state: false,
            include_activity: false,
        },
    )?;
    let repo_wts_count = all_wts.iter().filter(|w| w.repo_id == repo.repo_id).count();
    let (caisson_used_bytes, host_available_bytes) = measure_root_usage(&caisson_root)?;

    let quota_outcome = match evaluate_add_quotas(
        config,
        &QuotaSnapshot {
            repo_worktrees: repo_wts_count,
            total_worktrees: all_wts.len(),
            repo_reclaimable_worktrees: 0,
            total_reclaimable_worktrees: 0,
            caisson_used_bytes,
            host_available_bytes,
        },
        opts.force,
    ) {
        Ok(outcome) => outcome,
        Err(CaissonError::QuotaExceeded { .. }) => {
            // Only compute exact reclaimable inactive counts when a soft quota is actually hit.
            let full_wts = scan_managed_worktrees_with_options(
                &caisson_root,
                None,
                now,
                ScanOptions {
                    include_disk_bytes: false,
                    include_git_state: true,
                    include_activity: true,
                },
            )?;
            let default_inactive = config.default_inactive_duration()?;
            let is_reclaimable = |w: &&WorktreeEntry| {
                w.inactive_secs >= default_inactive.as_secs()
                    && !w.inspection_failed
                    && (!config.prune.protect_dirty || !w.dirty)
                    && (!config.prune.protect_unpushed || !w.unpushed)
            };
            let full_repo_wts_count = full_wts
                .iter()
                .filter(|w| w.repo_id == repo.repo_id)
                .count();
            let repo_reclaimable = full_wts
                .iter()
                .filter(|w| w.repo_id == repo.repo_id && is_reclaimable(w))
                .count();
            let total_reclaimable = full_wts.iter().filter(is_reclaimable).count();
            evaluate_add_quotas(
                config,
                &QuotaSnapshot {
                    repo_worktrees: full_repo_wts_count,
                    total_worktrees: full_wts.len(),
                    repo_reclaimable_worktrees: repo_reclaimable,
                    total_reclaimable_worktrees: total_reclaimable,
                    caisson_used_bytes,
                    host_available_bytes,
                },
                opts.force,
            )?
        }
        Err(e) => return Err(e),
    };

    let slug = match opts.name {
        Some(ref explicit) => sanitize_slug(explicit)?,
        None => sanitize_slug(&opts.branch)?,
    };

    let repo_wt_parent = caisson_root.join("worktrees").join(&repo.repo_id);
    if has_dot_git_entry(&repo_wt_parent) {
        return Err(CaissonError::Message(format!(
            "refusing to create worktree inside '{}' because it is itself a git worktree or repository",
            repo_wt_parent.display()
        )));
    }
    ensure_non_symlink_dir(&repo_wt_parent, "repository worktree directory")?;
    let target_path = repo_wt_parent.join(&slug);
    if target_path.exists() || fs::symlink_metadata(&target_path).is_ok() {
        return Err(CaissonError::Message(format!(
            "worktree target '{}' already exists (choose a different `--name` or remove it with `caisson wt rm {slug}`)",
            target_path.display()
        )));
    }

    // Create git worktree
    add_git_worktree(
        &repo.main_repo_root,
        &target_path,
        &opts.branch,
        opts.from_ref.as_deref(),
    )?;

    // Apply `.caisson.toml` CoW clones and optional `post_create` hook
    let repo_cfg = RepoConfig::load_from_repo(&repo.main_repo_root)?;
    let mut cow_clones = Vec::new();

    if !opts.no_cow && !repo_cfg.worktree.cow_copy.is_empty() {
        let sibling_paths: Vec<PathBuf> = all_wts
            .iter()
            .filter(|w| w.repo_id == repo.repo_id)
            .map(|w| PathBuf::from(&w.path))
            .collect();

        for entry in &repo_cfg.worktree.cow_copy {
            let outcome =
                cow_clone_entry(&caisson_root, &repo, &sibling_paths, &target_path, entry);
            cow_clones.push(outcome);
        }
    }

    // Apply opt-in `copy_files` strictly from the trusted main repo `.caisson.toml`.
    let copied_files = copy_opt_in_files(
        &repo.main_repo_root,
        &target_path,
        &repo_cfg.worktree.copy_files,
        false,
    );
    let missing_env_files = detect_missing_env_files(&repo.main_repo_root, &target_path);

    let mut post_create_ran = false;
    if let Some(ref hook) = repo_cfg.worktree.post_create {
        let trimmed = hook.trim();
        if !trimmed.is_empty() {
            let out = Command::new("/bin/sh")
                .args(["-c", trimmed])
                .current_dir(&target_path)
                .env("CAISSON_WORKTREE", &target_path)
                .env("CAISSON_REPO", &repo.main_repo_root)
                .env("CAISSON_BRANCH", &opts.branch)
                .output()?;
            if !out.status.success() {
                return Err(CaissonError::CommandFailed {
                    cmd: format!("post_create: {trimmed}"),
                    code: out.status.code(),
                    stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
                });
            }
            post_create_ran = true;
        }
    }

    Ok(WtAddReport {
        repo_id: repo.repo_id,
        main_repo_root: repo.main_repo_root.display().to_string(),
        branch: opts.branch.clone(),
        slug,
        path: target_path.display().to_string(),
        cow_clones,
        copied_files,
        missing_env_files,
        post_create_ran,
        warnings: quota_outcome.warnings,
    })
}

fn validate_relative_cow_entry(entry: &str) -> Result<PathBuf> {
    let p = Path::new(entry);
    if p.as_os_str().is_empty()
        || p.is_absolute()
        || p.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(CaissonError::Message(format!(
            "unsafe `cow_copy` path '{entry}': must be a non-empty path relative to the worktree root"
        )));
    }
    Ok(p.to_path_buf())
}

/// Verify that no existing ancestor component of `rel` under `base` is a symlink, and that
/// the resolved parent stays strictly inside `canonical(base)`.
fn ensure_no_symlink_escape(base: &Path, rel: &Path) -> Result<()> {
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(CaissonError::Message(format!(
                    "refusing to traverse symlink component '{}' inside '{}'",
                    cur.display(),
                    base.display()
                )));
            }
        }
    }
    Ok(())
}

fn cow_clone_entry(
    caisson_root: &Path,
    repo: &GitRepoContext,
    siblings: &[PathBuf],
    target_wt: &Path,
    entry: &str,
) -> CowCloneOutcome {
    let mut candidate_roots: Vec<PathBuf> = vec![
        caisson_root.join("cache").join(&repo.repo_id),
        caisson_root.join("cache").join(&repo.repo_name),
    ];
    candidate_roots.extend(siblings.iter().cloned());

    let mut cross_volume_sources = Vec::new();
    if same_volume(&repo.main_repo_root, target_wt).unwrap_or(false) {
        candidate_roots.push(repo.main_repo_root.clone());
    } else {
        cross_volume_sources.push(repo.main_repo_root.clone());
    }

    let seed_hint = caisson_root.join("cache").join(&repo.repo_name);
    cow_clone_from_candidates(
        &candidate_roots,
        &cross_volume_sources,
        &seed_hint,
        target_wt,
        entry,
        false,
    )
}

/// Per-seed advisory `flock(2)` guard so hydration (shared `LOCK_SH`) never observes a
/// lockfile-match from an old seed while cloning dependency directories from a concurrently
/// swapped new seed (`LOCK_EX`).
struct SeedLock {
    _file: fs::File,
}

impl SeedLock {
    fn acquire_for_seed_dir(seed_dir: &Path, exclusive: bool) -> Option<Self> {
        let parent = seed_dir.parent()?;
        let name = seed_dir.file_name()?.to_str()?;
        let lock_path = parent.join(format!(".{name}.seed.lock"));
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .mode(0o600)
            .open(&lock_path)
            .ok()?;
        let op = if exclusive {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        };
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
            if rc == 0 {
                return Some(Self { _file: file });
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                return None;
            }
        }
    }
}

fn is_warm_seed_donor(root: &Path) -> bool {
    root.parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(|n| n == "cache" || n == ".caisson-cache")
        .unwrap_or(false)
}
fn lockfiles_for_entry(entry: &str) -> &'static [&'static str] {
    let trimmed = entry.trim_matches('/');
    match trimmed {
        "node_modules" => &[
            "pnpm-lock.yaml",
            "package-lock.json",
            "yarn.lock",
            "bun.lock",
            "bun.lockb",
            "npm-shrinkwrap.json",
        ],
        ".venv" | "venv" => &[
            "uv.lock",
            "poetry.lock",
            "Pipfile.lock",
            "pdm.lock",
            "requirements.txt",
        ],
        _ => &[],
    }
}

/// Bounded, non-blocking, symlink-rejecting read of a regular file (max 16 MiB).
fn read_regular_file_nofollow_bounded(path: &Path) -> Option<Vec<u8>> {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    const MAX_LOCKFILE_BYTES: u64 = 16 * 1024 * 1024;
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let raw_fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return None;
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || (st.st_size as u64) > MAX_LOCKFILE_BYTES {
        return None;
    }
    let file = fs::File::from(fd);
    let mut buf = Vec::with_capacity(st.st_size.max(0) as usize);
    file.take(MAX_LOCKFILE_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if (buf.len() as u64) > MAX_LOCKFILE_BYTES {
        return None;
    }
    Some(buf)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LockfileCheck {
    lockfile_match: Option<bool>,
    donor_stale: bool,
}

fn read_nested_regular_file_nofollow_bounded(root: &Path, rel: &Path) -> Option<Vec<u8>> {
    ensure_no_symlink_escape(root, rel).ok()?;
    read_regular_file_nofollow_bounded(&root.join(rel))
}

fn npm_pkg_entry_matches(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    ["version", "integrity", "resolved"]
        .iter()
        .all(|field| a.get(*field) == b.get(*field))
}

/// Compare an npm lockfile (`package-lock.json` / `npm-shrinkwrap.json`, lockfileVersion >= 2)
/// against a donor's installed `node_modules/.package-lock.json`.
/// Returns `None` for legacy v1 lockfiles (no `"packages"` object) or malformed JSON.
fn npm_hidden_lock_matches(lock_bytes: &[u8], hidden_bytes: &[u8]) -> Option<bool> {
    let lock_json: serde_json::Value = serde_json::from_slice(lock_bytes).ok()?;
    let hidden_json: serde_json::Value = serde_json::from_slice(hidden_bytes).ok()?;
    let lock_pkgs = lock_json.get("packages")?.as_object()?;
    let hidden_pkgs = hidden_json.get("packages")?.as_object()?;

    // 1. Every required installed package in the target lockfile must be present in the hidden
    //    lockfile with matching version/integrity/resolved. Optional, peer, bundled, and workspace
    //    link entries may legitimately be absent from `.package-lock.json` on this platform.
    for (pkg_path, lock_meta) in lock_pkgs {
        if pkg_path.is_empty() || !pkg_path.starts_with("node_modules/") {
            continue;
        }
        let skippable = lock_meta.get("optional").and_then(|v| v.as_bool()) == Some(true)
            || lock_meta.get("devOptional").and_then(|v| v.as_bool()) == Some(true)
            || lock_meta.get("peer").and_then(|v| v.as_bool()) == Some(true)
            || lock_meta.get("link").and_then(|v| v.as_bool()) == Some(true)
            || lock_meta.get("inBundle").and_then(|v| v.as_bool()) == Some(true);
        if skippable {
            continue;
        }
        let Some(hidden_meta) = hidden_pkgs.get(pkg_path) else {
            return Some(false);
        };
        if !npm_pkg_entry_matches(lock_meta, hidden_meta) {
            return Some(false);
        }
    }

    // 2. Every concrete package recorded in `node_modules/.package-lock.json` must also exist in
    //    the target lockfile with matching version/integrity/resolved (catches extra stale
    //    packages and mismatched optional packages that were installed).
    for (pkg_path, hidden_meta) in hidden_pkgs {
        if pkg_path.is_empty() {
            continue;
        }
        if hidden_meta.get("link").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let Some(lock_meta) = lock_pkgs.get(pkg_path) else {
            return Some(false);
        };
        if !npm_pkg_entry_matches(lock_meta, hidden_meta) {
            return Some(false);
        }
    }

    Some(true)
}

fn npm_lock_has_packages_object(lock_bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(lock_bytes)
        .ok()
        .and_then(|v| v.get("packages").map(|p| p.is_object()))
        .unwrap_or(false)
}

/// Compare lockfile contents between `donor_root` and `target_wt` for standard dependency entries.
/// For `node_modules` managed by `pnpm` or `npm` (lockfileVersion >= 2), validates against what
/// the donor actually installed (`node_modules/.pnpm/lock.yaml` or `node_modules/.package-lock.json`)
/// so a stale donor whose checked-in lockfile happens to match does not report `lockfile_match: true`.
fn check_lockfile_match(entry: &str, donor_root: &Path, target_wt: &Path) -> LockfileCheck {
    let lockfiles = lockfiles_for_entry(entry);
    let Some(target_lock) = lockfiles.iter().find(|&&name| {
        fs::symlink_metadata(target_wt.join(name))
            .map(|m| !m.file_type().is_symlink() && m.is_file())
            .unwrap_or(false)
    }) else {
        return LockfileCheck {
            lockfile_match: None,
            donor_stale: false,
        };
    };
    let Some(target_bytes) = read_regular_file_nofollow_bounded(&target_wt.join(target_lock))
    else {
        return LockfileCheck {
            lockfile_match: None,
            donor_stale: false,
        };
    };
    let donor_checked_in = read_regular_file_nofollow_bounded(&donor_root.join(target_lock));
    let checked_in_matches = donor_checked_in.as_deref() == Some(target_bytes.as_slice());

    match (entry.trim_matches('/'), *target_lock) {
        ("node_modules", "pnpm-lock.yaml") => {
            let installed = read_nested_regular_file_nofollow_bounded(
                donor_root,
                Path::new("node_modules/.pnpm/lock.yaml"),
            );
            match installed {
                Some(installed_bytes) => {
                    if installed_bytes == target_bytes {
                        LockfileCheck {
                            lockfile_match: Some(true),
                            donor_stale: false,
                        }
                    } else {
                        let donor_self_matches =
                            donor_checked_in.as_deref() == Some(installed_bytes.as_slice());
                        LockfileCheck {
                            lockfile_match: Some(false),
                            donor_stale: donor_checked_in.is_some() && !donor_self_matches,
                        }
                    }
                }
                None => LockfileCheck {
                    lockfile_match: Some(false),
                    donor_stale: donor_checked_in.is_some(),
                },
            }
        }
        ("node_modules", "package-lock.json" | "npm-shrinkwrap.json") => {
            if !npm_lock_has_packages_object(&target_bytes) {
                return LockfileCheck {
                    lockfile_match: Some(checked_in_matches),
                    donor_stale: false,
                };
            }
            let hidden = read_nested_regular_file_nofollow_bounded(
                donor_root,
                Path::new("node_modules/.package-lock.json"),
            );
            match hidden {
                Some(hidden_bytes) => match npm_hidden_lock_matches(&target_bytes, &hidden_bytes) {
                    Some(true) => LockfileCheck {
                        lockfile_match: Some(true),
                        donor_stale: false,
                    },
                    Some(false) => {
                        let donor_self_matches = donor_checked_in
                            .as_deref()
                            .and_then(|d| npm_hidden_lock_matches(d, &hidden_bytes))
                            .unwrap_or(false);
                        LockfileCheck {
                            lockfile_match: Some(false),
                            donor_stale: donor_checked_in.is_some() && !donor_self_matches,
                        }
                    }
                    None => LockfileCheck {
                        lockfile_match: Some(false),
                        donor_stale: donor_checked_in.is_some(),
                    },
                },
                None => LockfileCheck {
                    lockfile_match: Some(false),
                    donor_stale: donor_checked_in.is_some(),
                },
            }
        }
        _ => LockfileCheck {
            lockfile_match: Some(checked_in_matches),
            donor_stale: false,
        },
    }
}

/// Zero-config dependency auto-detection when a repository has no `.caisson.toml`.
/// Strictly targets `node_modules` (relocatable); `.venv` embeds absolute shebang paths so
/// Python virtualenvs remain explicit opt-in via `.caisson.toml`.
fn auto_detect_cow_entries(wt_root: &Path) -> Vec<String> {
    let mut entries = Vec::new();
    if wt_root.join("package.json").is_file() {
        entries.push("node_modules".to_string());
    }
    entries
}

/// Push a cache donor root under `base/rel_sub/name` only if no component is a symlink.
fn push_safe_cache_candidate(
    candidates: &mut Vec<PathBuf>,
    base: &Path,
    rel_sub: &str,
    name: &str,
) {
    let rel = Path::new(rel_sub).join(name);
    if ensure_no_symlink_escape(base, &rel).is_ok() {
        let full = base.join(rel);
        if fs::symlink_metadata(&full)
            .map(|m| !m.file_type().is_symlink() && m.is_dir())
            .unwrap_or(false)
        {
            candidates.push(full);
        }
    }
}

fn cow_clone_from_candidates(
    candidate_roots: &[PathBuf],
    cross_volume_roots: &[PathBuf],
    seed_cache_base: &Path,
    target_wt: &Path,
    entry: &str,
    dry_run: bool,
) -> CowCloneOutcome {
    let rel = match validate_relative_cow_entry(entry) {
        Ok(p) => p,
        Err(e) => {
            return CowCloneOutcome {
                entry: entry.to_string(),
                source: None,
                status: "skipped".to_string(),
                detail: Some(e.to_string()),
                lockfile_match: None,
                donor_stale: None,
            };
        }
    };

    // Guard destination against intermediate symlink escapes inside the target worktree.
    if let Err(e) = ensure_no_symlink_escape(target_wt, &rel) {
        return CowCloneOutcome {
            entry: entry.to_string(),
            source: None,
            status: "skipped".to_string(),
            detail: Some(e.to_string()),
            lockfile_match: None,
            donor_stale: None,
        };
    }

    let dst = target_wt.join(&rel);
    if fs::symlink_metadata(&dst).is_ok() {
        return CowCloneOutcome {
            entry: entry.to_string(),
            source: None,
            status: "skipped".to_string(),
            detail: Some("already exists in worktree".to_string()),
            lockfile_match: None,
            donor_stale: None,
        };
    }

    // Collect valid same-volume donors in priority order, holding a shared seed lock whenever
    // evaluating/cloning from a warm-cache seed so a concurrent `RENAME_SWAP` cannot produce a
    // mismatched lockfile + dependency view.
    let mut seed_locks: Vec<SeedLock> = Vec::new();
    let valid_donors: Vec<(&PathBuf, PathBuf, LockfileCheck)> = candidate_roots
        .iter()
        .filter_map(|root| {
            if !root.is_dir() {
                return None;
            }
            if !same_volume(root, target_wt).unwrap_or(false) {
                return None;
            }
            if is_warm_seed_donor(root) {
                if let Some(lock) = SeedLock::acquire_for_seed_dir(root, false) {
                    seed_locks.push(lock);
                }
            }
            let candidate = root.join(&rel);
            if fs::symlink_metadata(&candidate).is_err() {
                return None;
            }
            // Reject intermediate symlink traversal in donor root as well.
            if let Some(rel_parent) = rel.parent() {
                if !rel_parent.as_os_str().is_empty()
                    && ensure_no_symlink_escape(root, rel_parent).is_err()
                {
                    return None;
                }
            }
            if !same_volume(&candidate, target_wt).unwrap_or(false) {
                return None;
            }
            let lf_check = check_lockfile_match(entry, root, target_wt);
            Some((root, candidate, lf_check))
        })
        .collect();

    let selected = valid_donors
        .iter()
        .find(|(_, _, chk)| chk.lockfile_match == Some(true))
        .or_else(|| valid_donors.first())
        .map(|(_, path, chk)| (path.clone(), *chk));

    let Some((donor_path, lf_check)) = selected else {
        let cross_volume_exists = cross_volume_roots
            .iter()
            .any(|root| fs::symlink_metadata(root.join(&rel)).is_ok());
        let detail = if cross_volume_exists {
            format!(
                "source exists on a different volume (cross-volume clonefile EXDEV); seed `{}` or build one worktree on this volume to enable instant CoW cloning",
                seed_cache_base.join(&rel).display()
            )
        } else {
            "no same-volume donor found in cache, sibling worktrees, or main repo".to_string()
        };
        return CowCloneOutcome {
            entry: entry.to_string(),
            source: None,
            status: "skipped".to_string(),
            detail: Some(detail),
            lockfile_match: None,
            donor_stale: None,
        };
    };

    let lockfile_match = lf_check.lockfile_match;
    let donor_stale = if lf_check.donor_stale {
        Some(true)
    } else {
        None
    };
    let stale_detail = if lf_check.donor_stale {
        Some(
            "donor node_modules does not match its lockfile (stale donor); run package install to reconcile"
                .to_string(),
        )
    } else {
        None
    };

    if dry_run {
        return CowCloneOutcome {
            entry: entry.to_string(),
            source: Some(donor_path.display().to_string()),
            status: "planned".to_string(),
            detail: stale_detail,
            lockfile_match,
            donor_stale,
        };
    }

    if let Some(parent) = dst.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return CowCloneOutcome {
                entry: entry.to_string(),
                source: Some(donor_path.display().to_string()),
                status: "failed".to_string(),
                detail: Some(e.to_string()),
                lockfile_match,
                donor_stale,
            };
        }
        // Verify canonical destination parent stays strictly inside canonical target_wt.
        let Ok(canon_wt) = fs::canonicalize(target_wt) else {
            return CowCloneOutcome {
                entry: entry.to_string(),
                source: Some(donor_path.display().to_string()),
                status: "failed".to_string(),
                detail: Some("failed to canonicalize target worktree".to_string()),
                lockfile_match,
                donor_stale,
            };
        };
        let Ok(canon_parent) = fs::canonicalize(parent) else {
            return CowCloneOutcome {
                entry: entry.to_string(),
                source: Some(donor_path.display().to_string()),
                status: "failed".to_string(),
                detail: Some("failed to canonicalize destination parent".to_string()),
                lockfile_match,
                donor_stale,
            };
        };
        if !canon_parent.starts_with(&canon_wt) {
            return CowCloneOutcome {
                entry: entry.to_string(),
                source: Some(donor_path.display().to_string()),
                status: "skipped".to_string(),
                detail: Some("destination parent escapes worktree root".to_string()),
                lockfile_match,
                donor_stale,
            };
        }
    }

    match clone_path(&donor_path, &dst) {
        Ok(()) => CowCloneOutcome {
            entry: entry.to_string(),
            source: Some(donor_path.display().to_string()),
            status: "cloned".to_string(),
            detail: stale_detail,
            lockfile_match,
            donor_stale,
        },
        Err(e) => CowCloneOutcome {
            entry: entry.to_string(),
            source: Some(donor_path.display().to_string()),
            status: "failed".to_string(),
            detail: Some(e.to_string()),
            lockfile_match,
            donor_stale,
        },
    }
}

/// Hydrate an existing git worktree (created by T3 Code, an IDE, or `git worktree add`)
/// using `.caisson.toml` `cow_copy` entries (or zero-config `node_modules` / `.venv` detection
/// when `.caisson.toml` is absent) via same-volume APFS `clonefile(2)` and optional `post_create`.
pub fn wt_hydrate(config: &CaissonConfig, opts: &WtHydrateOptions) -> Result<WtHydrateReport> {
    let start_dir = match opts.path {
        Some(ref p) => p.clone(),
        None => std::env::current_dir()?,
    };
    let repo = discover_repo(&start_dir)?;
    let target_wt = worktree_toplevel(&start_dir)?;
    let branch = worktree_current_branch(&target_wt);

    // Prefer `.caisson.toml` from the target worktree for `cow_copy` paths (validated relative,
    // symlink-safe), falling back to main repo root, or zero-config `node_modules` auto-detection.
    // Security: `post_create` is NEVER executed automatically from a branch; it only runs when
    // `--run-post-create` is explicitly requested and is read strictly from `main_repo_root`.
    let main_repo_cfg = RepoConfig::load_from_repo(&repo.main_repo_root)?;
    let (cow_cfg, has_explicit_cfg) = if target_wt.join(".caisson.toml").is_file() {
        (RepoConfig::load_from_repo(&target_wt)?, true)
    } else if repo.main_repo_root.join(".caisson.toml").is_file() {
        (main_repo_cfg.clone(), true)
    } else {
        (RepoConfig::default(), false)
    };

    let (cow_entries, auto_detected) = if has_explicit_cfg {
        (cow_cfg.worktree.cow_copy.clone(), false)
    } else {
        let detected = auto_detect_cow_entries(&target_wt);
        let is_auto = !detected.is_empty();
        (detected, is_auto)
    };

    let volume_mount = statfs_path(&target_wt).ok().map(|st| st.mount_point);
    let volume_shielded = volume_mount
        .as_deref()
        .map(|mp| mp != "/" && inspect_shields(Path::new(mp)).all_healthy)
        .unwrap_or(false);
    let caisson_root = config.resolve_root();

    // Build same-volume donor search order (rejecting symlinked cache ancestors):
    // 1. `<volume_mount>/.caisson-cache/<repo_id>` and `<repo_name>`
    // 2. `<caisson_root>/cache/<repo_id>` and `<repo_name>` (when on same volume)
    // 3. Other git worktrees of this repo on the same volume, ordered by newest activity first.
    let mut candidate_roots: Vec<PathBuf> = Vec::new();
    let mut cross_volume_roots: Vec<PathBuf> = Vec::new();

    if let Some(ref mp) = volume_mount {
        if mp != "/" {
            let mp_path = Path::new(mp);
            push_safe_cache_candidate(
                &mut candidate_roots,
                mp_path,
                ".caisson-cache",
                &repo.repo_id,
            );
            push_safe_cache_candidate(
                &mut candidate_roots,
                mp_path,
                ".caisson-cache",
                &repo.repo_name,
            );
        }
    }
    if caisson_root.exists() && same_volume(&caisson_root, &target_wt).unwrap_or(false) {
        push_safe_cache_candidate(&mut candidate_roots, &caisson_root, "cache", &repo.repo_id);
        push_safe_cache_candidate(
            &mut candidate_roots,
            &caisson_root,
            "cache",
            &repo.repo_name,
        );
    }

    let git_worktrees = list_git_worktrees(&repo.main_repo_root).unwrap_or_default();
    let mut same_vol_peers: Vec<(Option<SystemTime>, PathBuf)> = Vec::new();
    for wt in git_worktrees {
        if wt.bare || wt.prunable || !wt.path.is_dir() {
            continue;
        }
        let canon = fs::canonicalize(&wt.path).unwrap_or(wt.path);
        if canon == target_wt {
            continue;
        }
        if same_volume(&canon, &target_wt).unwrap_or(false) {
            let activity = compute_last_activity(&canon);
            same_vol_peers.push((activity, canon));
        } else {
            cross_volume_roots.push(canon);
        }
    }
    // Newest activity first, tie-break deterministically by path.
    same_vol_peers.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for (_, peer_path) in same_vol_peers {
        if !candidate_roots.contains(&peer_path) {
            candidate_roots.push(peer_path);
        }
    }

    let seed_cache_base = match volume_mount.as_deref() {
        Some(mp) if mp != "/" => PathBuf::from(mp)
            .join(".caisson-cache")
            .join(&repo.repo_name),
        _ => caisson_root.join("cache").join(&repo.repo_name),
    };

    let mut cow_clones = Vec::new();
    for entry in &cow_entries {
        cow_clones.push(cow_clone_from_candidates(
            &candidate_roots,
            &cross_volume_roots,
            &seed_cache_base,
            &target_wt,
            entry,
            opts.dry_run,
        ));
    }

    // Optional `--fallback-install`: runs BEFORE `copy_files` so `.env*` secrets are never
    // present in the worktree during package-manager execution. Enforces offline + `--ignore-scripts`.
    let fallback_install = if opts.fallback_install {
        maybe_run_fallback_install(&target_wt, &cow_clones, opts.dry_run)?
    } else {
        None
    };

    // Note: automatic warm-seed publication after `--fallback-install` is intentionally disabled
    // so only explicit user-invoked `caisson wt seed` promotes verified, clean worktrees into the
    // shared warm cache.
    let warm_seed_updated = false;

    // Apply opt-in `copy_files` strictly from the trusted main repo `.caisson.toml` via pinned
    // directory descriptors (`openat`/`mkdirat`/`linkat`), preserving restrictive permissions.
    let copied_files = copy_opt_in_files(
        &repo.main_repo_root,
        &target_wt,
        &main_repo_cfg.worktree.copy_files,
        opts.dry_run,
    );
    let missing_env_files = detect_missing_env_files(&repo.main_repo_root, &target_wt);

    let mut post_create_ran = false;
    let mut post_create_command = None;
    if opts.run_post_create {
        if let Some(ref hook) = main_repo_cfg.worktree.post_create {
            let trimmed = hook.trim();
            if !trimmed.is_empty() {
                post_create_command = Some(trimmed.to_string());
                if !opts.dry_run {
                    let out = Command::new("/bin/sh")
                        .args(["-c", trimmed])
                        .current_dir(&target_wt)
                        .env("CAISSON_WORKTREE", &target_wt)
                        .env("CAISSON_REPO", &repo.main_repo_root)
                        .env("CAISSON_BRANCH", branch.as_deref().unwrap_or(""))
                        .output()?;
                    if !out.status.success() {
                        return Err(CaissonError::CommandFailed {
                            cmd: format!("post_create: {trimmed}"),
                            code: out.status.code(),
                            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
                        });
                    }
                    post_create_ran = true;
                }
            }
        }
    }

    Ok(WtHydrateReport {
        repo_id: repo.repo_id,
        main_repo_root: repo.main_repo_root.display().to_string(),
        worktree_path: target_wt.display().to_string(),
        branch,
        volume_mount,
        volume_shielded,
        auto_detected,
        dry_run: opts.dry_run,
        cow_clones,
        copied_files,
        missing_env_files,
        fallback_install,
        warm_seed_updated,
        post_create_ran,
        post_create_command,
    })
}

/// Snapshot a hydrated worktree's dependency directories (`cow_copy` from trusted main repo
/// `.caisson.toml` or auto-detected `node_modules`) and matching lockfiles into the same-volume
/// Caisson warm cache via APFS `clonefile(2)` and atomic `RENAME_SWAP`.
pub fn wt_seed(config: &CaissonConfig, opts: &WtSeedOptions) -> Result<WtSeedReport> {
    let start_dir = match opts.path {
        Some(ref p) => p.clone(),
        None => std::env::current_dir()?,
    };
    let repo = discover_repo(&start_dir)?;
    let target_wt = worktree_toplevel(&start_dir)?;
    let caisson_root = config.resolve_root();

    // Refuse seeding from a dirty worktree unless `--force` is explicitly passed so untrusted or
    // half-edited dependencies are not accidentally promoted to the shared warm cache.
    if !opts.force {
        let state = inspect_worktree_git_state(&target_wt, Some(&repo.main_repo_root));
        if state.dirty || state.inspection_failed {
            return Err(CaissonError::Message(format!(
                "refusing to seed warm cache from dirty or unverified worktree '{}'; commit/clean changes first or pass `--force`",
                target_wt.display()
            )));
        }
    }

    // Security: read `cow_copy` strictly from trusted `main_repo_root` (never branch `.caisson.toml`).
    let main_repo_cfg = RepoConfig::load_from_repo(&repo.main_repo_root)?;
    let cow_entries = if repo.main_repo_root.join(".caisson.toml").is_file() {
        main_repo_cfg.worktree.cow_copy
    } else {
        auto_detect_cow_entries(&target_wt)
    };

    let seed_parent = resolve_same_volume_seed_parent(&caisson_root, &target_wt)?;
    let seed_path = seed_parent.join(&repo.repo_id);

    if cow_entries.is_empty() {
        return Ok(WtSeedReport {
            repo_id: repo.repo_id,
            source_worktree: target_wt.display().to_string(),
            seed_path: seed_path.display().to_string(),
            dry_run: opts.dry_run,
            seeded_entries: Vec::new(),
            seeded_lockfiles: Vec::new(),
            skipped_entries: Vec::new(),
        });
    }

    // Refuse publishing a stale `node_modules` into the shared warm cache unless `--force` is set.
    if !opts.force {
        for entry in &cow_entries {
            if entry.trim_matches('/') == "node_modules" && target_wt.join("node_modules").is_dir()
            {
                let chk = check_lockfile_match(entry, &target_wt, &target_wt);
                if chk.donor_stale {
                    return Err(CaissonError::Message(format!(
                        "refusing to seed warm cache from stale `node_modules` in '{}' (installed lockfile snapshot does not match checked-in lockfile); run package install first or pass `--force`",
                        target_wt.display()
                    )));
                }
            }
        }
    }

    seed_worktree_into_cache(
        &caisson_root,
        &seed_parent,
        &target_wt,
        &repo.repo_id,
        &cow_entries,
        opts.dry_run,
    )
}

fn resolve_same_volume_seed_parent(caisson_root: &Path, target_wt: &Path) -> Result<PathBuf> {
    let st = statfs_path(target_wt)?;
    // If `caisson_root` targets `/Volumes/*` (real macOS deployment), reject startup-volume
    // worktrees BEFORE checking `same_volume` so a stale `/Volumes/caisson` directory on `/`
    // can never bypass the startup-volume guard.
    if caisson_root.starts_with("/Volumes")
        && crate::cache::is_startup_volume_mount(&st.mount_point)
    {
        return Err(CaissonError::Message(format!(
            "worktree '{}' is on the startup volume `{}`; cross-volume clonefile(2) into '{}' is unsupported (EXDEV). Run `caisson wt seed` inside a worktree on a Caisson volume.",
            target_wt.display(),
            st.mount_point,
            caisson_root.display()
        )));
    }
    if caisson_root.exists() && same_volume(caisson_root, target_wt).unwrap_or(false) {
        return Ok(caisson_root.join("cache"));
    }
    if crate::cache::is_startup_volume_mount(&st.mount_point) {
        return Err(CaissonError::Message(format!(
            "worktree '{}' is on the startup volume `{}`; cross-volume clonefile(2) into '{}' is unsupported (EXDEV). Run `caisson wt seed` inside a worktree on a Caisson volume.",
            target_wt.display(),
            st.mount_point,
            caisson_root.display()
        )));
    }
    let mp = PathBuf::from(&st.mount_point);
    // Require a verified `.caisson-volume.json` marker before writing `.caisson-cache` to any
    // non-default mounted volume.
    let marker = crate::registry::VolumeMarker::read_from(&mp).map_err(|_| {
        CaissonError::Message(format!(
            "mount '{}' is not a verified Caisson volume (missing `.caisson-volume.json`); refusing to write `.caisson-cache`",
            mp.display()
        ))
    })?;
    if marker.managed_by != "caisson" {
        return Err(CaissonError::Message(format!(
            "mount '{}' has foreign ownership marker '{}'; refusing to write `.caisson-cache`",
            mp.display(),
            marker.managed_by
        )));
    }
    Ok(mp.join(".caisson-cache"))
}

fn seed_worktree_into_cache(
    caisson_root: &Path,
    seed_parent: &Path,
    target_wt: &Path,
    repo_id: &str,
    cow_entries: &[String],
    dry_run: bool,
) -> Result<WtSeedReport> {
    let seed_dir = seed_parent.join(repo_id);
    let mut present_entries: Vec<(String, PathBuf)> = Vec::new();
    let mut skipped_entries = Vec::new();
    let mut lockfiles_to_clone: Vec<String> = Vec::new();

    for entry in cow_entries {
        let Ok(rel) = validate_relative_cow_entry(entry) else {
            skipped_entries.push(entry.clone());
            continue;
        };
        if ensure_no_symlink_escape(target_wt, &rel).is_err() {
            skipped_entries.push(entry.clone());
            continue;
        }
        let src = target_wt.join(&rel);
        // Only publish dependency directories (never arbitrary regular files or symlinks).
        if fs::symlink_metadata(&src)
            .map(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
            .unwrap_or(false)
        {
            if !same_volume(&src, target_wt).unwrap_or(false) {
                skipped_entries.push(entry.clone());
                continue;
            }
            present_entries.push((entry.clone(), rel));
            for lf in lockfiles_for_entry(entry) {
                let lf_path = target_wt.join(lf);
                if fs::symlink_metadata(&lf_path)
                    .map(|m| !m.file_type().is_symlink() && m.is_file())
                    .unwrap_or(false)
                    && !lockfiles_to_clone.iter().any(|x| x == lf)
                {
                    lockfiles_to_clone.push((*lf).to_string());
                }
            }
        } else {
            skipped_entries.push(entry.clone());
        }
    }

    if present_entries.is_empty() || dry_run {
        return Ok(WtSeedReport {
            repo_id: repo_id.to_string(),
            source_worktree: target_wt.display().to_string(),
            seed_path: seed_dir.display().to_string(),
            dry_run,
            seeded_entries: present_entries.into_iter().map(|(e, _)| e).collect(),
            seeded_lockfiles: lockfiles_to_clone,
            skipped_entries,
        });
    }

    ensure_non_symlink_dir(seed_parent, "warm seed cache root")?;
    if !same_volume(seed_parent, target_wt).unwrap_or(false) {
        return Err(CaissonError::Message(format!(
            "cannot seed across volumes ('{}' -> '{}')",
            target_wt.display(),
            seed_parent.display()
        )));
    }

    let tmp_dir = seed_parent.join(format!(".seed-tmp-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&tmp_dir)?;

    let stage_result: Result<(Vec<String>, Vec<String>)> = (|| {
        let mut seeded = Vec::new();
        for (entry, rel) in &present_entries {
            let src = target_wt.join(rel);
            let dst = tmp_dir.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            clone_path(&src, &dst)?;
            seeded.push(entry.clone());
        }
        let mut cloned_locks = Vec::new();
        for lf in &lockfiles_to_clone {
            let src = target_wt.join(lf);
            let dst = tmp_dir.join(lf);
            // Fail staging if an expected lockfile cannot be cloned so we never publish a
            // lockfile-less or inconsistent warm seed.
            clone_path(&src, &dst)?;
            cloned_locks.push(lf.clone());
        }
        Ok((seeded, cloned_locks))
    })();

    let (seeded_entries, seeded_lockfiles) = match stage_result {
        Ok(res) => res,
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(e);
        }
    };

    // Acquire exclusive per-seed lock across atomic publication and retirement so concurrent
    // hydrators (holding `LOCK_SH`) always observe a consistent lockfile + dependency pair.
    let _seed_lock = SeedLock::acquire_for_seed_dir(&seed_dir, true);

    // Publish atomically: when a previous warm seed exists, use APFS `renamex_np(RENAME_SWAP)` so
    // there is never a window with a missing seed, then retire the old tree (now at `tmp_dir`).
    if let Ok(meta) = fs::symlink_metadata(&seed_dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(CaissonError::Message(format!(
                "refusing to replace symlink or non-directory warm seed '{}'",
                seed_dir.display()
            )));
        }
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_tmp = CString::new(tmp_dir.as_os_str().as_bytes())
            .map_err(|_| CaissonError::Message("invalid temporary seed path".to_string()))?;
        let c_seed = CString::new(seed_dir.as_os_str().as_bytes())
            .map_err(|_| CaissonError::Message("invalid seed path".to_string()))?;
        let rc = unsafe { libc::renamex_np(c_tmp.as_ptr(), c_seed.as_ptr(), libc::RENAME_SWAP) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(CaissonError::Io(err));
        }
        // `tmp_dir` now holds the retired previous seed; trash or remove asynchronously.
        if caisson_root.exists() && same_volume(caisson_root, &tmp_dir).unwrap_or(false) {
            let _ = trash_worktree(caisson_root, &tmp_dir, false);
        } else {
            let _ = fs::remove_dir_all(&tmp_dir);
        }
    } else if let Err(e) = fs::rename(&tmp_dir, &seed_dir) {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(CaissonError::Io(e));
    }

    Ok(WtSeedReport {
        repo_id: repo_id.to_string(),
        source_worktree: target_wt.display().to_string(),
        seed_path: seed_dir.display().to_string(),
        dry_run: false,
        seeded_entries,
        seeded_lockfiles,
        skipped_entries,
    })
}

/// Open a directory strictly without following symlinks on its final component.
fn open_dir_nofollow_fd(path: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in path"))?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// Walk a relative directory chain from a pinned directory `OwnedFd` without following symlinks.
/// When `create` is true, creates missing intermediate directories via `mkdirat`.
fn walk_dir_components_at(
    root_fd: &std::os::fd::OwnedFd,
    comps: &[&std::ffi::OsStr],
    create: bool,
) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let dup_fd = unsafe { libc::fcntl(root_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut cur = unsafe { OwnedFd::from_raw_fd(dup_fd) };

    for comp in comps {
        let c_name = CString::new(comp.as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in path component")
        })?;
        if create {
            let rc = unsafe { libc::mkdirat(cur.as_raw_fd(), c_name.as_ptr(), 0o755) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(err);
                }
            }
        }
        let next = unsafe {
            libc::openat(
                cur.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next < 0 {
            return Err(std::io::Error::last_os_error());
        }
        cur = unsafe { OwnedFd::from_raw_fd(next) };
    }
    Ok(cur)
}

/// Read a regular file relative to a pinned directory `OwnedFd` (`O_NOFOLLOW | O_NONBLOCK`, <= 16 MiB)
/// and return both its bytes and its POSIX mode bits.
fn read_regular_file_at_bounded(
    dir_fd: &std::os::fd::OwnedFd,
    leaf: &std::ffi::OsStr,
) -> std::io::Result<(Vec<u8>, u32)> {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    const MAX_COPY_BYTES: u64 = 16 * 1024 * 1024;
    let c_name = CString::new(leaf.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in filename"))?;
    let raw_fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "source is not a regular file",
        ));
    }
    if (st.st_size as u64) > MAX_COPY_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "source exceeds 16 MiB safety limit",
        ));
    }
    let file = fs::File::from(fd);
    let mut buf = Vec::with_capacity(st.st_size.max(0) as usize);
    file.take(MAX_COPY_BYTES + 1).read_to_end(&mut buf)?;
    if (buf.len() as u64) > MAX_COPY_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "source exceeds 16 MiB safety limit",
        ));
    }
    Ok((buf, (st.st_mode as u32) & 0o777))
}

/// Atomically publish `bytes` into `parent_fd / leaf` without overwriting any existing entry
/// (via exclusive temp file + `fchmod` + `linkat` + `unlinkat`).
fn atomic_create_file_at(
    parent_fd: &std::os::fd::OwnedFd,
    leaf: &std::ffi::OsStr,
    bytes: &[u8],
    mode: u32,
) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let tmp_name = format!(".caisson-copy-tmp-{}", uuid::Uuid::new_v4());
    let c_tmp = CString::new(tmp_name.as_bytes()).unwrap();
    let c_leaf = CString::new(leaf.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in filename"))?;

    let raw_fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600u32,
        )
    };
    if raw_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let mut file = fs::File::from(owned);

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        if unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    })();
    drop(file);

    if let Err(e) = write_res {
        unsafe {
            libc::unlinkat(parent_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
        return Err(e);
    }

    let link_rc = unsafe {
        libc::linkat(
            parent_fd.as_raw_fd(),
            c_tmp.as_ptr(),
            parent_fd.as_raw_fd(),
            c_leaf.as_ptr(),
            0,
        )
    };
    let link_err = if link_rc != 0 {
        Some(std::io::Error::last_os_error())
    } else {
        None
    };
    unsafe {
        libc::unlinkat(parent_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
    }
    if let Some(e) = link_err {
        return Err(e);
    }
    Ok(())
}

/// Copy opt-in relative regular files (e.g. `.env.local`) from the trusted `main_repo_root`
/// into `target_wt` if not already present, walking strictly from pinned directory descriptors.
fn copy_opt_in_files(
    main_repo_root: &Path,
    target_wt: &Path,
    entries: &[String],
    dry_run: bool,
) -> Vec<CopiedFileOutcome> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    let mut results = Vec::new();
    let Ok(main_fd) = open_dir_nofollow_fd(main_repo_root) else {
        return results;
    };
    let Ok(wt_fd) = open_dir_nofollow_fd(target_wt) else {
        return results;
    };

    for entry in entries {
        let rel = match validate_relative_cow_entry(entry) {
            Ok(p) => p,
            Err(e) => {
                results.push(CopiedFileOutcome {
                    entry: entry.clone(),
                    source: None,
                    status: "skipped".to_string(),
                    detail: Some(e.to_string()),
                });
                continue;
            }
        };
        let comps: Vec<&std::ffi::OsStr> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s),
                _ => None,
            })
            .collect();
        let Some((leaf, parent_comps)) = comps.split_last() else {
            continue;
        };

        let src_display = main_repo_root.join(&rel).display().to_string();
        let src_parent_fd = match walk_dir_components_at(&main_fd, parent_comps, false) {
            Ok(fd) => fd,
            Err(_) => {
                results.push(CopiedFileOutcome {
                    entry: entry.clone(),
                    source: None,
                    status: "skipped".to_string(),
                    detail: Some(
                        "source parent directory not found or symlinked in main repo".to_string(),
                    ),
                });
                continue;
            }
        };

        let (bytes, src_mode) = match read_regular_file_at_bounded(&src_parent_fd, leaf) {
            Ok(pair) => pair,
            Err(e) => {
                results.push(CopiedFileOutcome {
                    entry: entry.clone(),
                    source: None,
                    status: "skipped".to_string(),
                    detail: Some(format!("source unavailable in main repo: {e}")),
                });
                continue;
            }
        };

        // Check destination existence through pinned descriptors if parent already exists.
        if let Ok(existing_dst_parent) = walk_dir_components_at(&wt_fd, parent_comps, false) {
            if let Ok(c_leaf) = CString::new(leaf.as_bytes()) {
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                let rc = unsafe {
                    libc::fstatat(
                        existing_dst_parent.as_raw_fd(),
                        c_leaf.as_ptr(),
                        &mut st,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                };
                if rc == 0 {
                    results.push(CopiedFileOutcome {
                        entry: entry.clone(),
                        source: Some(src_display),
                        status: "skipped".to_string(),
                        detail: Some("destination already exists".to_string()),
                    });
                    continue;
                }
            }
        }

        if dry_run {
            results.push(CopiedFileOutcome {
                entry: entry.clone(),
                source: Some(src_display),
                status: "planned".to_string(),
                detail: None,
            });
            continue;
        }

        let dst_parent_fd = match walk_dir_components_at(&wt_fd, parent_comps, true) {
            Ok(fd) => fd,
            Err(e) => {
                results.push(CopiedFileOutcome {
                    entry: entry.clone(),
                    source: Some(src_display),
                    status: "skipped".to_string(),
                    detail: Some(format!("unsafe or inaccessible destination parent: {e}")),
                });
                continue;
            }
        };

        let is_env = leaf
            .to_str()
            .map(|n| n.starts_with(".env"))
            .unwrap_or(false);
        // Never widen permissions beyond source; clamp `.env*` to owner-only read/write.
        let target_mode = if is_env {
            let clamped = src_mode & 0o600;
            if clamped == 0 {
                0o600
            } else {
                clamped
            }
        } else {
            src_mode & 0o777
        };

        match atomic_create_file_at(&dst_parent_fd, leaf, &bytes, target_mode) {
            Ok(()) => results.push(CopiedFileOutcome {
                entry: entry.clone(),
                source: Some(src_display),
                status: "copied".to_string(),
                detail: None,
            }),
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => results.push(CopiedFileOutcome {
                entry: entry.clone(),
                source: Some(src_display),
                status: "skipped".to_string(),
                detail: Some("destination already exists".to_string()),
            }),
            Err(e) => results.push(CopiedFileOutcome {
                entry: entry.clone(),
                source: Some(src_display),
                status: "failed".to_string(),
                detail: Some(e.to_string()),
            }),
        }
    }

    results
}

/// Detect top-level `.env*` regular files present in `main_repo_root` that are absent (or
/// non-regular / dangling symlink) in `target_wt` (excluding public template files).
fn detect_missing_env_files(main_repo_root: &Path, target_wt: &Path) -> Vec<String> {
    let mut missing = Vec::new();
    let Ok(rd) = fs::read_dir(main_repo_root) else {
        return missing;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(".env") {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            ".env.example" | ".env.sample" | ".env.template" | ".env.dist" | ".env.defaults"
        ) || lower.ends_with(".example")
            || lower.ends_with(".sample")
            || lower.ends_with(".template")
        {
            continue;
        }
        let src = entry.path();
        let Ok(meta) = fs::symlink_metadata(&src) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let dst_is_usable_file = fs::metadata(target_wt.join(&name))
            .map(|m| m.is_file())
            .unwrap_or(false);
        if !dst_is_usable_file {
            missing.push(name);
        }
    }
    missing.sort();
    missing
}

/// Detect the Node/JS package manager from lockfiles in `target_wt` and run a strict
/// offline + `--ignore-scripts` fallback install directly (without `/bin/sh`) when `node_modules`
/// had no donor or a lockfile diff.
fn maybe_run_fallback_install(
    target_wt: &Path,
    cow_clones: &[CowCloneOutcome],
    dry_run: bool,
) -> Result<Option<FallbackInstallOutcome>> {
    if !target_wt.join("package.json").is_file() {
        return Ok(None);
    }
    let nm_outcome = cow_clones
        .iter()
        .find(|c| c.entry.trim_matches('/') == "node_modules");

    let reason = if let Some(nm) = nm_outcome {
        if matches!(nm.status.as_str(), "cloned" | "planned") && nm.lockfile_match == Some(false) {
            "lockfile-mismatch"
        } else if nm.status == "skipped" && !target_wt.join("node_modules").exists() {
            "no-donor"
        } else if nm.status == "failed" {
            "clone-failed"
        } else {
            return Ok(None);
        }
    } else if !target_wt.join("node_modules").exists() {
        "missing-node-modules"
    } else {
        return Ok(None);
    };

    let (pm, args): (&str, &[&str]) = if target_wt.join("pnpm-lock.yaml").is_file() {
        (
            "pnpm",
            &[
                "install",
                "--frozen-lockfile",
                "--offline",
                "--ignore-scripts",
            ],
        )
    } else if target_wt.join("bun.lock").is_file() || target_wt.join("bun.lockb").is_file() {
        ("bun", &["install", "--frozen-lockfile", "--ignore-scripts"])
    } else if target_wt.join("yarn.lock").is_file() {
        (
            "yarn",
            &[
                "install",
                "--frozen-lockfile",
                "--offline",
                "--ignore-scripts",
            ],
        )
    } else if target_wt.join("package-lock.json").is_file() {
        ("npm", &["ci", "--offline", "--ignore-scripts"])
    } else {
        return Ok(Some(FallbackInstallOutcome {
            package_manager: "unknown".to_string(),
            command: String::new(),
            reason: reason.to_string(),
            status: "skipped".to_string(),
            detail: Some("no recognized lockfile found in target worktree".to_string()),
        }));
    };

    let cmd_display = if pm == "pnpm" {
        format!("CI=true {pm} {}", args.join(" "))
    } else {
        format!("{pm} {}", args.join(" "))
    };
    if dry_run {
        return Ok(Some(FallbackInstallOutcome {
            package_manager: pm.to_string(),
            command: cmd_display,
            reason: reason.to_string(),
            status: "planned".to_string(),
            detail: None,
        }));
    }

    let nm_path = target_wt.join("node_modules");
    let had_nm_before = nm_path.exists();
    let mut cmd = Command::new(pm);
    cmd.args(args).current_dir(target_wt);
    if pm == "pnpm" {
        // Prevent `ERR_PNPM_ABORTED_REMOVE_MODULES_DIR_NO_TTY` in non-interactive shells/agents.
        cmd.env("CI", "true");
    }
    let out = cmd.output();
    match out {
        Ok(o) if o.status.success() => Ok(Some(FallbackInstallOutcome {
            package_manager: pm.to_string(),
            command: cmd_display,
            reason: reason.to_string(),
            status: "installed".to_string(),
            detail: None,
        })),
        Ok(o) => {
            // If install failed on a fresh worktree and left a partial `node_modules`, remove it
            // so a subsequent retry does not treat the partial directory as hydrated.
            if !had_nm_before && nm_path.is_dir() {
                let _ = fs::remove_dir_all(&nm_path);
            }
            Err(CaissonError::CommandFailed {
                cmd: cmd_display,
                code: o.status.code(),
                stderr: String::from_utf8_lossy(&o.stderr).trim().to_string(),
            })
        }
        Err(e) => Err(CaissonError::Message(format!(
            "fallback install failed to spawn `{pm}`: {e}"
        ))),
    }
}

/// List Caisson worktrees (for the current repo by default, or across all repos with `--all`).
/// Never silently expands to all repositories when repo discovery fails unless `--all` is given.
pub fn wt_ls(
    config: &CaissonConfig,
    repo_path: Option<&Path>,
    all: bool,
) -> Result<Vec<WorktreeEntry>> {
    let caisson_root = config.resolve_root();
    if !caisson_root.exists() {
        return Ok(Vec::new());
    }

    let repo_filter = if all {
        None
    } else {
        let cwd = match repo_path {
            Some(p) => p.to_path_buf(),
            None => std::env::current_dir()?,
        };
        let repo = discover_repo(&cwd).map_err(|_| {
            CaissonError::Message(format!(
                "'{}' is not inside a git repository; pass `--repo <path>` or `--all` to list worktrees across all repositories",
                cwd.display()
            ))
        })?;
        Some(repo.repo_id)
    };

    scan_managed_worktrees(&caisson_root, repo_filter.as_deref(), SystemTime::now())
}

/// Resolve a managed worktree entry by slug, branch name, or path.
/// When `full_metadata` is true (e.g. `--json`), populates live git state, activity, and disk usage
/// for the single matched worktree without scanning siblings.
pub fn wt_path(
    config: &CaissonConfig,
    target: &str,
    repo_path: Option<&Path>,
    full_metadata: bool,
) -> Result<WorktreeEntry> {
    let caisson_root = config.resolve_root();
    if !caisson_root.exists() {
        return Err(CaissonError::Message(format!(
            "Caisson root '{}' does not exist",
            caisson_root.display()
        )));
    }
    let cwd = match repo_path {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let current_repo = discover_repo(&cwd).ok();
    let now = SystemTime::now();
    let all_wts = scan_managed_worktrees_with_options(
        &caisson_root,
        None,
        now,
        ScanOptions {
            include_disk_bytes: false,
            include_git_state: false,
            include_activity: false,
        },
    )?;
    let mut matched = resolve_worktree_target(target, &all_wts, current_repo.as_ref())?;
    if full_metadata {
        let wt_path = Path::new(&matched.path);
        let owner_root = matched.main_repo_root.as_deref().map(Path::new);
        let git_state = inspect_worktree_git_state(wt_path, owner_root);
        let last_activity = compute_last_activity(wt_path);
        let inactive = last_activity
            .map(|t| inactive_duration(t, now))
            .unwrap_or_default();
        matched.dirty = git_state.dirty;
        matched.unpushed = git_state.unpushed;
        matched.inspection_failed = git_state.inspection_failed;
        matched.last_activity_utc = last_activity.map(|t| DateTime::<Utc>::from(t).to_rfc3339());
        matched.inactive_secs = inactive.as_secs();
        matched.inactive_human = format_age(inactive);
        matched.disk_bytes = allocated_dir_bytes(wt_path);
    }
    Ok(matched)
}

/// Remove a worktree via instant `<1 ms` atomic rename to `.trash/<uuid>` + `git worktree prune`.
/// Re-checks live git status immediately before trashing to avoid TOCTOU races.
pub fn wt_rm(
    config: &CaissonConfig,
    target: &str,
    repo_path: Option<&Path>,
    force: bool,
    sync: bool,
) -> Result<WtRmReport> {
    let caisson_root = config.resolve_root();
    ensure_caisson_root_ready(&caisson_root)?;

    let cwd = match repo_path {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let current_repo = discover_repo(&cwd).ok();
    let all_wts = scan_managed_worktrees_with_options(
        &caisson_root,
        None,
        SystemTime::now(),
        ScanOptions {
            include_disk_bytes: false,
            include_git_state: false,
            include_activity: false,
        },
    )?;

    let matched = resolve_worktree_target(target, &all_wts, current_repo.as_ref())?;
    let wt_path = Path::new(&matched.path);

    // Re-inspect git state immediately prior to removal (prevents stale scan races & protects
    // worktrees whose git inspection failed unless `--force` is explicitly provided).
    if !force {
        let owner_root = matched.main_repo_root.as_deref().map(Path::new);
        let live_state = inspect_worktree_git_state(wt_path, owner_root);
        if live_state.dirty || live_state.unpushed || live_state.inspection_failed {
            return Err(CaissonError::WorktreeProtected(matched.slug.clone()));
        }
    }

    let trash_res = validate_and_trash_managed_worktree(&caisson_root, wt_path, sync)?;

    // Immediately deregister from git via `git worktree prune`.
    let pruned_repo = if let Some(ref owner) = matched.main_repo_root {
        let p = Path::new(owner);
        if p.exists() {
            let _ = prune_git_worktrees(p);
            Some(owner.clone())
        } else {
            None
        }
    } else if let Some(ref repo) = current_repo {
        let _ = prune_git_worktrees(&repo.main_repo_root);
        Some(repo.main_repo_root.display().to_string())
    } else {
        None
    };

    Ok(WtRmReport {
        slug: matched.slug,
        path: matched.path,
        trash_path: trash_res.trash_path,
        rename_ms: trash_res.rename_ms,
        cleaned_sync: trash_res.cleaned_sync,
        pruned_repo,
    })
}

fn match_tier_unambiguous<'a>(
    target: &str,
    candidates: &[&'a WorktreeEntry],
    tier_label: &str,
) -> Result<Option<&'a WorktreeEntry>> {
    match candidates {
        [] => Ok(None),
        [only] => Ok(Some(*only)),
        many => Err(CaissonError::Message(format!(
            "ambiguous worktree '{target}' matches {} entries by {tier_label} ({}); pass full path to disambiguate",
            many.len(),
            many.iter()
                .map(|w| format!("{}/{}", w.repo_id, w.slug))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

fn resolve_within_scope<'a>(
    target: &str,
    slug_candidate: &str,
    pool: &[&'a WorktreeEntry],
) -> Result<Option<&'a WorktreeEntry>> {
    // Tier A: exact slug match
    let exact_slug: Vec<&WorktreeEntry> =
        pool.iter().copied().filter(|w| w.slug == target).collect();
    if let Some(found) = match_tier_unambiguous(target, &exact_slug, "slug")? {
        return Ok(Some(found));
    }

    // Tier B: exact branch match
    let exact_branch: Vec<&WorktreeEntry> = pool
        .iter()
        .copied()
        .filter(|w| w.branch.as_deref() == Some(target))
        .collect();
    if let Some(found) = match_tier_unambiguous(target, &exact_branch, "branch")? {
        return Ok(Some(found));
    }

    // Tier C: sanitized slug match (e.g. `feat/foo` -> `feat-foo`)
    if slug_candidate != target {
        let sanitized: Vec<&WorktreeEntry> = pool
            .iter()
            .copied()
            .filter(|w| w.slug == slug_candidate)
            .collect();
        if let Some(found) = match_tier_unambiguous(target, &sanitized, "sanitized slug")? {
            return Ok(Some(found));
        }
    }

    Ok(None)
}

fn resolve_worktree_target(
    target: &str,
    all_wts: &[WorktreeEntry],
    current_repo: Option<&GitRepoContext>,
) -> Result<WorktreeEntry> {
    // 1. Exact path match (canonicalized if possible)
    let target_path = Path::new(target);
    let canon_target = fs::canonicalize(target_path).ok();
    let path_matches: Vec<&WorktreeEntry> = all_wts
        .iter()
        .filter(|w| {
            w.path == target
                || canon_target
                    .as_ref()
                    .and_then(|ct| fs::canonicalize(&w.path).ok().map(|cw| cw == *ct))
                    .unwrap_or(false)
        })
        .collect();
    if let Some(found) = match_tier_unambiguous(target, &path_matches, "path")? {
        return Ok(found.clone());
    }

    let slug_candidate = sanitize_slug(target).unwrap_or_else(|_| target.to_string());

    // 2. Prefer current repo with strict tier precedence (slug -> branch -> sanitized slug),
    //    never silently picking an arbitrary entry if a tier has multiple matches.
    if let Some(repo) = current_repo {
        let repo_pool: Vec<&WorktreeEntry> = all_wts
            .iter()
            .filter(|w| w.repo_id == repo.repo_id)
            .collect();
        if let Some(found) = resolve_within_scope(target, &slug_candidate, &repo_pool)? {
            return Ok(found.clone());
        }
    }

    // 3. Global fallback across all repos with the same strict tier precedence & ambiguity check.
    let global_pool: Vec<&WorktreeEntry> = all_wts.iter().collect();
    if let Some(found) = resolve_within_scope(target, &slug_candidate, &global_pool)? {
        return Ok(found.clone());
    }

    Err(CaissonError::Message(format!(
        "worktree '{target}' not found (run `caisson wt ls --all` to list managed worktrees)"
    )))
}

/// Prune inactive worktrees (dry-run by default; pass `--apply` to remove).
///
/// Requires a valid git repository unless `--all` is explicitly passed, uses the same containment
/// boundary check as `wt rm`, and re-inspects git state immediately before trashing each worktree.
pub fn wt_prune(config: &CaissonConfig, opts: &WtPruneOptions) -> Result<WtPruneReport> {
    let threshold_str = opts
        .inactive
        .clone()
        .unwrap_or_else(|| config.prune.default_inactive.clone());
    let threshold = parse_duration(&threshold_str)?;

    let caisson_root = config.resolve_root();
    if !caisson_root.exists() {
        return Ok(WtPruneReport {
            dry_run: !opts.apply,
            inactive_threshold: threshold_str,
            pruned: Vec::new(),
            skipped_protected: Vec::new(),
            active_count: 0,
            reclaimed_bytes: 0,
        });
    }

    // Propagate repo discovery errors unless `--all` is explicitly requested!
    let entries = wt_ls(config, opts.repo_path.as_deref(), opts.all)?;
    let protect_dirty = config.prune.protect_dirty && !opts.include_dirty;
    let protect_unpushed = config.prune.protect_unpushed && !opts.include_unpushed;
    let protect_unknown = protect_dirty || protect_unpushed;

    let mut pruned = Vec::new();
    let mut skipped_protected = Vec::new();
    let mut active_count = 0usize;
    let mut reclaimed_bytes = 0u64;
    let mut repos_to_prune: BTreeSet<PathBuf> = BTreeSet::new();

    for entry in entries {
        if entry.inactive_secs < threshold.as_secs() {
            active_count += 1;
            continue;
        }

        let wt_path = Path::new(&entry.path);
        // Re-check live git state right before acting on this worktree.
        let live_state = if opts.apply {
            inspect_worktree_git_state(wt_path, entry.main_repo_root.as_deref().map(Path::new))
        } else {
            crate::worktree::git::WorktreeGitState {
                dirty: entry.dirty,
                unpushed: entry.unpushed,
                inspection_failed: entry.inspection_failed,
                inspection_error: None,
            }
        };

        let mut reasons = Vec::new();
        if protect_dirty && live_state.dirty {
            reasons.push("dirty");
        }
        if protect_unpushed && live_state.unpushed {
            reasons.push("unpushed");
        }
        if protect_unknown && live_state.inspection_failed {
            reasons.push("unknown-git-state");
        }

        if !reasons.is_empty() {
            skipped_protected.push(PruneSkipped {
                slug: entry.slug,
                path: entry.path,
                inactive_human: entry.inactive_human,
                reason: reasons.join("+"),
            });
            continue;
        }

        reclaimed_bytes = reclaimed_bytes.saturating_add(entry.disk_bytes);

        if opts.apply {
            let _ = validate_and_trash_managed_worktree(&caisson_root, wt_path, opts.sync)?;
            if let Some(ref owner) = entry.main_repo_root {
                repos_to_prune.insert(PathBuf::from(owner));
            }
        }
        pruned.push(entry);
    }

    if opts.apply {
        for repo_root in repos_to_prune {
            if repo_root.exists() {
                let _ = prune_git_worktrees(&repo_root);
            }
        }
    }

    Ok(WtPruneReport {
        dry_run: !opts.apply,
        inactive_threshold: threshold_str,
        pruned,
        skipped_protected,
        active_count,
        reclaimed_bytes,
    })
}

/// Drain `<caisson_root>/.trash/` and reconcile orphaned git worktree metadata.
pub fn run_gc(config: &CaissonConfig, repo_path: Option<&Path>) -> Result<GcReport> {
    let caisson_root = config.resolve_root();
    ensure_caisson_root_ready(&caisson_root)?;

    let trash = drain_trash(&caisson_root)?;
    let mut repos_to_prune: BTreeSet<PathBuf> = BTreeSet::new();

    if let Ok(entries) = scan_managed_worktrees(&caisson_root, None, SystemTime::now()) {
        for e in entries {
            if let Some(owner) = e.main_repo_root {
                repos_to_prune.insert(PathBuf::from(owner));
            }
        }
    }

    let cwd = match repo_path {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()?,
    };
    if let Ok(repo) = discover_repo(&cwd) {
        repos_to_prune.insert(repo.main_repo_root);
    }

    let mut pruned_repos = Vec::new();
    for repo_root in repos_to_prune {
        if repo_root.exists() && prune_git_worktrees(&repo_root).is_ok() {
            pruned_repos.push(repo_root.display().to_string());
        }
    }

    // Remove empty `<caisson_root>/worktrees/<repo-id>/` directories (never following symlinks)
    let mut removed_empty_repo_dirs = 0usize;
    let worktrees_base = caisson_root.join("worktrees");
    if let Ok(entries) = fs::read_dir(&worktrees_base) {
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if !meta.file_type().is_symlink()
                && meta.is_dir()
                && fs::read_dir(&p)
                    .map(|mut rd| rd.next().is_none())
                    .unwrap_or(false)
                && fs::remove_dir(&p).is_ok()
            {
                removed_empty_repo_dirs += 1;
            }
        }
    }

    Ok(GcReport {
        trash,
        pruned_repos,
        removed_empty_repo_dirs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn pnpm_lockfile_match_validates_installed_snapshot_and_detects_stale_donor() {
        let dir = tempdir().unwrap();
        let donor = dir.path().join("donor");
        let target = dir.path().join("target");
        fs::create_dir_all(donor.join("node_modules/.pnpm")).unwrap();
        fs::create_dir_all(&target).unwrap();

        let lock_v1 = "lockfileVersion: '9.0'\nimporters:\n  .: {}\n# v1\n";
        let lock_v2 = "lockfileVersion: '9.0'\nimporters:\n  .: { jsdom: 25.0.0 }\n# v2\n";

        // 1. Fresh donor: checked-in == installed == target -> match=true, stale=false
        fs::write(donor.join("pnpm-lock.yaml"), lock_v2).unwrap();
        fs::write(donor.join("node_modules/.pnpm/lock.yaml"), lock_v2).unwrap();
        fs::write(target.join("pnpm-lock.yaml"), lock_v2).unwrap();
        assert_eq!(
            check_lockfile_match("node_modules", &donor, &target),
            LockfileCheck {
                lockfile_match: Some(true),
                donor_stale: false,
            }
        );

        // 2. Stale donor: checked-in == target (v2), but installed node_modules is still v1
        //    -> match=false, donor_stale=true (exact repro of stale main checkout after git pull)
        fs::write(donor.join("node_modules/.pnpm/lock.yaml"), lock_v1).unwrap();
        assert_eq!(
            check_lockfile_match("node_modules", &donor, &target),
            LockfileCheck {
                lockfile_match: Some(false),
                donor_stale: true,
            }
        );

        // 3. Genuine branch diff: donor checked-in == donor installed (v1), target is v2
        //    -> match=false, donor_stale=false
        fs::write(donor.join("pnpm-lock.yaml"), lock_v1).unwrap();
        assert_eq!(
            check_lockfile_match("node_modules", &donor, &target),
            LockfileCheck {
                lockfile_match: Some(false),
                donor_stale: false,
            }
        );

        // 4. Missing installed snapshot (`node_modules/.pnpm/lock.yaml` absent): fails closed
        fs::write(donor.join("pnpm-lock.yaml"), lock_v2).unwrap();
        fs::remove_file(donor.join("node_modules/.pnpm/lock.yaml")).unwrap();
        assert_eq!(
            check_lockfile_match("node_modules", &donor, &target),
            LockfileCheck {
                lockfile_match: Some(false),
                donor_stale: true,
            }
        );

        // 5. Symlinked `.pnpm/lock.yaml` must be rejected (O_NOFOLLOW / symlink escape guard)
        std::os::unix::fs::symlink(
            target.join("pnpm-lock.yaml"),
            donor.join("node_modules/.pnpm/lock.yaml"),
        )
        .unwrap();
        assert_eq!(
            check_lockfile_match("node_modules", &donor, &target),
            LockfileCheck {
                lockfile_match: Some(false),
                donor_stale: true,
            }
        );
    }

    #[test]
    fn npm_lockfile_match_validates_hidden_lockfile_with_optional_packages() {
        let dir = tempdir().unwrap();
        let donor = dir.path().join("donor");
        let target = dir.path().join("target");
        fs::create_dir_all(donor.join("node_modules")).unwrap();
        fs::create_dir_all(&target).unwrap();

        let lock_v2 = r#"{
  "name": "demo",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": { "name": "demo" },
    "node_modules/a": { "version": "1.0.0", "resolved": "https://r/a.tgz", "integrity": "sha512-aaa" },
    "node_modules/jsdom": { "version": "25.0.0", "resolved": "https://r/jsdom.tgz", "integrity": "sha512-jsd" },
    "node_modules/win32-only": { "version": "1.0.0", "optional": true, "resolved": "https://r/w.tgz", "integrity": "sha512-w" }
  }
}"#;
        let hidden_fresh = r#"{
  "name": "demo",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "node_modules/a": { "version": "1.0.0", "resolved": "https://r/a.tgz", "integrity": "sha512-aaa" },
    "node_modules/jsdom": { "version": "25.0.0", "resolved": "https://r/jsdom.tgz", "integrity": "sha512-jsd" }
  }
}"#;
        let hidden_missing_jsdom = r#"{
  "name": "demo",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "node_modules/a": { "version": "1.0.0", "resolved": "https://r/a.tgz", "integrity": "sha512-aaa" }
  }
}"#;
        let hidden_extra_stale_pkg = r#"{
  "name": "demo",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "node_modules/a": { "version": "1.0.0", "resolved": "https://r/a.tgz", "integrity": "sha512-aaa" },
    "node_modules/jsdom": { "version": "25.0.0", "resolved": "https://r/jsdom.tgz", "integrity": "sha512-jsd" },
    "node_modules/old-removed": { "version": "0.1.0", "resolved": "https://r/old.tgz", "integrity": "sha512-old" }
  }
}"#;

        fs::write(target.join("package-lock.json"), lock_v2).unwrap();
        fs::write(donor.join("package-lock.json"), lock_v2).unwrap();

        // 1. Fresh npm donor (optional platform package legitimately omitted from hidden lockfile)
        fs::write(donor.join("node_modules/.package-lock.json"), hidden_fresh).unwrap();
        assert_eq!(
            check_lockfile_match("node_modules", &donor, &target),
            LockfileCheck {
                lockfile_match: Some(true),
                donor_stale: false,
            }
        );

        // 2. Stale npm donor missing required `jsdom`
        fs::write(
            donor.join("node_modules/.package-lock.json"),
            hidden_missing_jsdom,
        )
        .unwrap();
        assert_eq!(
            check_lockfile_match("node_modules", &donor, &target),
            LockfileCheck {
                lockfile_match: Some(false),
                donor_stale: true,
            }
        );

        // 3. Stale npm donor with leftover removed package
        fs::write(
            donor.join("node_modules/.package-lock.json"),
            hidden_extra_stale_pkg,
        )
        .unwrap();
        assert_eq!(
            check_lockfile_match("node_modules", &donor, &target),
            LockfileCheck {
                lockfile_match: Some(false),
                donor_stale: true,
            }
        );
    }

    #[test]
    fn validate_and_trash_refuses_subfolders_non_git_dirs_and_full_clones() {
        let dir = tempdir().unwrap();
        let caisson_root = dir.path().join("caisson-root");
        let worktrees = caisson_root.join("worktrees");
        fs::create_dir_all(&worktrees).unwrap();
        fs::create_dir_all(caisson_root.join(".trash")).unwrap();

        // Create a real git repo and a flat 1-level worktree inside `worktrees/flat-wt`.
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join("docs")).unwrap();
        fs::write(repo.join("docs/guide.md"), "hello\n").unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.name", "Test"],
            vec!["config", "user.email", "test@example.com"],
            vec!["add", "."],
            vec!["commit", "-m", "init"],
        ] {
            let st = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .status()
                .unwrap();
            assert!(st.success());
        }

        let flat_wt = worktrees.join("flat-wt");
        let st = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "worktree",
                "add",
                "-b",
                "flat-branch",
                flat_wt.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(st.success());

        // 1. Subfolder inside flat worktree (`worktrees/flat-wt/docs`) MUST be refused.
        let docs_sub = flat_wt.join("docs");
        let err = validate_and_trash_managed_worktree(&caisson_root, &docs_sub, true).unwrap_err();
        assert!(
            err.to_string().contains("is itself a git worktree"),
            "unexpected error: {err}"
        );
        assert!(docs_sub.exists(), "docs subfolder must remain intact");

        // 2. Even a nested submodule-like `.git` file inside a flat worktree MUST be refused.
        let nested_submod = flat_wt.join("submod");
        fs::create_dir_all(&nested_submod).unwrap();
        fs::write(nested_submod.join(".git"), "gitdir: /nonexistent/submod\n").unwrap();
        let err =
            validate_and_trash_managed_worktree(&caisson_root, &nested_submod, true).unwrap_err();
        assert!(
            err.to_string().contains("is itself a git worktree"),
            "unexpected error: {err}"
        );
        assert!(nested_submod.exists());

        // 3. Stray non-git folders at depth 1 or depth 2 MUST be refused.
        let stray_top = worktrees.join("stray-folder");
        let stray_nested = worktrees.join("repo-bucket/not-a-worktree");
        fs::create_dir_all(&stray_top).unwrap();
        fs::create_dir_all(&stray_nested).unwrap();
        assert!(validate_and_trash_managed_worktree(&caisson_root, &stray_top, true).is_err());
        assert!(validate_and_trash_managed_worktree(&caisson_root, &stray_nested, true).is_err());
        assert!(stray_top.exists());
        assert!(stray_nested.exists());

        // 4. Standalone full git repo (`.git/` directory, not linked worktree file) MUST be refused.
        let full_clone = worktrees.join("standalone-clone");
        fs::create_dir_all(full_clone.join(".git")).unwrap();
        assert!(validate_and_trash_managed_worktree(&caisson_root, &full_clone, true).is_err());
        assert!(full_clone.exists());

        // 5. Real flat worktree root itself IS allowed.
        validate_and_trash_managed_worktree(&caisson_root, &flat_wt, true).unwrap();
        assert!(!flat_wt.exists());
    }
}
