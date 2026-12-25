use crate::agents::resolve_user_home;
use crate::apfs::shield::{inspect_shields, parse_mdutil_disabled, ShieldStatus};
use crate::apfs::statfs::same_volume;
use crate::apfs::volume::list_registered_volumes;
use crate::config::CaissonConfig;
use crate::daemon::launchd::{
    daemon_status, DaemonStatus, LAUNCH_DAEMON_BIN_PATH, LAUNCH_DAEMON_PLIST_PATH,
};
use crate::error::Result;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

pub const TRACKED_DAEMONS: &[&str] = &[
    "mds_stores",
    "mds",
    "mdworker_shared",
    "syspolicyd",
    "fseventsd",
    "lsd",
    "backupd",
    "XProtect",
];

pub const FSEVENTS_BLOAT_WARN_MB: f64 = 500.0;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DaemonStats {
    pub cpu_seconds: f64,
    pub cpu_minutes: f64,
    pub rss_mb: f64,
    pub procs: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SwapUsage {
    pub total_mb: f64,
    pub used_mb: f64,
    pub free_mb: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DoctorWarning {
    pub code: String,
    pub severity: String,
    pub message: String,
    pub remediation: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VolumeShieldAudit {
    pub name: String,
    pub mount_point: String,
    pub shields: ShieldStatus,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyspolicydProbe {
    pub first_exec_ms: f64,
    pub cached_exec_ms: f64,
    pub overhead_ms: f64,
    pub stalled: bool,
    pub responsible_process: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub macos_version: String,
    pub chip: String,
    pub ram_gb: f64,
    pub uptime: String,
    pub kern_maxvnodes: u64,
    pub loadavg: Vec<f64>,
    pub swap: SwapUsage,
    pub spotlight_root_status: String,
    pub spotlight_root_enabled: bool,
    pub daemons: BTreeMap<String, DaemonStats>,
    pub local_apfs_snapshots: Vec<String>,
    pub leaked_temp_mounts: Vec<String>,
    pub caisson_volumes: Vec<VolumeShieldAudit>,
    pub launch_daemon: DaemonStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_binary_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub syspolicyd_probe: Option<SyspolicydProbe>,
    pub developer_tools_hint: String,
    pub warnings: Vec<DoctorWarning>,
}

fn run_capture(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .ok()
        .map(|o| {
            let stdout = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if stdout.is_empty() {
                String::from_utf8_lossy(&o.stderr).trim().to_string()
            } else {
                stdout
            }
        })
        .unwrap_or_default()
}

/// Parse BSD `ps` cumulative CPU time (`[dd-]hh:mm:ss` or `mm:ss.cc`) into seconds.
pub fn parse_ps_seconds(raw: &str) -> f64 {
    let trimmed = raw.trim();
    let (days, rest) = if let Some((d, r)) = trimmed.split_once('-') {
        (d.parse::<f64>().unwrap_or(0.0), r)
    } else {
        (0.0, trimmed)
    };
    let parts: Vec<&str> = rest.split(':').collect();
    let secs = match parts.as_slice() {
        [m, s] => m.parse::<f64>().unwrap_or(0.0) * 60.0 + s.parse::<f64>().unwrap_or(0.0),
        [h, m, s] => {
            h.parse::<f64>().unwrap_or(0.0) * 3600.0
                + m.parse::<f64>().unwrap_or(0.0) * 60.0
                + s.parse::<f64>().unwrap_or(0.0)
        }
        _ => 0.0,
    };
    days * 86_400.0 + secs
}

/// Parse `ps -eo pid,pcpu,time,rss,comm` output into aggregated daemon stats.
pub fn parse_ps_daemons(ps_output: &str) -> BTreeMap<String, DaemonStats> {
    let mut stats: BTreeMap<String, DaemonStats> = BTreeMap::new();

    for line in ps_output.lines().skip(1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut iter = trimmed.split_whitespace();
        let _pid = match iter.next() {
            Some(v) => v,
            None => continue,
        };
        let _pcpu = match iter.next() {
            Some(v) => v,
            None => continue,
        };
        let cputime = match iter.next() {
            Some(v) => v,
            None => continue,
        };
        let rss_kb = match iter.next().and_then(|v| v.parse::<f64>().ok()) {
            Some(v) => v,
            None => continue,
        };
        let comm: Vec<&str> = iter.collect();
        if comm.is_empty() {
            continue;
        }
        let comm_joined = comm.join(" ");
        let basename = Path::new(&comm_joined)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&comm_joined);

        let matched = TRACKED_DAEMONS
            .iter()
            .find(|&&d| basename == d || (d == "XProtect" && basename.starts_with("XProtect")));
        let Some(&daemon_name) = matched else {
            continue;
        };

        let entry = stats
            .entry(daemon_name.to_string())
            .or_insert_with(|| DaemonStats {
                cpu_seconds: 0.0,
                cpu_minutes: 0.0,
                rss_mb: 0.0,
                procs: 0,
            });
        let secs = parse_ps_seconds(cputime);
        entry.cpu_seconds += secs;
        entry.rss_mb += rss_kb / 1024.0;
        entry.procs += 1;
    }

    for entry in stats.values_mut() {
        entry.cpu_seconds = round2(entry.cpu_seconds);
        entry.cpu_minutes = round2(entry.cpu_seconds / 60.0);
        entry.rss_mb = round2(entry.rss_mb);
    }

    stats
}

/// Parse `sysctl -n vm.swapusage` output (e.g. `total = 2048.00M  used = 472.62M  free = 1575.38M`).
pub fn parse_swap_usage(output: &str) -> SwapUsage {
    let parse_field = |key: &str| -> f64 {
        let needle = format!("{key} =");
        let Some(idx) = output.find(&needle) else {
            return 0.0;
        };
        let after = output[idx + needle.len()..].trim_start();
        let token = after.split_whitespace().next().unwrap_or("");
        parse_mb_token(token)
    };
    SwapUsage {
        total_mb: round1(parse_field("total")),
        used_mb: round1(parse_field("used")),
        free_mb: round1(parse_field("free")),
    }
}

fn parse_mb_token(token: &str) -> f64 {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    let last = trimmed.chars().last().unwrap_or(' ');
    let (num_str, mult) = match last {
        'M' | 'm' => (&trimmed[..trimmed.len() - 1], 1.0),
        'G' | 'g' => (&trimmed[..trimmed.len() - 1], 1024.0),
        'T' | 't' => (&trimmed[..trimmed.len() - 1], 1024.0 * 1024.0),
        'K' | 'k' => (&trimmed[..trimmed.len() - 1], 1.0 / 1024.0),
        _ => (trimmed, 1.0),
    };
    num_str.parse::<f64>().unwrap_or(0.0) * mult
}

/// Parse `sysctl -n vm.loadavg` output (e.g. `{ 2.30 2.06 2.02 }`).
pub fn parse_loadavg(output: &str) -> Vec<f64> {
    output
        .split(|c: char| c.is_whitespace() || c == '{' || c == '}')
        .filter_map(|tok| tok.parse::<f64>().ok())
        .take(3)
        .collect()
}

/// Parse `tmutil listlocalsnapshots /` output into snapshot names.
pub fn parse_local_snapshots(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty() && !line.starts_with("Snapshots for disk") && !line.ends_with(':')
        })
        .map(ToString::to_string)
        .collect()
}

/// Detect leaked ephemeral DMG / test mounts under `/var/folders/`.
pub fn parse_leaked_temp_mounts(mount_output: &str) -> Vec<String> {
    mount_output
        .lines()
        .filter(|line| {
            if !line.contains("/var/folders/") {
                return false;
            }
            let lower = line.to_ascii_lowercase();
            lower.contains("dmg") || lower.contains("test")
        })
        .map(|s| s.trim().to_string())
        .collect()
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Collect a complete live read-only macOS diagnostic audit.
pub fn run_doctor(registry_path: &Path, config: &CaissonConfig) -> Result<DoctorReport> {
    let macos_version = run_capture("sw_vers", &["-productVersion"]);
    let chip = run_capture("sysctl", &["-n", "machdep.cpu.brand_string"]);
    let memsize_bytes: u64 = run_capture("sysctl", &["-n", "hw.memsize"])
        .parse()
        .unwrap_or(0);
    let ram_gb = round1(memsize_bytes as f64 / (1024.0_f64.powi(3)));
    let uptime = run_capture("uptime", &[]);
    let kern_maxvnodes: u64 = run_capture("sysctl", &["-n", "kern.maxvnodes"])
        .parse()
        .unwrap_or(0);
    let loadavg = parse_loadavg(&run_capture("sysctl", &["-n", "vm.loadavg"]));
    let swap = parse_swap_usage(&run_capture("sysctl", &["-n", "vm.swapusage"]));

    let spotlight_raw = run_capture("mdutil", &["-s", "/"]);
    let spotlight_root_enabled = !parse_mdutil_disabled(&spotlight_raw);
    let spotlight_root_status = spotlight_raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");

    let ps_out = run_capture("ps", &["-eo", "pid,pcpu,time,rss,comm"]);
    let daemons = parse_ps_daemons(&ps_out);

    let snapshots_raw = run_capture("tmutil", &["listlocalsnapshots", "/"]);
    let local_apfs_snapshots = parse_local_snapshots(&snapshots_raw);

    let mount_raw = run_capture("mount", &[]);
    let leaked_temp_mounts = parse_leaked_temp_mounts(&mount_raw);

    let mut caisson_volumes = Vec::new();
    if let Ok(vols) = list_registered_volumes(registry_path) {
        for v in vols {
            caisson_volumes.push(VolumeShieldAudit {
                name: v.name,
                mount_point: v.mount_point,
                shields: v.shields,
            });
        }
    }
    let tier1_root = config.resolve_root();
    if tier1_root.exists()
        && !caisson_volumes
            .iter()
            .any(|v| Path::new(&v.mount_point) == tier1_root.as_path())
    {
        caisson_volumes.push(VolumeShieldAudit {
            name: "tier1-root".to_string(),
            mount_point: tier1_root.display().to_string(),
            shields: inspect_shields(&tier1_root),
        });
    }

    let launch_daemon = daemon_status(Path::new(LAUNCH_DAEMON_PLIST_PATH));
    let daemon_binary_version = inspect_daemon_binary_version(&launch_daemon);
    let syspolicyd_probe = probe_syspolicyd_exec_latency();
    let developer_tools_hint = "Ensure your terminal/IDE is authorized in System Settings -> Privacy & Security -> Developer Tools (or run `spctl developer-mode enable-terminal`) to reduce syspolicyd/XProtect scanning overhead on freshly compiled local binaries.".to_string();

    let mut warnings = Vec::new();

    if let Some(fs_stats) = daemons.get("fseventsd") {
        if fs_stats.rss_mb > FSEVENTS_BLOAT_WARN_MB {
            warnings.push(DoctorWarning {
                code: "FSEVENTS_BLOAT".to_string(),
                severity: "warn".to_string(),
                message: format!(
                    "fseventsd resident memory is {:.1} MB (exceeds {:.0} MB threshold)",
                    fs_stats.rss_mb, FSEVENTS_BLOAT_WARN_MB
                ),
                remediation: "Move heavy builds/worktrees onto a Caisson sibling APFS volume with `.fseventsd/no_log` (`sudo caisson init`).".to_string(),
            });
        }
    }

    if swap.used_mb >= 1024.0 {
        warnings.push(DoctorWarning {
            code: "HIGH_SWAP".to_string(),
            severity: "warn".to_string(),
            message: format!(
                "System swap usage is {:.1} MB / {:.1} MB",
                swap.used_mb, swap.total_mb
            ),
            remediation:
                "Check daemon RSS bloat (`fseventsd`, `mds_stores`) or reduce parallel linker jobs."
                    .to_string(),
        });
    }

    if !leaked_temp_mounts.is_empty() {
        warnings.push(DoctorWarning {
            code: "LEAKED_TEMP_MOUNTS".to_string(),
            severity: "warn".to_string(),
            message: format!(
                "Found {} orphaned temporary DMG/test mount(s) under /var/folders/",
                leaked_temp_mounts.len()
            ),
            remediation: "Detach stale disk images with `hdiutil detach <mountpoint>`.".to_string(),
        });
    }

    if !local_apfs_snapshots.is_empty() {
        warnings.push(DoctorWarning {
            code: "LOCAL_APFS_SNAPSHOTS".to_string(),
            severity: "info".to_string(),
            message: format!(
                "Found {} local APFS snapshot(s) on / which can pin deleted build artifacts",
                local_apfs_snapshots.len()
            ),
            remediation: "Use a Time-Machine-excluded Caisson volume (`sudo caisson init`) for builds and worktrees.".to_string(),
        });
    }

    if caisson_volumes.is_empty() && spotlight_root_enabled {
        warnings.push(DoctorWarning {
            code: "NO_SHIELDED_VOLUME".to_string(),
            severity: "info".to_string(),
            message: "No Caisson-shielded APFS volume detected and Spotlight indexing is enabled on /".to_string(),
            remediation: "Run `sudo caisson init` once to create a shielded `/Volumes/caisson` workspace volume.".to_string(),
        });
    }

    if let Some(t3_warning) = detect_unshielded_t3_worktrees(&resolve_user_home(), &caisson_volumes)
    {
        warnings.push(t3_warning);
    }

    if let Some(cache_warning) = check_unshielded_package_caches(&caisson_volumes, config) {
        warnings.push(cache_warning);
    }

    if let Some(ml_warning) = check_unshielded_ml_model_caches(&caisson_volumes) {
        warnings.push(ml_warning);
    }

    if let Some(unmanaged_warning) = detect_unmanaged_worktree_entries_in(&config.resolve_root()) {
        warnings.push(unmanaged_warning);
    }

    if let Some(clone_warning) = detect_orphaned_code_sign_clones() {
        warnings.push(clone_warning);
    }

    if let Some(ref daemon_ver) = daemon_binary_version {
        let cli_ver = env!("CARGO_PKG_VERSION");
        if daemon_ver != cli_ver {
            warnings.push(DoctorWarning {
                code: "STALE_DAEMON_BINARY".to_string(),
                severity: "warn".to_string(),
                message: format!(
                    "Installed LaunchDaemon binary ({}) is v{}, while the running CLI is v{}",
                    LAUNCH_DAEMON_BIN_PATH, daemon_ver, cli_ver
                ),
                remediation:
                    "Refresh the LaunchDaemon binary and plist with `sudo caisson daemon install`."
                        .to_string(),
            });
        }
    }

    if let Some(ref probe) = syspolicyd_probe {
        if probe.stalled {
            let proc_desc = probe
                .responsible_process
                .as_deref()
                .map(|p| format!(" (responsible ancestor: `{}`)", p))
                .unwrap_or_default();
            warnings.push(DoctorWarning {
                code: "SYSPOLICYD_EXEC_TAX".to_string(),
                severity: "warn".to_string(),
                message: format!(
                    "First execution of freshly compiled binaries is stalling by +{:.1} ms ({:.1} ms 1st exec vs {:.1} ms cached) due to macOS syspolicyd/XProtect scanning{}",
                    probe.overhead_ms, probe.first_exec_ms, probe.cached_exec_ms, proc_desc
                ),
                remediation: "Enable Developer Tools for your terminal/IDE in System Settings -> Privacy & Security -> Developer Tools (note: standalone background daemons launched outside the .app bundle do not inherit the .app exemption).".to_string(),
            });
        }
    }

    for vol in &caisson_volumes {
        if !vol.shields.all_healthy {
            let fsevents_label = if vol.shields.fseventsd_no_log {
                "true"
            } else if vol.shields.fseventsd_no_log_unverified {
                "root-only"
            } else {
                "false"
            };
            warnings.push(DoctorWarning {
                code: "DEGRADED_SHIELDS".to_string(),
                severity: "warn".to_string(),
                message: format!(
                    "Volume '{}' ({}) has incomplete daemon shields (noatime={}, spotlight_off={}, fseventsd_no_log={}, tm_excluded={})",
                    vol.name,
                    vol.mount_point,
                    vol.shields.noatime,
                    vol.shields.spotlight_disabled,
                    fsevents_label,
                    vol.shields.tm_excluded
                ),
                remediation: format!("Re-apply shields with `sudo caisson vol shield {}`.", vol.name),
            });
        }
    }

    Ok(DoctorReport {
        macos_version,
        chip,
        ram_gb,
        uptime,
        kern_maxvnodes,
        loadavg,
        swap,
        spotlight_root_status,
        spotlight_root_enabled,
        daemons,
        local_apfs_snapshots,
        leaked_temp_mounts,
        caisson_volumes,
        launch_daemon,
        daemon_binary_version,
        syspolicyd_probe,
        developer_tools_hint,
        warnings,
    })
}

/// Inspect the installed LaunchDaemon binary's version (read-only, zero sudo).
pub fn inspect_daemon_binary_version(daemon: &DaemonStatus) -> Option<String> {
    if !daemon.installed {
        return None;
    }
    let bin_path = daemon
        .program_arguments
        .first()
        .map(String::as_str)
        .unwrap_or(LAUNCH_DAEMON_BIN_PATH);
    if !Path::new(bin_path).is_file() {
        return None;
    }
    let out = Command::new(bin_path).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    // Expected format: `caisson 0.1.5`
    raw.split_whitespace().nth(1).map(ToString::to_string)
}

/// Walk the current process ancestor chain to identify the top-level process under `launchd` (`ppid == 1`).
fn detect_responsible_process() -> Option<String> {
    let mut pid = std::process::id();
    let mut top_comm: Option<String> = None;
    for _ in 0..16 {
        let out = Command::new("ps")
            .args(["-o", "ppid=,comm=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if line.is_empty() {
            break;
        }
        let mut parts = line.split_whitespace();
        let ppid: u32 = parts.next()?.parse().ok()?;
        let comm = parts.collect::<Vec<_>>().join(" ");
        if !comm.is_empty() {
            top_comm = Some(comm);
        }
        if ppid <= 1 || ppid == pid {
            break;
        }
        pid = ppid;
    }
    top_comm
}

/// Measure real `syspolicyd` / `XProtect` first-exec overhead in the current shell/IDE/agent host
/// by compiling two tiny `int main(void){return 0;}` binaries (using binary #2 to avoid cold dyld
/// cache noise) and comparing 1st exec vs 2nd cached exec latency.
pub fn probe_syspolicyd_exec_latency() -> Option<SyspolicydProbe> {
    if cfg!(test) {
        return None;
    }
    struct ProbeDirGuard(std::path::PathBuf);
    impl Drop for ProbeDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let dir_path =
        std::env::temp_dir().join(format!("caisson-exec-probe-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir_path).ok()?;
    let _guard = ProbeDirGuard(dir_path.clone());
    let src = dir_path.join("probe.c");
    fs::write(&src, "int main(void) { return 0; }\n").ok()?;

    // Binary 1 warms up dyld / temp-dir caches; binary 2 measures true steady-state syspolicyd scan.
    let bin1 = dir_path.join("p1");
    let bin2 = dir_path.join("p2");
    for bin in [&bin1, &bin2] {
        let status = Command::new("cc")
            .args(["-O0", src.to_str()?, "-o", bin.to_str()?])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        if !status.success() {
            return None;
        }
    }
    let _ = Command::new(&bin1).status().ok()?;

    let t0 = Instant::now();
    let s1 = Command::new(&bin2).status().ok()?;
    let first_ms = t0.elapsed().as_secs_f64() * 1000.0;
    if !s1.success() {
        return None;
    }

    let t1 = Instant::now();
    let s2 = Command::new(&bin2).status().ok()?;
    let cached_ms = t1.elapsed().as_secs_f64() * 1000.0;
    if !s2.success() {
        return None;
    }

    let overhead_ms = (first_ms - cached_ms).max(0.0);
    let stalled = overhead_ms >= 30.0;
    let responsible_process = if stalled {
        detect_responsible_process()
    } else {
        None
    };

    Some(SyspolicydProbe {
        first_exec_ms: round1(first_ms),
        cached_exec_ms: round1(cached_ms),
        overhead_ms: round1(overhead_ms),
        stalled,
        responsible_process,
    })
}

use crate::t3::{recommend_t3_worktrees_path, resolve_t3_worktrees_dir};

/// Emit an informational finding if T3 Code's active worktrees directory does not reside on a
/// mounted, healthy Caisson-shielded APFS volume.
pub fn detect_unshielded_t3_worktrees(
    home: &Path,
    caisson_volumes: &[VolumeShieldAudit],
) -> Option<DoctorWarning> {
    let t3_dir = resolve_t3_worktrees_dir(home)?;
    let resolved = fs::canonicalize(&t3_dir).unwrap_or_else(|_| t3_dir.clone());

    let on_caisson_volume = caisson_volumes.iter().any(|v| {
        let mp = Path::new(&v.mount_point);
        v.shields.mounted
            && v.shields.all_healthy
            && mp.exists()
            && same_volume(&resolved, mp).unwrap_or(false)
    });
    if on_caisson_volume {
        return None;
    }

    if let Some(degraded_vol) = caisson_volumes.iter().find(|v| {
        let mp = Path::new(&v.mount_point);
        v.shields.mounted
            && !v.shields.all_healthy
            && mp.exists()
            && same_volume(&resolved, mp).unwrap_or(false)
    }) {
        return Some(DoctorWarning {
            code: "UNSHIELDED_T3_WORKTREES".to_string(),
            severity: "info".to_string(),
            message: format!(
                "T3 Code worktrees directory ({}) resides on Caisson volume '{}' whose shields are degraded",
                t3_dir.display(),
                degraded_vol.name
            ),
            remediation: format!(
                "Re-apply shields with `sudo caisson vol shield {}`.",
                degraded_vol.name
            ),
        });
    }

    let on_root = same_volume(&resolved, Path::new("/")).unwrap_or(false);
    let vol_desc = if on_root {
        "the unshielded root volume /"
    } else {
        "an unshielded volume (not managed by Caisson)"
    };

    let healthy_mounts: Vec<&str> = caisson_volumes
        .iter()
        .filter(|v| v.shields.all_healthy)
        .map(|v| v.mount_point.as_str())
        .collect();
    let suggested = recommend_t3_worktrees_path(&healthy_mounts);

    Some(DoctorWarning {
        code: "UNSHIELDED_T3_WORKTREES".to_string(),
        severity: "info".to_string(),
        message: format!(
            "T3 Code worktrees directory ({}) resides on {vol_desc}",
            t3_dir.display()
        ),
        remediation: format!(
            "Open T3 Code -> Settings -> Worktrees -> Worktree location and set it to `{}` (or run `caisson t3 setup`), then in Settings -> Projects -> Actions add `caisson wt hydrate` with \"Run automatically on worktree creation\" and \"Wait for it to finish before the agent starts\" enabled.",
            suggested.display()
        ),
    })
}

fn check_unshielded_package_caches(
    caisson_volumes: &[VolumeShieldAudit],
    config: &CaissonConfig,
) -> Option<DoctorWarning> {
    if !caisson_volumes.iter().any(|v| v.shields.all_healthy) {
        return None;
    }
    let home = resolve_user_home();
    let report = crate::cache::inspect_caches(&home, config, None, false, true);
    let unshielded: Vec<String> = report
        .tools
        .iter()
        .filter(|t| {
            t.category == crate::cache::CacheCategory::PackageBuild
                && t.detected
                && !t.active_on_caisson
                && !t.legacy_paths_on_root.is_empty()
        })
        .map(|t| t.id.clone())
        .collect();
    if unshielded.is_empty() {
        return None;
    }
    Some(DoctorWarning {
        code: "UNSHIELDED_PACKAGE_CACHES".to_string(),
        severity: "info".to_string(),
        message: format!(
            "Detected package/build cache(s) on unshielded startup volume ({})",
            unshielded.join(", ")
        ),
        remediation: "Run `caisson cache setup` to redirect concurrency-safe caches onto your Caisson volume (zero sudo; works with terminals and GUI/agent apps).".to_string(),
    })
}

const UNSHIELDED_ML_MODEL_WARN_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Detect multi-GB local AI model caches (`~/.cache/huggingface`, `~/.ollama/models`,
/// `~/.lmstudio/models`) residing on the unshielded startup volume `/` where Time Machine local
/// snapshots can pin deleted checkpoints and Spotlight can churn on multi-GB shards.
fn check_unshielded_ml_model_caches(
    caisson_volumes: &[VolumeShieldAudit],
) -> Option<DoctorWarning> {
    let home = resolve_user_home();
    let has_healthy_volume = caisson_volumes.iter().any(|v| v.shields.all_healthy);
    detect_unshielded_ml_model_caches_in(
        &home,
        UNSHIELDED_ML_MODEL_WARN_BYTES,
        has_healthy_volume,
        true,
    )
}

fn detect_unshielded_ml_model_caches_in(
    home: &Path,
    min_bytes: u64,
    has_healthy_volume: bool,
    require_startup_mount: bool,
) -> Option<DoctorWarning> {
    const CANDIDATES: &[(&str, &str)] = &[
        ("huggingface", ".cache/huggingface"),
        ("ollama", ".ollama/models"),
        ("lmstudio", ".lmstudio/models"),
        ("lmstudio", ".cache/lm-studio/models"),
    ];

    let mut per_tool_bytes: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut seen_canonical: std::collections::HashSet<std::path::PathBuf> =
        std::collections::HashSet::new();
    for (tool, rel) in CANDIDATES {
        let path = home.join(rel);
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let resolved = fs::canonicalize(&path).unwrap_or(path);
        if !seen_canonical.insert(resolved.clone()) {
            continue;
        }
        if require_startup_mount {
            let on_startup = crate::apfs::statfs::statfs_path(&resolved)
                .map(|st| crate::cache::is_startup_volume_mount(&st.mount_point))
                .unwrap_or(false);
            if !on_startup {
                continue;
            }
        }
        if let Some(sz) = crate::cache::dir_size_bytes(&resolved) {
            if sz > 0 {
                let entry = per_tool_bytes.entry(tool).or_insert(0);
                *entry = entry.saturating_add(sz);
            }
        }
    }

    let total_bytes: u64 = per_tool_bytes.values().copied().sum();
    if total_bytes < min_bytes {
        return None;
    }

    let summary: Vec<String> = per_tool_bytes
        .iter()
        .map(|(tool, bytes)| format!("{tool}: {}", crate::units::format_bytes(*bytes)))
        .collect();

    let mut steps: Vec<&str> = Vec::new();
    if !has_healthy_volume {
        steps.push("run `caisson setup` to create a shielded `/Volumes/caisson` volume");
    }
    if per_tool_bytes.contains_key("huggingface") {
        steps.push("run `caisson cache setup huggingface` (`HF_HOME`)");
    }
    if per_tool_bytes.contains_key("ollama") {
        steps.push(
            "run `caisson cache setup ollama` for CLI or symlink `~/.ollama/models` for Ollama.app",
        );
    }
    if per_tool_bytes.contains_key("lmstudio") {
        steps.push(
            "point LM Studio -> My Models -> Models Directory to `/Volumes/caisson/llm/models`",
        );
    }

    Some(DoctorWarning {
        code: "UNSHIELDED_ML_MODEL_CACHES".to_string(),
        severity: "info".to_string(),
        message: format!(
            "Found {} of local AI model weights on unshielded startup volume / ({})",
            crate::units::format_bytes(total_bytes),
            summary.join(", ")
        ),
        remediation: format!(
            "Move replaceable model caches onto a Time-Machine-excluded Caisson volume to avoid local-snapshot ghost storage and Spotlight churn: {} (see docs/LOCAL_AI.md).",
            steps.join("; ")
        ),
    })
}

/// Detect non-worktree directories sitting under `<caisson_root>/worktrees/` (folders lacking a
/// linked-worktree `.git` pointer file, or standalone full `.git/` clones). Caisson ignores these
/// during quota counting and pruning, and `doctor` surfaces them for operator visibility.
fn detect_unmanaged_worktree_entries_in(caisson_root: &Path) -> Option<DoctorWarning> {
    let worktrees_base = caisson_root.join("worktrees");
    let base_meta = fs::symlink_metadata(&worktrees_base).ok()?;
    if base_meta.file_type().is_symlink() || !base_meta.is_dir() {
        return None;
    }

    let mut unmanaged: Vec<String> = Vec::new();
    let entries = fs::read_dir(&worktrees_base).ok()?;
    for top in entries.flatten() {
        let top_name = top.file_name().to_string_lossy().into_owned();
        if top_name.starts_with('.') {
            continue;
        }
        let top_path = top.path();
        let Ok(top_meta) = fs::symlink_metadata(&top_path) else {
            continue;
        };
        if top_meta.file_type().is_symlink() || !top_meta.is_dir() {
            continue;
        }

        if crate::worktree::git::has_dot_git_entry(&top_path) {
            // Valid flat linked worktree -> managed; full `.git/` repo or symlinked `.git` -> unmanaged.
            if !crate::worktree::git::is_linked_worktree_root(&top_path) {
                unmanaged.push(top_name);
            }
            continue;
        }

        let Ok(children) = fs::read_dir(&top_path) else {
            continue;
        };
        let mut has_linked_wt = false;
        let mut stray_children: Vec<String> = Vec::new();
        let mut has_any_entry = false;

        for child in children.flatten() {
            has_any_entry = true;
            let child_name = child.file_name().to_string_lossy().into_owned();
            if child_name.starts_with('.') {
                continue;
            }
            let child_path = child.path();
            let Ok(child_meta) = fs::symlink_metadata(&child_path) else {
                continue;
            };
            if child_meta.file_type().is_symlink() || !child_meta.is_dir() {
                continue;
            }
            if crate::worktree::git::is_linked_worktree_root(&child_path) {
                has_linked_wt = true;
            } else {
                stray_children.push(format!("{top_name}/{child_name}"));
            }
        }

        if has_linked_wt {
            unmanaged.extend(stray_children);
        } else if has_any_entry {
            // Non-empty top-level folder under `worktrees/` containing no linked worktrees at all.
            unmanaged.push(top_name);
        }
    }

    if unmanaged.is_empty() {
        return None;
    }
    unmanaged.sort();
    let total = unmanaged.len();
    let preview = if total <= 5 {
        unmanaged.join(", ")
    } else {
        format!("{} (+{} more)", unmanaged[..5].join(", "), total - 5)
    };

    Some(DoctorWarning {
        code: "UNMANAGED_WORKTREE_ENTRIES".to_string(),
        severity: "info".to_string(),
        message: format!(
            "Found {total} non-worktree folder(s) under {} ({preview})",
            worktrees_base.display()
        ),
        remediation: "Caisson ignores folders without a linked-worktree `.git` file (they are excluded from quota counts and `wt prune`). Move them out of `worktrees/` if they are general directories or full clones.".to_string(),
    })
}

/// Detect stale (>24h) Chromium/Electron `*.code_sign_clone` bundles orphaned under the current
/// user's Darwin `/var/folders/<xx>/<yy>/X/` directory (e.g. left behind after killed test runs).
fn detect_orphaned_code_sign_clones() -> Option<DoctorWarning> {
    let tmpdir = std::env::var_os("TMPDIR")?;
    let x_dir = Path::new(&tmpdir).parent()?.join("X");
    detect_orphaned_code_sign_clones_in(
        &x_dir,
        std::time::SystemTime::now(),
        std::time::Duration::from_secs(24 * 3600),
    )
}

fn detect_orphaned_code_sign_clones_in(
    x_dir: &Path,
    now: std::time::SystemTime,
    min_age: std::time::Duration,
) -> Option<DoctorWarning> {
    let entries = fs::read_dir(x_dir).ok()?;
    let mut stale_count: usize = 0;
    let mut stale_bytes: u64 = 0;
    let mut bundles: Vec<String> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".code_sign_clone") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let Ok(sub_entries) = fs::read_dir(&path) else {
            continue;
        };
        let mut bundle_stale = 0usize;
        for sub in sub_entries.flatten() {
            let sub_path = sub.path();
            let Ok(sub_meta) = fs::symlink_metadata(&sub_path) else {
                continue;
            };
            if sub_meta.file_type().is_symlink() || !sub_meta.is_dir() {
                continue;
            }
            let age = sub_meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .unwrap_or_default();
            if age >= min_age {
                bundle_stale += 1;
                stale_count += 1;
                if let Some(sz) = crate::cache::dir_size_bytes(&sub_path) {
                    stale_bytes = stale_bytes.saturating_add(sz);
                }
            }
        }
        if bundle_stale > 0 {
            bundles.push(format!("{name} ({bundle_stale})"));
        }
    }

    // Only alert when multiple stale clones accumulate (>= 3) so a single active/recent browser
    // never triggers noise.
    if stale_count < 3 {
        return None;
    }

    bundles.sort();
    Some(DoctorWarning {
        code: "ORPHANED_CODE_SIGN_CLONES".to_string(),
        severity: "info".to_string(),
        message: format!(
            "Found {} stale (>24h) browser code_sign_clone dir(s) (~{}) under {}: {}",
            stale_count,
            crate::units::format_bytes(stale_bytes),
            x_dir.display(),
            bundles.join(", ")
        ),
        remediation: format!(
            "When the browser is not running, remove stale entries older than 24h under `{}` (`find '{}' -maxdepth 2 -mindepth 2 -mtime +1`) to reclaim SSD space.",
            x_dir.display(),
            x_dir.display()
        ),
    })
}

/// Render a crisp human-readable terminal summary of `DoctorReport`.
pub fn format_doctor_human(report: &DoctorReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "System:     macOS {} | {} | {:.1} GB RAM\n",
        report.macos_version, report.chip, report.ram_gb
    ));
    out.push_str(&format!("Uptime:     {}\n", report.uptime));
    out.push_str(&format!(
        "Load avg:   {}\n",
        report
            .loadavg
            .iter()
            .map(|v| format!("{v:.2}"))
            .collect::<Vec<_>>()
            .join(" ")
    ));
    out.push_str(&format!(
        "Vnodes:     kern.maxvnodes = {}\n",
        report.kern_maxvnodes
    ));
    out.push_str(&format!(
        "Swap:       {:.1} MB used / {:.1} MB total ({:.1} MB free)\n",
        report.swap.used_mb, report.swap.total_mb, report.swap.free_mb
    ));
    out.push_str(&format!(
        "Spotlight:  {}\n",
        if report.spotlight_root_status.is_empty() {
            "unknown"
        } else {
            &report.spotlight_root_status
        }
    ));
    out.push_str(&format!(
        "Snapshots:  {} local APFS snapshot(s) on /\n",
        report.local_apfs_snapshots.len()
    ));
    out.push_str(&format!(
        "Temp DMGs:  {} leaked mount(s) under /var/folders/\n",
        report.leaked_temp_mounts.len()
    ));
    out.push_str(&format!(
        "Daemon:     {} (installed={}, loaded={})\n",
        report.launch_daemon.label, report.launch_daemon.installed, report.launch_daemon.loaded
    ));

    out.push_str("\nDaemon Cumulative CPU & RSS:\n");
    let mut sorted: Vec<(&String, &DaemonStats)> = report.daemons.iter().collect();
    sorted.sort_by(|a, b| {
        b.1.cpu_seconds
            .partial_cmp(&a.1.cpu_seconds)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for (name, s) in sorted {
        let bloat_flag = if name == "fseventsd" && s.rss_mb > FSEVENTS_BLOAT_WARN_MB {
            " [BLOAT]"
        } else {
            ""
        };
        out.push_str(&format!(
            "  {name:<18} {:8.2} min ({:5.2} h) | {:7.1} MB RSS | {} proc(s){bloat_flag}\n",
            s.cpu_minutes,
            s.cpu_minutes / 60.0,
            s.rss_mb,
            s.procs
        ));
    }

    if !report.caisson_volumes.is_empty() {
        out.push_str("\nCaisson Volume Shields:\n");
        for v in &report.caisson_volumes {
            let state = if v.shields.all_healthy {
                "HEALTHY"
            } else {
                "DEGRADED"
            };
            let fsevents_label = if v.shields.fseventsd_no_log {
                "true"
            } else if v.shields.fseventsd_no_log_unverified {
                "root-only"
            } else {
                "false"
            };
            out.push_str(&format!(
                "  {:<18} {} [{}] (noatime={}, spotlight_off={}, fseventsd_no_log={}, tm_excluded={})\n",
                v.name,
                v.mount_point,
                state,
                v.shields.noatime,
                v.shields.spotlight_disabled,
                fsevents_label,
                v.shields.tm_excluded
            ));
        }
    }

    if let Some(ref probe) = report.syspolicyd_probe {
        let state = if probe.stalled { "STALLED" } else { "OK" };
        out.push_str(&format!(
            "\nExec Probe: [{state}] fresh binary {:.1} ms vs {:.1} ms cached (+{:.1} ms syspolicyd)\n",
            probe.first_exec_ms, probe.cached_exec_ms, probe.overhead_ms
        ));
    }

    if !report.warnings.is_empty() {
        out.push_str("\nFindings:\n");
        for w in &report.warnings {
            out.push_str(&format!(
                "  [{}] {}: {}\n      -> {}\n",
                w.severity.to_ascii_uppercase(),
                w.code,
                w.message,
                w.remediation
            ));
        }
    }

    out.push_str(&format!(
        "\nDeveloper Tools: {}\n",
        report.developer_tools_hint
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ps_time_formats() {
        assert!((parse_ps_seconds("0:12.34") - 12.34).abs() < 1e-6);
        assert!((parse_ps_seconds("15:30.50") - 930.5).abs() < 1e-6);
        assert!((parse_ps_seconds("2:05:10") - 7510.0).abs() < 1e-6);
        assert!((parse_ps_seconds("1-01:00:00") - 90_000.0).abs() < 1e-6);
    }

    #[test]
    fn parses_ps_daemons_and_xprotect_prefix() {
        let sample = "\
  PID  %CPU      TIME    RSS COMM
  101   0.5   1:30.00 102400 /System/Library/Frameworks/CoreServices.framework/mds_stores
  102   0.0  10:00.00 614400 /System/Library/Frameworks/CoreServices.framework/fseventsd
  103   0.0   0:05.00  20480 /Library/Apple/XProtectRemediatorSnowdrift
  104   0.0   0:10.00  10240 /Library/Apple/XProtectPluginService
  105   0.0   0:01.00   4096 /bin/zsh
";
        let stats = parse_ps_daemons(sample);
        assert_eq!(stats["mds_stores"].cpu_seconds, 90.0);
        assert_eq!(stats["mds_stores"].rss_mb, 100.0);
        assert_eq!(stats["fseventsd"].rss_mb, 600.0);
        assert!(stats["fseventsd"].rss_mb > FSEVENTS_BLOAT_WARN_MB);
        assert_eq!(stats["XProtect"].procs, 2);
        assert_eq!(stats["XProtect"].cpu_seconds, 15.0);
        assert!(!stats.contains_key("zsh"));
    }

    #[test]
    fn parses_swap_loadavg_snapshots_and_leaked_mounts() {
        let swap = parse_swap_usage("total = 4096.00M  used = 1.50G  free = 2560.00M  (encrypted)");
        assert_eq!(swap.total_mb, 4096.0);
        assert_eq!(swap.used_mb, 1536.0);
        assert_eq!(swap.free_mb, 2560.0);

        let load = parse_loadavg("{ 2.30 2.06 2.02 }");
        assert_eq!(load, vec![2.30, 2.06, 2.02]);

        let snaps = parse_local_snapshots(
            "Snapshots for disk /:\ncom.apple.TimeMachine.2026-11-26-120000.local\ncom.apple.os.update-abc\n",
        );
        assert_eq!(snaps.len(), 2);

        let leaked = parse_leaked_temp_mounts(
            "/dev/disk3s5 on /System/Volumes/Data (apfs)\n\
             /dev/disk9s1 on /var/folders/xx/yy/T/test-fixture.dmg.mount (apfs)\n\
             /dev/disk10s1 on /Volumes/caisson (apfs, noatime)\n",
        );
        assert_eq!(leaked.len(), 1);
        assert!(leaked[0].contains("test-fixture.dmg.mount"));
    }

    #[test]
    fn detects_unshielded_t3_worktrees_and_reads_settings_override() {
        let dir = tempfile::tempdir().unwrap();
        assert!(detect_unshielded_t3_worktrees(dir.path(), &[]).is_none());

        fs::create_dir_all(dir.path().join(".t3/worktrees")).unwrap();
        let finding = detect_unshielded_t3_worktrees(dir.path(), &[]).unwrap();
        assert_eq!(finding.code, "UNSHIELDED_T3_WORKTREES");
        assert_eq!(finding.severity, "info");
        assert!(finding.remediation.contains("Settings -> Worktrees"));
        assert!(finding.remediation.contains("caisson t3 setup"));
        assert!(finding.remediation.contains("caisson wt hydrate"));

        // Explicit `worktreesDirectory` in settings.json overrides the default path.
        let custom = dir.path().join("custom-t3-wt");
        fs::create_dir_all(&custom).unwrap();
        fs::create_dir_all(dir.path().join(".t3/userdata")).unwrap();
        fs::write(
            dir.path().join(".t3/userdata/settings.json"),
            format!(r#"{{"worktreesDirectory": "{}"}}"#, custom.display()),
        )
        .unwrap();
        assert_eq!(resolve_t3_worktrees_dir(dir.path()), Some(custom.clone()));

        // When the configured dir resides on a healthy mounted Caisson volume, no warning is emitted.
        let mut healthy_shields = inspect_shields(&custom);
        healthy_shields.mounted = true;
        healthy_shields.all_healthy = true;
        let fake_vol = VolumeShieldAudit {
            name: "caisson".to_string(),
            mount_point: custom.display().to_string(),
            shields: healthy_shields,
        };
        assert!(detect_unshielded_t3_worktrees(dir.path(), &[fake_vol]).is_none());

        // An unhealthy Caisson volume must NOT suppress the warning, and must report degraded shields
        // rather than claiming the volume is unmanaged.
        let mut degraded_shields = inspect_shields(&custom);
        degraded_shields.mounted = true;
        degraded_shields.all_healthy = false;
        let bad_vol = VolumeShieldAudit {
            name: "caisson".to_string(),
            mount_point: custom.display().to_string(),
            shields: degraded_shields,
        };
        let deg_finding = detect_unshielded_t3_worktrees(dir.path(), &[bad_vol]).unwrap();
        assert!(deg_finding.message.contains("shields are degraded"));
        assert!(deg_finding
            .remediation
            .contains("sudo caisson vol shield caisson"));
    }

    #[test]
    fn detects_orphaned_code_sign_clones_above_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let x_dir = dir.path().join("X");
        let bundle = x_dir.join("com.example.Browser.code_sign_clone");
        fs::create_dir_all(&bundle).unwrap();

        // Fewer than 3 stale entries -> no warning.
        for i in 0..2 {
            let p = bundle.join(format!("code_sign_clone.{i}"));
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("bin"), vec![0u8; 4096]).unwrap();
        }
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(48 * 3600);
        assert!(detect_orphaned_code_sign_clones_in(
            &x_dir,
            future,
            std::time::Duration::from_secs(24 * 3600)
        )
        .is_none());

        // 3 stale entries -> emits ORPHANED_CODE_SIGN_CLONES.
        let p3 = bundle.join("code_sign_clone.2");
        fs::create_dir_all(&p3).unwrap();
        fs::write(p3.join("bin"), vec![0u8; 4096]).unwrap();
        let warn = detect_orphaned_code_sign_clones_in(
            &x_dir,
            future,
            std::time::Duration::from_secs(24 * 3600),
        )
        .unwrap();
        assert_eq!(warn.code, "ORPHANED_CODE_SIGN_CLONES");
        assert!(warn.message.contains("3 stale"));
        assert!(warn.message.contains("com.example.Browser.code_sign_clone"));

        // Fresh entries (0s old) must not trigger.
        assert!(detect_orphaned_code_sign_clones_in(
            &x_dir,
            std::time::SystemTime::now(),
            std::time::Duration::from_secs(24 * 3600)
        )
        .is_none());
    }

    #[test]
    fn detects_unshielded_ml_model_caches_above_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        // Empty home -> no warning.
        assert!(detect_unshielded_ml_model_caches_in(home, 8192, true, false).is_none());

        // Populate huggingface + lmstudio caches above small test threshold.
        let hf_dir = home.join(".cache/huggingface/hub");
        let lms_dir = home.join(".lmstudio/models/org");
        fs::create_dir_all(&hf_dir).unwrap();
        fs::create_dir_all(&lms_dir).unwrap();
        fs::write(hf_dir.join("weights.safetensors"), vec![1u8; 16_384]).unwrap();
        fs::write(lms_dir.join("model.gguf"), vec![2u8; 16_384]).unwrap();

        // Below a high threshold -> no warning.
        assert!(detect_unshielded_ml_model_caches_in(
            home,
            UNSHIELDED_ML_MODEL_WARN_BYTES,
            true,
            false
        )
        .is_none());

        // Above threshold (with healthy volume) -> emits UNSHIELDED_ML_MODEL_CACHES.
        let warn = detect_unshielded_ml_model_caches_in(home, 8192, true, false).unwrap();
        assert_eq!(warn.code, "UNSHIELDED_ML_MODEL_CACHES");
        assert!(
            warn.message.contains("huggingface:"),
            "msg: {}",
            warn.message
        );
        assert!(warn.message.contains("lmstudio:"), "msg: {}", warn.message);
        assert!(
            warn.remediation.contains("caisson cache setup huggingface"),
            "rem: {}",
            warn.remediation
        );
        assert!(
            warn.remediation.contains("LM Studio"),
            "rem: {}",
            warn.remediation
        );
        assert!(
            !warn.remediation.contains("caisson setup"),
            "should omit caisson setup when healthy volume already exists: {}",
            warn.remediation
        );

        // Without a healthy volume -> includes `caisson setup` first step.
        let warn_no_vol = detect_unshielded_ml_model_caches_in(home, 8192, false, false).unwrap();
        assert!(warn_no_vol.remediation.contains("caisson setup"));
    }

    #[test]
    fn detects_unmanaged_worktree_entries_without_flagging_flat_or_managed_worktrees() {
        let dir = tempfile::tempdir().unwrap();
        let wt_base = dir.path().join("worktrees");

        // 1. Valid flat worktree + valid 2-level worktree -> no warning.
        let flat = wt_base.join("roll-m160");
        fs::create_dir_all(flat.join("docs")).unwrap();
        fs::write(
            flat.join(".git"),
            "gitdir: /tmp/repo/.git/worktrees/roll-m160\n",
        )
        .unwrap();

        let nested = wt_base.join("myrepo-12345678/feat-a");
        fs::create_dir_all(&nested).unwrap();
        fs::write(
            nested.join(".git"),
            "gitdir: /tmp/repo/.git/worktrees/feat-a\n",
        )
        .unwrap();

        assert!(detect_unmanaged_worktree_entries_in(dir.path()).is_none());

        // 2. Add a stray non-git folder inside repo bucket, a top-level stray dir, and a full `.git/` clone.
        fs::create_dir_all(wt_base.join("myrepo-12345678/notes")).unwrap();
        fs::create_dir_all(wt_base.join("scratch-dir/files")).unwrap();
        fs::create_dir_all(wt_base.join("full-clone/.git")).unwrap();

        let warn = detect_unmanaged_worktree_entries_in(dir.path()).unwrap();
        assert_eq!(warn.code, "UNMANAGED_WORKTREE_ENTRIES");
        assert!(warn.message.contains("full-clone"), "msg: {}", warn.message);
        assert!(
            warn.message.contains("myrepo-12345678/notes"),
            "msg: {}",
            warn.message
        );
        assert!(
            warn.message.contains("scratch-dir"),
            "msg: {}",
            warn.message
        );
        assert!(!warn.message.contains("roll-m160"), "msg: {}", warn.message);
        assert!(!warn.message.contains("feat-a"), "msg: {}", warn.message);
    }
}
