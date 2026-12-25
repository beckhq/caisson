use crate::apfs::diskutil::{
    build_add_volume_args, compute_auto_quota, detect_internal_container, diskutil_info,
    execute_add_volume, execute_delete_volume, is_external_container, list_apfs,
    resolve_container_for_path, validate_safe_custom_mount_dir, validate_volume_name,
    verify_destroy_safety, ApfsContainer,
};
use crate::apfs::shield::{
    apply_shields, inspect_shields, ShieldApplyReport, ShieldOptions, ShieldStatus,
};
use crate::apfs::statfs::{invoking_user, is_root, statfs_path};
use crate::config::{CaissonConfig, DEFAULT_TIER1_VOLUME_NAME};
use crate::daemon::launchd::{daemon_status, DaemonStatus, LAUNCH_DAEMON_PLIST_PATH};
use crate::error::{CaissonError, Result};
use crate::registry::{RegisteredVolume, VolumeMarker, VolumeRegistry, VolumeTier};
use crate::units::parse_size;
use chrono::Utc;
use serde::Serialize;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub enum QuotaSpec {
    Auto,
    None,
    Bytes(u64),
}

impl QuotaSpec {
    pub fn parse(raw: &str) -> Result<Self> {
        let lower = raw.trim().to_ascii_lowercase();
        match lower.as_str() {
            "auto" => Ok(Self::Auto),
            "none" | "off" | "0" => Ok(Self::None),
            _ => Ok(Self::Bytes(parse_size(raw)?)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CreateVolumeOptions {
    pub name: String,
    pub tier: VolumeTier,
    pub container: Option<String>,
    pub on_volume: Option<PathBuf>,
    pub mount_point: Option<PathBuf>,
    pub quota: QuotaSpec,
    pub case_sensitive: bool,
    pub nobrowse: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct VolumeCreateReport {
    pub name: String,
    pub tier: VolumeTier,
    pub container: String,
    pub container_capacity_bytes: u64,
    pub mount_point: String,
    pub uuid: Option<String>,
    pub quota_bytes: Option<u64>,
    pub case_sensitive: bool,
    pub nobrowse: bool,
    pub owner: Option<String>,
    pub dry_run: bool,
    pub diskutil_command: String,
    pub shield_report: ShieldApplyReport,
    pub initialized_dirs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct VolumeBucketSummary {
    pub name: String,
    pub path: String,
    pub item_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct VolumeBreakdown {
    pub buckets: Vec<VolumeBucketSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VolumeStatusEntry {
    pub name: String,
    pub uuid: String,
    pub tier: VolumeTier,
    pub container: String,
    pub device_identifier: Option<String>,
    pub mount_point: String,
    pub mounted: bool,
    pub used_bytes: u64,
    pub quota_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub case_sensitive: bool,
    pub nobrowse: bool,
    pub shields: ShieldStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breakdown: Option<VolumeBreakdown>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VolumeAdoptReport {
    pub name: String,
    pub uuid: String,
    pub container: String,
    pub mount_point: String,
    pub tier: VolumeTier,
    pub is_external: bool,
    pub quota_bytes: Option<u64>,
    pub dry_run: bool,
    pub already_registered: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct VolumeDestroyReport {
    pub name: String,
    pub uuid: String,
    pub device_identifier: String,
    pub mount_point: String,
    pub dry_run: bool,
    pub safety_verified: bool,
    pub command: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusReport {
    pub internal_container: Option<ContainerSummary>,
    pub containers: Vec<ContainerSummary>,
    pub tier1_root: String,
    pub tier1_root_exists: bool,
    pub volumes: Vec<VolumeStatusEntry>,
    pub daemon: DaemonStatus,
    pub config: CaissonConfig,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContainerSummary {
    pub container_reference: String,
    pub uuid: String,
    pub internal: bool,
    pub capacity_ceiling: u64,
    pub capacity_free: u64,
    pub volume_count: usize,
    pub mount_points: Vec<String>,
}

impl ContainerSummary {
    pub fn from_apfs(c: &ApfsContainer) -> Self {
        let internal = !is_external_container(&c.container_reference);
        let mount_points = c
            .volumes
            .iter()
            .filter_map(|v| v.mount_point.clone())
            .filter(|m| !m.is_empty() && !m.starts_with("/System/Volumes/"))
            .collect();
        Self {
            container_reference: c.container_reference.clone(),
            uuid: c.uuid.clone(),
            internal,
            capacity_ceiling: c.capacity_ceiling,
            capacity_free: c.capacity_free,
            volume_count: c.volumes.len(),
            mount_points,
        }
    }
}

/// Create and shield either the Tier-1 (`caisson init`) or Tier-2 (`caisson vol create`) APFS volume.
pub fn create_volume(
    opts: &CreateVolumeOptions,
    registry_path: &Path,
) -> Result<VolumeCreateReport> {
    validate_volume_name(&opts.name)?;

    if opts.container.is_some() && opts.on_volume.is_some() {
        return Err(CaissonError::Message(
            "pass either `--container <diskX>` or `--on <mountpoint>`, not both".to_string(),
        ));
    }

    let resolved_container_ref = match (&opts.container, &opts.on_volume) {
        (Some(c), None) => Some(c.clone()),
        (None, Some(path)) => Some(resolve_container_for_path(path)?),
        _ => None,
    };

    let apfs_before = list_apfs()?;
    let container = match resolved_container_ref {
        Some(ref c_ref) => apfs_before
            .find_container(c_ref)
            .cloned()
            .ok_or_else(|| CaissonError::Message(format!("APFS container '{c_ref}' not found")))?,
        None => detect_internal_container()?,
    };

    if apfs_before.find_volume_by_name(&opts.name).is_some() {
        return Err(CaissonError::Message(format!(
            "APFS volume '{}' already exists; run `sudo caisson vol shield {}` to re-apply shields or choose another name",
            opts.name, opts.name
        )));
    }

    let before_uuids: HashSet<String> = container
        .volumes
        .iter()
        .map(|v| v.uuid.to_ascii_uppercase())
        .collect();

    let quota_bytes = match opts.quota {
        QuotaSpec::Auto => compute_auto_quota(container.capacity_ceiling),
        QuotaSpec::None => None,
        QuotaSpec::Bytes(b) if b > 0 => Some(b),
        QuotaSpec::Bytes(_) => None,
    };

    let mount_point = opts
        .mount_point
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("/Volumes/{}", opts.name)));

    if let Some(ref explicit_mp) = opts.mount_point {
        validate_safe_custom_mount_dir(explicit_mp, false)?;
    }

    let args = build_add_volume_args(
        &container.container_reference,
        &opts.name,
        opts.case_sensitive,
        opts.mount_point.as_deref(),
        quota_bytes,
    );
    let diskutil_command = format!("diskutil {}", args.join(" "));
    let owner = invoking_user();

    let tier1_dirs = if opts.tier == VolumeTier::Tier1 {
        vec![
            mount_point.join("worktrees").display().to_string(),
            mount_point.join("cache").display().to_string(),
            mount_point.join(".trash").display().to_string(),
        ]
    } else {
        Vec::new()
    };

    if opts.dry_run {
        let shield_report = apply_shields(
            &mount_point,
            &ShieldOptions {
                nobrowse: opts.nobrowse,
                owner: owner.clone(),
                dry_run: true,
            },
        )?;
        return Ok(VolumeCreateReport {
            name: opts.name.clone(),
            tier: opts.tier,
            container: container.container_reference,
            container_capacity_bytes: container.capacity_ceiling,
            mount_point: mount_point.display().to_string(),
            uuid: None,
            quota_bytes,
            case_sensitive: opts.case_sensitive,
            nobrowse: opts.nobrowse,
            owner,
            dry_run: true,
            diskutil_command,
            shield_report,
            initialized_dirs: tier1_dirs,
        });
    }

    if !is_root() {
        return Err(CaissonError::RequiresRoot {
            operation: if opts.tier == VolumeTier::Tier1 {
                "init".to_string()
            } else {
                "vol create".to_string()
            },
        });
    }

    if let Some(ref explicit_mp) = opts.mount_point {
        let existed = explicit_mp.exists();
        validate_safe_custom_mount_dir(explicit_mp, true)?;
        if !existed {
            if let Some(ref user) = owner {
                let _ = Command::new("chown")
                    .args([&format!("{user}:staff"), &explicit_mp.display().to_string()])
                    .output();
            }
        }
    }

    execute_add_volume(&args)?;

    // Identify the newly created volume unambiguously via container-scoped before/after UUID diff.
    let updated_apfs = list_apfs()?;
    let updated_container = updated_apfs
        .find_container(&container.container_reference)
        .ok_or_else(|| {
            CaissonError::Message(format!(
                "APFS container '{}' disappeared after addVolume",
                container.container_reference
            ))
        })?;

    let new_matches: Vec<_> = updated_container
        .volumes
        .iter()
        .filter(|v| {
            !before_uuids.contains(&v.uuid.to_ascii_uppercase())
                && v.name.as_deref() == Some(opts.name.as_str())
        })
        .collect();

    let created_vol = match new_matches.as_slice() {
        [only] => *only,
        [] => {
            return Err(CaissonError::Message(format!(
                "newly created volume '{}' was not found in container '{}'",
                opts.name, container.container_reference
            )));
        }
        many => {
            return Err(CaissonError::Message(format!(
                "ambiguous creation result: {} new volumes named '{}' appeared in container '{}'",
                many.len(),
                opts.name,
                container.container_reference
            )));
        }
    };

    // Require live mount confirmation before writing the on-volume ownership marker.
    let live_info = diskutil_info(&created_vol.uuid)?;
    let actual_mount_str = live_info
        .mount_point
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            CaissonError::Message(format!(
                "created volume '{}' ({}) did not report a live mount point; refusing to write marker to an unverified path",
                opts.name, created_vol.uuid
            ))
        })?;
    let actual_mount = fs::canonicalize(&actual_mount_str)?;
    verify_mount_root_matches_uuid(&actual_mount, &created_vol.uuid)?;

    let effective_quota = if created_vol.capacity_quota > 0 {
        Some(created_vol.capacity_quota)
    } else {
        quota_bytes
    };

    let is_external = live_info
        .internal
        .map(|internal| !internal)
        .unwrap_or_else(|| is_external_container(&container.container_reference));

    let registered = RegisteredVolume {
        name: opts.name.clone(),
        uuid: created_vol.uuid.clone(),
        container: container.container_reference.clone(),
        mount_point: actual_mount.display().to_string(),
        tier: opts.tier,
        case_sensitive: opts.case_sensitive,
        nobrowse: opts.nobrowse,
        is_external,
        quota_bytes: effective_quota,
        owner: owner.clone(),
        created_at: Utc::now(),
    };

    // Write on-volume ownership marker `.caisson-volume.json` and register under advisory lock
    // immediately so even if a subsequent shield step warns or fails, the volume is tracked.
    VolumeMarker::from_registered(&registered).write_to(&actual_mount)?;
    VolumeRegistry::with_locked_update(registry_path, |reg| {
        reg.upsert(registered);
        Ok(())
    })?;

    // Initialize Tier-1 directories (`worktrees/`, `cache/`, `.trash/`)
    let mut created_dirs = Vec::new();
    if opts.tier == VolumeTier::Tier1 {
        for sub in ["worktrees", "cache", ".trash"] {
            let dir = actual_mount.join(sub);
            fs::create_dir_all(&dir)?;
            if let Some(ref user) = owner {
                let _ = Command::new("chown")
                    .args([&format!("{user}:staff"), &dir.display().to_string()])
                    .output();
            }
            created_dirs.push(dir.display().to_string());
        }
    }

    let shield_report = apply_shields(
        &actual_mount,
        &ShieldOptions {
            nobrowse: opts.nobrowse,
            owner: owner.clone(),
            dry_run: false,
        },
    )?;

    Ok(VolumeCreateReport {
        name: opts.name.clone(),
        tier: opts.tier,
        container: container.container_reference,
        container_capacity_bytes: container.capacity_ceiling,
        mount_point: actual_mount.display().to_string(),
        uuid: Some(created_vol.uuid.clone()),
        quota_bytes: effective_quota,
        case_sensitive: opts.case_sensitive,
        nobrowse: opts.nobrowse,
        owner,
        dry_run: false,
        diskutil_command,
        shield_report,
        initialized_dirs: created_dirs,
    })
}

/// Verify that `mount_point` is an exact mounted APFS volume root matching `expected_uuid`.
pub fn verify_mount_root_matches_uuid(mount_point: &Path, expected_uuid: &str) -> Result<()> {
    let canonical_mp = fs::canonicalize(mount_point)?;
    let mp_str = canonical_mp.to_string_lossy();
    if mp_str == "/" || mp_str.starts_with("/System") {
        return Err(CaissonError::Message(format!(
            "refusing to operate on protected macOS system mount '{mp_str}'"
        )));
    }
    let st = statfs_path(&canonical_mp)?;
    let canonical_st =
        fs::canonicalize(&st.mount_point).unwrap_or_else(|_| PathBuf::from(&st.mount_point));
    if canonical_mp != canonical_st {
        return Err(CaissonError::Message(format!(
            "path '{}' is not a mounted volume root (mount root is '{}')",
            canonical_mp.display(),
            canonical_st.display()
        )));
    }
    let info = diskutil_info(&mp_str)?;
    let mounted_uuid = info
        .volume_uuid
        .as_deref()
        .or(info.disk_uuid.as_deref())
        .unwrap_or("");
    if !mounted_uuid.eq_ignore_ascii_case(expected_uuid) {
        return Err(CaissonError::Message(format!(
            "mounted volume at '{}' has UUID '{}', expected '{}'",
            canonical_mp.display(),
            mounted_uuid,
            expected_uuid
        )));
    }
    Ok(())
}

/// List all Caisson-registered volumes enriched with live APFS & shield inspection data.
pub fn list_registered_volumes(registry_path: &Path) -> Result<Vec<VolumeStatusEntry>> {
    list_registered_volumes_with_options(registry_path, false)
}

/// List all Caisson-registered volumes, optionally computing per-bucket disk usage (`du -sk`).
pub fn list_registered_volumes_with_options(
    registry_path: &Path,
    include_breakdown_sizes: bool,
) -> Result<Vec<VolumeStatusEntry>> {
    let registry = VolumeRegistry::load_from(registry_path)?;
    let apfs = list_apfs().ok();
    let mut entries = Vec::with_capacity(registry.volumes.len());

    for vol in &registry.volumes {
        let live_vol = apfs
            .as_ref()
            .and_then(|a| a.find_volume_by_uuid(&vol.uuid))
            .map(|(_, v)| v);

        let live_mount = diskutil_info(&vol.uuid)
            .ok()
            .and_then(|info| info.mount_point)
            .filter(|s| !s.is_empty());

        let mount_point = live_mount
            .clone()
            .unwrap_or_else(|| vol.mount_point.clone());
        let mp_path = Path::new(&mount_point);
        let mounted = live_mount.is_some() && mp_path.exists();

        let stat = if mounted {
            statfs_path(mp_path).ok()
        } else {
            None
        };

        let used_bytes = live_vol
            .map(|v| v.capacity_in_use)
            .or_else(|| stat.as_ref().map(|s| s.used_bytes))
            .unwrap_or(0);
        let quota_bytes = live_vol
            .and_then(|v| (v.capacity_quota > 0).then_some(v.capacity_quota))
            .or(vol.quota_bytes);
        let available_bytes = stat.as_ref().map(|s| s.available_bytes);
        let shields = inspect_shields(mp_path);
        let breakdown = if mounted {
            Some(inspect_volume_breakdown(mp_path, include_breakdown_sizes))
        } else {
            None
        };

        entries.push(VolumeStatusEntry {
            name: vol.name.clone(),
            uuid: vol.uuid.clone(),
            tier: vol.tier,
            container: vol.container.clone(),
            device_identifier: live_vol.map(|v| v.device_identifier.clone()),
            mount_point,
            mounted,
            used_bytes,
            quota_bytes,
            available_bytes,
            case_sensitive: vol.case_sensitive,
            nobrowse: vol.nobrowse,
            shields,
            breakdown,
        });
    }

    Ok(entries)
}

fn count_two_level_worktrees(base: &Path) -> usize {
    let Ok(rd) = fs::read_dir(base) else {
        return 0;
    };
    let mut count = 0usize;
    for repo_entry in rd.flatten() {
        let name = repo_entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let p = repo_entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        // Count only actual linked git worktrees (carrying a regular `.git` gitdir file) and
        // never descend into a top-level entry that has `.git` of its own.
        if crate::worktree::git::has_dot_git_entry(&p) {
            if crate::worktree::git::is_linked_worktree_root(&p) {
                count += 1;
            }
        } else if let Ok(sub_rd) = fs::read_dir(&p) {
            for sub in sub_rd.flatten() {
                let sname = sub.file_name();
                if sname.to_string_lossy().starts_with('.') {
                    continue;
                }
                let sp = sub.path();
                if let Ok(sm) = fs::symlink_metadata(&sp) {
                    if !sm.file_type().is_symlink()
                        && sm.is_dir()
                        && crate::worktree::git::is_linked_worktree_root(&sp)
                    {
                        count += 1;
                    }
                }
            }
        }
    }
    count
}

fn count_direct_children(base: &Path, include_hidden: bool) -> usize {
    let Ok(rd) = fs::read_dir(base) else {
        return 0;
    };
    rd.flatten()
        .filter(|e| {
            let name = e.file_name();
            if !include_hidden && name.to_string_lossy().starts_with('.') {
                return false;
            }
            fs::symlink_metadata(e.path())
                .map(|m| !m.file_type().is_symlink())
                .unwrap_or(false)
        })
        .count()
}

/// Inspect Caisson's top-level buckets on a mounted volume (`worktrees`, `t3-worktrees`, `caches`,
/// `cache`, `.caisson-cache`, `.trash`). When `include_sizes` is false, returns instant counts.
/// When `include_sizes` is true, each bucket reports its non-additive `du -skx` estimate (`None`
/// if unavailable), avoiding misleading residual subtraction across APFS CoW clones.
pub fn inspect_volume_breakdown(mount_point: &Path, include_sizes: bool) -> VolumeBreakdown {
    let bucket_specs: &[(&str, bool)] = &[
        ("worktrees", true),
        ("t3-worktrees", true),
        ("caches", false),
        ("cache", false),
        (".caisson-cache", false),
        (".trash", false),
    ];

    let mut buckets = Vec::new();

    for &(name, two_level) in bucket_specs {
        let dir = mount_point.join(name);
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let item_count = if two_level {
            count_two_level_worktrees(&dir)
        } else if name == ".trash" {
            count_direct_children(&dir, true)
        } else {
            count_direct_children(&dir, false)
        };
        let bytes = if include_sizes {
            crate::cache::dir_size_bytes(&dir)
        } else {
            None
        };
        buckets.push(VolumeBucketSummary {
            name: name.to_string(),
            path: dir.display().to_string(),
            item_count,
            bytes,
        });
    }

    VolumeBreakdown { buckets }
}

fn probe_case_sensitive(path: &Path) -> Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        CaissonError::Message(format!("path contains interior NUL: {}", path.display()))
    })?;
    let val = unsafe { libc::pathconf(c_path.as_ptr(), libc::_PC_CASE_SENSITIVE) };
    if val < 0 {
        return Err(CaissonError::Message(format!(
            "failed to query filesystem case sensitivity for '{}': {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok(val != 0)
}

/// Register an already-existing mounted APFS volume carrying a verified `.caisson-volume.json`
/// marker into `registry.json` (for multi-Mac external SSDs or post-reinstall recovery).
pub fn adopt_volume(
    mount_point: &Path,
    name_override: Option<&str>,
    registry_path: &Path,
    dry_run: bool,
) -> Result<VolumeAdoptReport> {
    if !dry_run && !is_root() {
        return Err(CaissonError::RequiresRoot {
            operation: "vol adopt".to_string(),
        });
    }
    if !mount_point.is_absolute() {
        return Err(CaissonError::Message(format!(
            "mount point '{}' must be an absolute path (e.g. `/Volumes/caisson`)",
            mount_point.display()
        )));
    }

    let mp = fs::canonicalize(mount_point)?;
    let mp_str = mp.to_string_lossy().to_string();
    if mp_str == "/" || mp_str.starts_with("/System") {
        return Err(CaissonError::Message(format!(
            "refusing to adopt protected macOS system mount '{mp_str}'"
        )));
    }

    let marker = VolumeMarker::read_from(&mp).map_err(|e| {
        CaissonError::Message(format!(
            "cannot adopt '{}': missing or unreadable `.caisson-volume.json` marker ({e})",
            mp.display()
        ))
    })?;
    if marker.managed_by != "caisson" {
        return Err(CaissonError::Message(format!(
            "refusing to adopt '{}': marker managed_by is '{}', expected 'caisson'",
            mp.display(),
            marker.managed_by
        )));
    }

    verify_mount_root_matches_uuid(&mp, &marker.uuid)?;

    let apfs = list_apfs()?;
    let (container, live_vol) = apfs.find_volume_by_uuid(&marker.uuid).ok_or_else(|| {
        CaissonError::Message(format!(
            "volume '{}' ({}) not found in live `diskutil apfs list`",
            mp.display(),
            marker.uuid
        ))
    })?;
    if let Some(role) = live_vol.has_protected_role() {
        return Err(CaissonError::Message(format!(
            "refusing to adopt volume '{}' with protected APFS role '{role}'",
            mp.display()
        )));
    }

    let chosen_name = name_override
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| marker.name.clone());
    validate_volume_name(&chosen_name)?;

    let container_info = diskutil_info(&container.container_reference)?;
    let is_external = match container_info.internal {
        Some(internal) => !internal,
        None => {
            return Err(CaissonError::Message(format!(
                "could not determine whether APFS container '{}' is internal or external via `diskutil info`",
                container.container_reference
            )));
        }
    };
    let stat = statfs_path(&mp)?;
    let case_sensitive = probe_case_sensitive(&mp)?;
    let nobrowse = stat.nobrowse;
    let quota_bytes = (live_vol.capacity_quota > 0).then_some(live_vol.capacity_quota);

    let check_and_apply = |registry: &mut VolumeRegistry,
                           write: bool|
     -> Result<VolumeAdoptReport> {
        if let Some(existing) = registry.find_by_uuid(&marker.uuid).cloned() {
            let refreshed = RegisteredVolume {
                mount_point: mp_str.clone(),
                container: container.container_reference.clone(),
                is_external,
                case_sensitive,
                nobrowse,
                quota_bytes,
                ..existing.clone()
            };
            if write && refreshed != existing {
                registry.upsert(refreshed.clone());
            }
            return Ok(VolumeAdoptReport {
                name: refreshed.name,
                uuid: refreshed.uuid,
                container: refreshed.container,
                mount_point: refreshed.mount_point,
                tier: refreshed.tier,
                is_external: refreshed.is_external,
                quota_bytes: refreshed.quota_bytes,
                dry_run,
                already_registered: true,
            });
        }
        if let Some(conflict) = registry.find_by_name(&chosen_name) {
            return Err(CaissonError::Message(format!(
                "a different volume named '{}' ({}) is already registered; pass `--name <new-name>` to adopt '{}' under a distinct name",
                conflict.name,
                conflict.uuid,
                mp.display()
            )));
        }

        let reg_vol = RegisteredVolume {
            name: chosen_name.clone(),
            uuid: marker.uuid.clone(),
            container: container.container_reference.clone(),
            mount_point: mp_str.clone(),
            tier: marker.tier,
            case_sensitive,
            nobrowse,
            is_external,
            quota_bytes,
            owner: invoking_user(),
            created_at: marker.created_at,
        };
        if write {
            registry.upsert(reg_vol);
        }

        Ok(VolumeAdoptReport {
            name: chosen_name.clone(),
            uuid: marker.uuid.clone(),
            container: container.container_reference.clone(),
            mount_point: mp_str.clone(),
            tier: marker.tier,
            is_external,
            quota_bytes,
            dry_run,
            already_registered: false,
        })
    };

    if dry_run {
        let mut registry = VolumeRegistry::load_from(registry_path)?;
        check_and_apply(&mut registry, false)
    } else {
        VolumeRegistry::with_locked_update(registry_path, |registry| {
            check_and_apply(registry, true)
        })
    }
}

/// Escape ASCII/Unicode control characters before displaying untrusted marker/volume labels.
pub fn sanitize_display_label(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Scan mounted `/Volumes/*` directories for genuine mounted APFS volumes carrying a valid
/// `.caisson-volume.json` marker (verified by exact mount-root + live `diskutil info` UUID match)
/// that are not present in `registered`.
pub fn discover_unregistered_caisson_volumes(
    registered: &[VolumeStatusEntry],
) -> Vec<(PathBuf, VolumeMarker)> {
    discover_unregistered_caisson_volumes_under(Path::new("/Volumes"), registered)
        .into_iter()
        .filter(|(path, marker)| verify_mount_root_matches_uuid(path, &marker.uuid).is_ok())
        .collect()
}

pub fn discover_unregistered_caisson_volumes_under(
    volumes_dir: &Path,
    registered: &[VolumeStatusEntry],
) -> Vec<(PathBuf, VolumeMarker)> {
    let mut found = Vec::new();
    let Ok(rd) = fs::read_dir(volumes_dir) else {
        return found;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        if let Ok(marker) = VolumeMarker::read_from(&path) {
            let already_registered = registered
                .iter()
                .any(|r| r.uuid.eq_ignore_ascii_case(&marker.uuid));
            if !already_registered {
                found.push((path, marker));
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// Idempotently re-apply shields to a Caisson volume by name, UUID, or verified APFS mount path.
///
/// Always validates live APFS mount identity and unconditionally rejects protected system roles
/// (`System`, `Data`, `VM`, `Preboot`, `Recovery`, etc.) and `/` or `/System/*`.
pub fn shield_volume(
    target: &str,
    registry_path: &Path,
    nobrowse_override: Option<bool>,
    dry_run: bool,
) -> Result<ShieldApplyReport> {
    if !dry_run && !is_root() {
        return Err(CaissonError::RequiresRoot {
            operation: "vol shield".to_string(),
        });
    }

    let registry = VolumeRegistry::load_from(registry_path)?;
    let apfs = list_apfs()?;

    let by_name = registry.find_by_name(target);
    let by_uuid = registry.find_by_uuid(target);
    let resolved_reg = match (by_name, by_uuid) {
        (Some(n), Some(u)) if !n.uuid.eq_ignore_ascii_case(&u.uuid) => {
            return Err(CaissonError::Message(format!(
                "ambiguous volume target '{target}' matches '{}' by name and '{}' by UUID",
                n.uuid, u.name
            )));
        }
        (Some(v), _) | (None, Some(v)) => Some(v),
        (None, None) => None,
    };

    let (mount_point, nobrowse, owner) = if let Some(vol) = resolved_reg {
        let (_, live_vol) = apfs.find_volume_by_uuid(&vol.uuid).ok_or_else(|| {
            CaissonError::Message(format!(
                "registered volume '{}' ({}) not found in live APFS list",
                vol.name, vol.uuid
            ))
        })?;
        if let Some(role) = live_vol.has_protected_role() {
            return Err(CaissonError::Message(format!(
                "refusing to shield volume '{}' with protected APFS role '{role}'",
                vol.name
            )));
        }
        let live_mount = diskutil_info(&vol.uuid)?
            .mount_point
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                CaissonError::Message(format!(
                    "volume '{}' ({}) is not currently mounted; mount it before shielding",
                    vol.name, vol.uuid
                ))
            })?;
        let mp = fs::canonicalize(&live_mount)?;
        verify_mount_root_matches_uuid(&mp, &vol.uuid)?;

        // Verify on-volume ownership marker matches registered UUID.
        let marker = VolumeMarker::read_from(&mp)?;
        if marker.managed_by != "caisson" || !marker.uuid.eq_ignore_ascii_case(&vol.uuid) {
            return Err(CaissonError::Message(format!(
                "on-volume marker at '{}' does not match registered UUID '{}'",
                mp.display(),
                vol.uuid
            )));
        }

        (
            mp,
            nobrowse_override.unwrap_or(vol.nobrowse),
            vol.owner.clone().or_else(invoking_user),
        )
    } else if Path::new(target).is_absolute() {
        let mp = fs::canonicalize(target)?;
        let mp_str = mp.to_string_lossy();
        if mp_str == "/" || mp_str.starts_with("/System") {
            return Err(CaissonError::Message(format!(
                "refusing to shield protected macOS system mount '{mp_str}'"
            )));
        }
        let info = diskutil_info(&mp_str)?;
        let uuid = info
            .volume_uuid
            .as_deref()
            .or(info.disk_uuid.as_deref())
            .ok_or_else(|| {
                CaissonError::Message(format!("could not resolve APFS volume UUID for '{mp_str}'"))
            })?;
        verify_mount_root_matches_uuid(&mp, uuid)?;
        let (_, live_vol) = apfs.find_volume_by_uuid(uuid).ok_or_else(|| {
            CaissonError::Message(format!(
                "path '{mp_str}' is not an APFS volume listed by `diskutil apfs list`"
            ))
        })?;
        if let Some(role) = live_vol.has_protected_role() {
            return Err(CaissonError::Message(format!(
                "refusing to shield APFS volume '{mp_str}' with protected system role '{role}'"
            )));
        }
        (mp, nobrowse_override.unwrap_or(false), invoking_user())
    } else {
        return Err(CaissonError::VolumeNotFound(target.to_string()));
    };

    apply_shields(
        &mount_point,
        &ShieldOptions {
            nobrowse,
            owner,
            dry_run,
        },
    )
}

/// Destroy a Caisson-managed volume after unconditionally enforcing the triple-check safety guard.
///
/// When interactive confirmation is used, re-verifies live APFS state, mount identity, protected
/// role, and on-volume marker immediately AFTER confirmation to prevent swap attacks during prompt.
pub fn destroy_volume(
    target: &str,
    registry_path: &Path,
    yes: bool,
    dry_run: bool,
) -> Result<VolumeDestroyReport> {
    let run_live_verification = || -> Result<crate::apfs::diskutil::VerifiedDestroyTarget> {
        let registry = VolumeRegistry::load_from(registry_path)?;
        let apfs = list_apfs()?;
        let live_mount = registry
            .find_by_name(target)
            .or_else(|| registry.find_by_uuid(target))
            .and_then(|reg| diskutil_info(&reg.uuid).ok())
            .and_then(|info| info.mount_point)
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);
        verify_destroy_safety(target, &registry, &apfs, live_mount.as_deref(), true)
    };

    // Pre-confirmation triple-check safety guard (ARCHITECTURE.md §6)
    let mut verified = run_live_verification()?;
    let cmd = format!("diskutil apfs deleteVolume {}", verified.registered.uuid);

    if dry_run {
        return Ok(VolumeDestroyReport {
            name: verified.registered.name,
            uuid: verified.registered.uuid,
            device_identifier: verified.live_volume.device_identifier,
            mount_point: verified.mount_point.display().to_string(),
            dry_run: true,
            safety_verified: true,
            command: cmd,
        });
    }

    if !yes {
        confirm_destroy_interactive(&verified.registered.name, &verified.registered.uuid)?;
        // Re-verify live state, mount root identity, role, and marker immediately after prompt.
        let rechecked = run_live_verification()?;
        if !rechecked
            .registered
            .uuid
            .eq_ignore_ascii_case(&verified.registered.uuid)
        {
            return Err(CaissonError::DestroySafetyViolation {
                volume: target.to_string(),
                reason: "target volume identity changed during confirmation prompt".to_string(),
            });
        }
        verified = rechecked;
    }

    if !is_root() {
        return Err(CaissonError::RequiresRoot {
            operation: "vol destroy".to_string(),
        });
    }

    let target_uuid = verified.registered.uuid.clone();
    execute_delete_volume(&target_uuid)?;
    VolumeRegistry::with_locked_update(registry_path, |reg| {
        reg.remove_by_uuid(&target_uuid);
        Ok(())
    })?;

    Ok(VolumeDestroyReport {
        name: verified.registered.name,
        uuid: verified.registered.uuid,
        device_identifier: verified.live_volume.device_identifier,
        mount_point: verified.mount_point.display().to_string(),
        dry_run: false,
        safety_verified: true,
        command: format!("diskutil apfs deleteVolume {target_uuid}"),
    })
}

fn confirm_destroy_interactive(volume_name: &str, uuid: &str) -> Result<()> {
    let is_tty = unsafe { libc::isatty(libc::STDIN_FILENO) != 0 };
    if !is_tty {
        return Err(CaissonError::ConfirmationRequired(volume_name.to_string()));
    }
    eprint!(
        "WARNING: Permanently destroying APFS volume '{volume_name}' ({uuid}).\nType '{volume_name}' to confirm: "
    );
    let _ = io::stderr().flush();
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    if input.trim() != volume_name {
        return Err(CaissonError::ConfirmationRequired(volume_name.to_string()));
    }
    Ok(())
}

/// Build the full unprivileged `caisson status` report (fast instant bucket counts by default).
pub fn build_status_report(registry_path: &Path, config: &CaissonConfig) -> Result<StatusReport> {
    build_status_report_with_options(registry_path, config, false)
}

/// Build the full unprivileged `caisson status` report, optionally calculating per-bucket disk usage.
pub fn build_status_report_with_options(
    registry_path: &Path,
    config: &CaissonConfig,
    include_breakdown_sizes: bool,
) -> Result<StatusReport> {
    let apfs = list_apfs().ok();
    let internal_container = detect_internal_container()
        .ok()
        .map(|c| ContainerSummary::from_apfs(&c));
    let containers = apfs
        .map(|a| {
            a.containers
                .iter()
                .filter(|c| {
                    // Exclude Apple firmware/recovery-only system containers (`iSCPreboot`, `Recovery`, etc.)
                    // and virtual read-only disk images (`.dmg`, macOS cryptexes, Xcode runtimes).
                    let has_user_vol = c.volumes.iter().any(|v| {
                        v.has_protected_role().is_none()
                            || v.roles.iter().any(|r| r.eq_ignore_ascii_case("Data"))
                    });
                    if !has_user_vol {
                        return false;
                    }
                    let is_virtual_image = diskutil_info(&c.container_reference)
                        .map(|i| i.is_disk_image() || i.writable_media == Some(false))
                        .unwrap_or(false);
                    !is_virtual_image
                })
                .map(ContainerSummary::from_apfs)
                .collect()
        })
        .unwrap_or_default();
    let volumes = list_registered_volumes_with_options(registry_path, include_breakdown_sizes)?;
    let tier1_root = config.resolve_root();
    let tier1_root_exists = tier1_root.exists();
    let daemon = daemon_status(Path::new(LAUNCH_DAEMON_PLIST_PATH));

    Ok(StatusReport {
        internal_container,
        containers,
        tier1_root: tier1_root.display().to_string(),
        tier1_root_exists,
        volumes,
        daemon,
        config: config.clone(),
    })
}

pub fn default_tier1_name() -> String {
    DEFAULT_TIER1_VOLUME_NAME.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::units::GIB;
    use tempfile::tempdir;

    #[test]
    fn parses_quota_specs() {
        assert!(matches!(QuotaSpec::parse("auto").unwrap(), QuotaSpec::Auto));
        assert!(matches!(QuotaSpec::parse("none").unwrap(), QuotaSpec::None));
        assert!(matches!(QuotaSpec::parse("off").unwrap(), QuotaSpec::None));
        assert!(matches!(
            QuotaSpec::parse("300g").unwrap(),
            QuotaSpec::Bytes(b) if b == 300 * GIB
        ));
    }

    #[test]
    fn dry_run_init_succeeds_unprivileged() {
        let dir = tempdir().unwrap();
        let reg_path = dir.path().join("registry.json");
        let opts = CreateVolumeOptions {
            name: "caisson-dryrun-test".to_string(),
            tier: VolumeTier::Tier1,
            container: None,
            on_volume: None,
            mount_point: None,
            quota: QuotaSpec::Auto,
            case_sensitive: false,
            nobrowse: false,
            dry_run: true,
        };
        let report = create_volume(&opts, &reg_path).unwrap();
        assert!(report.dry_run);
        assert!(report.diskutil_command.contains("diskutil apfs addVolume"));
        assert!(report.diskutil_command.contains("caisson-dryrun-test"));
        assert_eq!(report.initialized_dirs.len(), 3);
        assert!(!reg_path.exists());
    }

    #[test]
    fn shield_volume_rejects_system_mounts_even_in_dry_run() {
        let dir = tempdir().unwrap();
        let reg_path = dir.path().join("registry.json");
        assert!(shield_volume("/", &reg_path, None, true).is_err());
        assert!(shield_volume("/System/Volumes/Data", &reg_path, None, true).is_err());
    }

    #[test]
    fn discovers_unregistered_caisson_volume_markers() {
        let dir = tempdir().unwrap();
        let vol_a = dir.path().join("caisson");
        fs::create_dir(&vol_a).unwrap();
        let marker = VolumeMarker {
            schema_version: 1,
            managed_by: "caisson".to_string(),
            name: "caisson".to_string(),
            uuid: "11111111-2222-3333-4444-555555555555".to_string(),
            container: "disk3".to_string(),
            tier: VolumeTier::Tier1,
            created_at: Utc::now(),
        };
        marker.write_to(&vol_a).unwrap();

        let found = discover_unregistered_caisson_volumes_under(dir.path(), &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.name, "caisson");
        assert_eq!(found[0].1.uuid, marker.uuid);
    }

    #[test]
    fn adopt_volume_rejects_system_mounts_and_missing_markers() {
        let dir = tempdir().unwrap();
        let reg_path = dir.path().join("registry.json");
        assert!(adopt_volume(Path::new("/"), None, &reg_path, true).is_err());
        assert!(adopt_volume(Path::new("/System/Volumes/Data"), None, &reg_path, true).is_err());
        assert!(adopt_volume(dir.path(), None, &reg_path, true).is_err());
    }

    #[test]
    fn inspect_volume_breakdown_counts_buckets_and_optional_sizes() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("worktrees/repo-a/feat-1")).unwrap();
        fs::write(dir.path().join("worktrees/repo-a/feat-1/.git"), "gitdir: x").unwrap();
        fs::create_dir_all(dir.path().join("worktrees/repo-a/feat-2")).unwrap();
        fs::write(dir.path().join("worktrees/repo-a/feat-2/.git"), "gitdir: y").unwrap();
        // Non-git and hidden dirs must NOT be counted as worktrees.
        fs::create_dir_all(dir.path().join("worktrees/repo-a/not-a-wt")).unwrap();
        fs::create_dir_all(dir.path().join("worktrees/.hidden/fake")).unwrap();

        fs::create_dir_all(dir.path().join("t3-worktrees/repo-b/wt-1")).unwrap();
        fs::write(
            dir.path().join("t3-worktrees/repo-b/wt-1/.git"),
            "gitdir: z",
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("caches/pnpm")).unwrap();
        fs::create_dir_all(dir.path().join("caches/uv")).unwrap();
        symlink(dir.path().join("caches/uv"), dir.path().join("caches/link")).unwrap();
        fs::create_dir_all(dir.path().join("cache/repo-a")).unwrap();
        fs::create_dir_all(dir.path().join(".caisson-cache/repo-b")).unwrap();
        fs::create_dir_all(dir.path().join(".trash")).unwrap();
        fs::write(dir.path().join("caches/pnpm/blob.bin"), vec![0u8; 4096]).unwrap();

        let fast = inspect_volume_breakdown(dir.path(), false);
        let wt = fast.buckets.iter().find(|b| b.name == "worktrees").unwrap();
        assert_eq!(wt.item_count, 2);
        assert!(wt.bytes.is_none());
        let t3 = fast
            .buckets
            .iter()
            .find(|b| b.name == "t3-worktrees")
            .unwrap();
        assert_eq!(t3.item_count, 1);
        let caches = fast.buckets.iter().find(|b| b.name == "caches").unwrap();
        assert_eq!(caches.item_count, 2, "symlink child must not be counted");
        let alt_seed = fast
            .buckets
            .iter()
            .find(|b| b.name == ".caisson-cache")
            .unwrap();
        assert_eq!(alt_seed.item_count, 1);

        let sized = inspect_volume_breakdown(dir.path(), true);
        let caches_sized = sized.buckets.iter().find(|b| b.name == "caches").unwrap();
        assert!(caches_sized.bytes.unwrap_or(0) > 0);
    }
}
