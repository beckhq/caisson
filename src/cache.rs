use crate::apfs::statfs::statfs_path;
use crate::cli::ShellKind;
use crate::config::CaissonConfig;
use crate::error::{CaissonError, Result};
use crate::registry::VOLUME_MARKER_FILENAME;
use serde::Serialize;
use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CacheMechanism {
    NativeConfig,
    ShellEnv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CacheCategory {
    PackageBuild,
    MlModel,
}

#[derive(Debug, Clone, Copy)]
struct CacheToolSpec {
    id: &'static str,
    display_name: &'static str,
    category: CacheCategory,
    mechanism: CacheMechanism,
    subdir: &'static str,
    detect_bins: &'static [&'static str],
    env_vars: &'static [&'static str],
    legacy_rels: &'static [&'static str],
    note: &'static str,
}

const KNOWN_CACHE_TOOLS: &[CacheToolSpec] = &[
    CacheToolSpec {
        id: "pnpm",
        display_name: "pnpm store",
        category: CacheCategory::PackageBuild,
        mechanism: CacheMechanism::NativeConfig,
        subdir: "pnpm",
        detect_bins: &["pnpm"],
        env_vars: &["PNPM_STORE_DIR"],
        legacy_rels: &["Library/pnpm/store", ".local/share/pnpm/store"],
        note: "Writes `store-dir` in pnpm global rc (works in terminals and GUI/agent apps; persistent across disconnects)",
    },
    CacheToolSpec {
        id: "uv",
        display_name: "uv Python cache",
        category: CacheCategory::PackageBuild,
        mechanism: CacheMechanism::NativeConfig,
        subdir: "uv",
        detect_bins: &["uv"],
        env_vars: &["UV_CACHE_DIR"],
        legacy_rels: &[".cache/uv"],
        note: "Writes `cache-dir` in uv.toml (works in terminals and GUI/agent apps; persistent across disconnects)",
    },
    CacheToolSpec {
        id: "npm",
        display_name: "npm cache",
        category: CacheCategory::PackageBuild,
        mechanism: CacheMechanism::NativeConfig,
        subdir: "npm",
        detect_bins: &["npm"],
        env_vars: &["NPM_CONFIG_CACHE"],
        legacy_rels: &[".npm"],
        note: "Writes `cache` in user npmrc (works in terminals and GUI/agent apps; persistent across disconnects)",
    },
    CacheToolSpec {
        id: "sccache",
        display_name: "sccache compiler cache",
        category: CacheCategory::PackageBuild,
        mechanism: CacheMechanism::ShellEnv,
        subdir: "sccache",
        detect_bins: &["sccache"],
        env_vars: &["SCCACHE_DIR"],
        legacy_rels: &["Library/Caches/Mozilla.sccache", ".cache/sccache"],
        note: "Exported via `caisson shell-init` as SCCACHE_DIR (guarded by volume mount check)",
    },
    CacheToolSpec {
        id: "go",
        display_name: "Go build & module cache",
        category: CacheCategory::PackageBuild,
        mechanism: CacheMechanism::NativeConfig,
        subdir: "go",
        detect_bins: &["go"],
        env_vars: &["GOMODCACHE", "GOCACHE"],
        legacy_rels: &["go/pkg/mod", "Library/Caches/go-build"],
        note: "Writes GOCACHE and GOMODCACHE in Go env config (works in terminals and GUI/agent apps; persistent across disconnects)",
    },
    CacheToolSpec {
        id: "huggingface",
        display_name: "HuggingFace Hub / MLX cache",
        category: CacheCategory::MlModel,
        mechanism: CacheMechanism::ShellEnv,
        subdir: "huggingface",
        detect_bins: &["hf", "huggingface-cli", "mlx_lm"],
        env_vars: &["HF_HOME"],
        legacy_rels: &[".cache/huggingface"],
        note: "Exported via `caisson shell-init` as HF_HOME (guarded by volume mount check; covers mlx_lm, transformers, and hf CLI)",
    },
    CacheToolSpec {
        id: "ollama",
        display_name: "Ollama model store",
        category: CacheCategory::MlModel,
        mechanism: CacheMechanism::ShellEnv,
        subdir: "ollama",
        detect_bins: &["ollama"],
        env_vars: &["OLLAMA_MODELS"],
        legacy_rels: &[".ollama/models"],
        note: "Exported via `caisson shell-init` as OLLAMA_MODELS for CLI sessions (Ollama.app ignores shell profiles; see docs/LOCAL_AI.md for symlink or launchctl setup)",
    },
];

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CacheToolStatus {
    pub id: String,
    pub display_name: String,
    pub category: CacheCategory,
    pub mechanism: CacheMechanism,
    pub detected: bool,
    pub configured: bool,
    pub active_on_caisson: bool,
    pub has_custom_override: bool,
    pub target_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_configured_value: Option<String>,
    pub caisson_bytes: Option<u64>,
    pub legacy_paths_on_root: Vec<String>,
    pub legacy_bytes: Option<u64>,
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CacheStatusReport {
    pub cache_root: String,
    pub cache_root_mounted: bool,
    pub tools: Vec<CacheToolStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CacheActionEntry {
    pub id: String,
    pub mechanism: CacheMechanism,
    pub target_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_file: Option<String>,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CacheActionReport {
    pub action: String,
    pub cache_root: String,
    pub dry_run: bool,
    pub entries: Vec<CacheActionEntry>,
    pub needs_shell_init_refresh: bool,
}

pub fn known_cache_tool_ids() -> Vec<&'static str> {
    KNOWN_CACHE_TOOLS.iter().map(|t| t.id).collect()
}

fn find_tool(id: &str) -> Option<&'static CacheToolSpec> {
    let norm = match id.trim().to_ascii_lowercase().as_str() {
        "hf" => "huggingface".to_string(),
        other => other.to_string(),
    };
    KNOWN_CACHE_TOOLS.iter().find(|t| t.id == norm)
}

/// Returns true when `mount_point` is the macOS startup / Data volume (`/` or `/System/*`).
pub fn is_startup_volume_mount(mount_point: &str) -> bool {
    mount_point == "/"
        || mount_point == "/System/Volumes/Data"
        || mount_point.starts_with("/System/")
}

/// Resolve the active Caisson cache root (`config.caches.root` or `<caisson_root>/caches`).
pub fn resolve_cache_root(config: &CaissonConfig, root_override: Option<&Path>) -> PathBuf {
    if let Some(p) = root_override {
        return p.to_path_buf();
    }
    if let Some(ref configured) = config.caches.root {
        if !configured.trim().is_empty() {
            return PathBuf::from(configured);
        }
    }
    config.resolve_root().join("caches")
}

/// Environment overrides controlling tool config file discovery. Tests pass `CachePathEnv::isolated()`
/// so unit tests never resolve or touch real user dotfiles via process `XDG_CONFIG_HOME`,
/// `NPM_CONFIG_USERCONFIG`, or `GOENV`.
#[derive(Debug, Clone, Default)]
pub struct CachePathEnv {
    pub xdg_config_home: Option<PathBuf>,
    pub npm_config_userconfig: Option<PathBuf>,
    pub goenv: Option<PathBuf>,
}

impl CachePathEnv {
    pub fn from_process_env() -> Self {
        let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        let npm_config_userconfig = std::env::var_os("NPM_CONFIG_USERCONFIG")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let goenv = std::env::var_os("GOENV")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self {
            xdg_config_home,
            npm_config_userconfig,
            goenv,
        }
    }

    #[cfg(test)]
    pub fn isolated() -> Self {
        Self::default()
    }
}

/// Resolve the effective native config file path for a supported tool on macOS.
/// Honors `XDG_CONFIG_HOME` (pnpm, uv), `NPM_CONFIG_USERCONFIG` (npm), and `GOENV` (go), using
/// macOS's native defaults (`~/Library/Preferences/pnpm/rc`, `~/Library/Application Support/go/env`).
pub fn config_file_for(home: &Path, tool_id: &str) -> Option<PathBuf> {
    config_file_for_with_env(home, tool_id, &CachePathEnv::from_process_env())
}

pub fn config_file_for_with_env(home: &Path, tool_id: &str, env: &CachePathEnv) -> Option<PathBuf> {
    match tool_id {
        "pnpm" => {
            if let Some(ref xdg_dir) = env.xdg_config_home {
                Some(xdg_dir.join("pnpm").join("rc"))
            } else {
                Some(
                    home.join("Library")
                        .join("Preferences")
                        .join("pnpm")
                        .join("rc"),
                )
            }
        }
        "uv" => {
            if let Some(ref xdg_dir) = env.xdg_config_home {
                Some(xdg_dir.join("uv").join("uv.toml"))
            } else {
                Some(home.join(".config").join("uv").join("uv.toml"))
            }
        }
        "npm" => {
            if let Some(ref custom) = env.npm_config_userconfig {
                if custom.is_absolute() {
                    Some(custom.clone())
                } else {
                    Some(home.join(custom))
                }
            } else {
                Some(home.join(".npmrc"))
            }
        }
        "go" => {
            if let Some(ref custom) = env.goenv {
                if custom.is_absolute() {
                    Some(custom.clone())
                } else {
                    Some(home.join(custom))
                }
            } else {
                Some(
                    home.join("Library")
                        .join("Application Support")
                        .join("go")
                        .join("env"),
                )
            }
        }
        _ => None,
    }
}

/// Detect installed pnpm major version (if `pnpm` is on PATH) so pnpm 11+ (which moved global
/// config to `config.yaml`) is not silently configured via the pnpm <= 10 INI `rc` file.
fn detect_pnpm_major_version() -> Option<u32> {
    let out = Command::new("pnpm").arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let first = raw.trim().trim_start_matches('v').split('.').next()?;
    first.parse::<u32>().ok()
}

fn is_macos_system_root_symlink(path: &Path) -> bool {
    matches!(path.to_str(), Some("/var" | "/tmp" | "/etc"))
}

/// Verify whether `cache_root` sits on a genuine mounted Caisson volume (rejecting stale
/// unmounted directories under `/Volumes/*` and symlinks). For test overrides outside `/Volumes`,
/// checks that the base directory exists without user-planted symlinks (allowing macOS's standard
/// `/var` -> `/private/var` and `/tmp` -> `/private/tmp` root symlinks).
pub fn verify_cache_root_mounted(cache_root: &Path) -> bool {
    // Reject symlinks on any existing prefix of `cache_root` (other than macOS root symlinks).
    let mut cur = PathBuf::new();
    for comp in cache_root.components() {
        cur.push(comp);
        if is_macos_system_root_symlink(&cur) {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return false;
            }
        }
    }

    let check_path = if cache_root.exists() {
        cache_root.to_path_buf()
    } else if let Some(parent) = cache_root.parent() {
        if !parent.exists() {
            return false;
        }
        parent.to_path_buf()
    } else {
        return false;
    };

    if cache_root.starts_with("/Volumes") {
        let Ok(st) = statfs_path(&check_path) else {
            return false;
        };
        if is_startup_volume_mount(&st.mount_point) {
            return false;
        }
        let marker = Path::new(&st.mount_point).join(VOLUME_MARKER_FILENAME);
        return fs::symlink_metadata(&marker)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false);
    }

    check_path.is_dir()
}

fn binary_on_path(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() && (meta.permissions().mode() & 0o111) != 0 {
                return true;
            }
        }
    }
    false
}

fn detect_tool(home: &Path, spec: &CacheToolSpec, check_path: bool, env: &CachePathEnv) -> bool {
    if check_path && spec.detect_bins.iter().any(|bin| binary_on_path(bin)) {
        return true;
    }
    if let Some(cfg_path) = config_file_for_with_env(home, spec.id, env) {
        if fs::symlink_metadata(&cfg_path).is_ok() {
            return true;
        }
    }
    spec.legacy_rels
        .iter()
        .any(|rel| fs::symlink_metadata(home.join(rel)).is_ok())
}

/// Open a regular file strictly without following symlinks on its final component or blocking on
/// FIFOs, capped at 1 MiB. Also verifies no symlinked parent components relative to `anchor`.
fn read_regular_user_file_nofollow(anchor: &Path, path: &Path) -> Option<String> {
    const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
    let parent_fd = open_pinned_parent_dir(anchor, path, false).ok()?;
    let leaf = path.file_name()?;
    let c_leaf = CString::new(leaf.as_bytes()).ok()?;

    let raw_fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_leaf.as_ptr(),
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
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || (st.st_size as u64) > MAX_CONFIG_BYTES {
        return None;
    }
    let file = fs::File::from(fd);
    let mut raw = String::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_string(&mut raw)
        .ok()?;
    if (raw.len() as u64) > MAX_CONFIG_BYTES {
        return None;
    }
    Some(raw)
}

/// Parse an INI line (`key=value` or `key = value`), returning `(key, unquoted_value)`.
fn parse_ini_kv(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
        return None;
    }
    let (k, v) = trimmed.split_once('=')?;
    let key = k.trim();
    let val = v.trim().trim_matches('"').trim_matches('\'');
    Some((key, val))
}

fn read_ini_key(home: &Path, path: &Path, key: &str) -> Option<String> {
    let content = read_regular_user_file_nofollow(home, path)?;
    for line in content.lines() {
        if let Some((k, v)) = parse_ini_kv(line) {
            if k == key && !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn read_uv_cache_dir(home: &Path, path: &Path) -> Option<String> {
    let content = read_regular_user_file_nofollow(home, path)?;
    let val: toml::Value = toml::from_str(&content).ok()?;
    val.get("cache-dir")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn read_go_env_paths(home: &Path, path: &Path) -> (Option<String>, Option<String>) {
    (
        read_ini_key(home, path, "GOCACHE"),
        read_ini_key(home, path, "GOMODCACHE"),
    )
}

fn current_native_value_at(home: &Path, cfg_path: &Path, tool_id: &str) -> Option<String> {
    match tool_id {
        "pnpm" => read_ini_key(home, cfg_path, "store-dir"),
        "uv" => read_uv_cache_dir(home, cfg_path),
        "npm" => read_ini_key(home, cfg_path, "cache"),
        "go" => {
            let (gocache, gomodcache) = read_go_env_paths(home, cfg_path);
            match (gocache, gomodcache) {
                (Some(b), Some(m)) => {
                    let bp = Path::new(&b);
                    let mp = Path::new(&m);
                    if bp.file_name().and_then(|n| n.to_str()) == Some("build")
                        && mp.file_name().and_then(|n| n.to_str()) == Some("pkg-mod")
                        && bp.parent() == mp.parent()
                    {
                        bp.parent().map(|p| p.display().to_string())
                    } else {
                        Some(format!("GOCACHE={b}, GOMODCACHE={m}"))
                    }
                }
                (Some(b), None) => Some(format!("GOCACHE={b}")),
                (None, Some(m)) => Some(format!("GOMODCACHE={m}")),
                (None, None) => None,
            }
        }
        _ => None,
    }
}

fn current_native_value_with_env(home: &Path, tool_id: &str, env: &CachePathEnv) -> Option<String> {
    let cfg_path = config_file_for_with_env(home, tool_id, env)?;
    current_native_value_at(home, &cfg_path, tool_id)
}

/// Fast `du -skx` directory size helper staying strictly on a single filesystem (`-x`).
pub fn dir_size_bytes(path: &Path) -> Option<u64> {
    if !path.exists() {
        return None;
    }
    let out = Command::new("du")
        .args(["-skx", &path.display().to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let kb: u64 = stdout.split_whitespace().next()?.parse().ok()?;
    Some(kb.saturating_mul(1024))
}

fn is_path_on_startup_volume(path: &Path) -> bool {
    statfs_path(path)
        .map(|st| is_startup_volume_mount(&st.mount_point))
        .unwrap_or(false)
}

/// Inspect all known cache tools (read-only). Set `include_sizes` to false for fast `doctor` checks.
pub fn inspect_caches(
    home: &Path,
    config: &CaissonConfig,
    root_override: Option<&Path>,
    include_sizes: bool,
    check_path: bool,
) -> CacheStatusReport {
    inspect_caches_with_env(
        home,
        config,
        root_override,
        include_sizes,
        check_path,
        &CachePathEnv::from_process_env(),
    )
}

pub fn inspect_caches_with_env(
    home: &Path,
    config: &CaissonConfig,
    root_override: Option<&Path>,
    include_sizes: bool,
    check_path: bool,
    env: &CachePathEnv,
) -> CacheStatusReport {
    let cache_root = resolve_cache_root(config, root_override);
    let cache_root_mounted = verify_cache_root_mounted(&cache_root);

    let mut tools = Vec::with_capacity(KNOWN_CACHE_TOOLS.len());
    for spec in KNOWN_CACHE_TOOLS {
        let managed_target = config
            .caches
            .targets
            .get(spec.id)
            .map(PathBuf::from)
            .filter(|_| root_override.is_none())
            .unwrap_or_else(|| cache_root.join(spec.subdir));
        let target_str = managed_target.display().to_string();
        let detected = detect_tool(home, spec, check_path, env);
        let cfg_file = config
            .caches
            .config_files
            .get(spec.id)
            .map(PathBuf::from)
            .or_else(|| config_file_for_with_env(home, spec.id, env));
        let in_caisson_cfg = config.caches.enabled.iter().any(|e| e == spec.id);

        let (configured, has_custom_override, current_val) = match spec.mechanism {
            CacheMechanism::NativeConfig => {
                let val = cfg_file
                    .as_deref()
                    .and_then(|p| current_native_value_at(home, p, spec.id));
                let matches_target = val
                    .as_deref()
                    .map(|v| Path::new(v) == managed_target)
                    .unwrap_or(false);
                let custom = val.is_some() && !matches_target;
                (matches_target, custom, val)
            }
            CacheMechanism::ShellEnv => {
                let env_set = spec.env_vars.iter().all(|var| {
                    std::env::var(var)
                        .ok()
                        .map(|v| Path::new(&v).starts_with(&managed_target))
                        .unwrap_or(false)
                });
                let val = if env_set {
                    Some(target_str.clone())
                } else if in_caisson_cfg {
                    Some(format!("{target_str} (via shell-init)"))
                } else {
                    None
                };
                (in_caisson_cfg || env_set, false, val)
            }
        };

        let target_mounted = verify_cache_root_mounted(&managed_target);
        let active_on_caisson = configured && target_mounted;
        let caisson_bytes = if include_sizes && managed_target.exists() {
            dir_size_bytes(&managed_target)
        } else {
            None
        };

        let mut legacy_paths_on_root = Vec::new();
        let mut legacy_total: u64 = 0;
        let mut any_legacy_sized = false;
        for rel in spec.legacy_rels {
            let p = home.join(rel);
            if fs::symlink_metadata(&p).is_ok() && is_path_on_startup_volume(&p) {
                legacy_paths_on_root.push(p.display().to_string());
                if include_sizes {
                    if let Some(sz) = dir_size_bytes(&p) {
                        legacy_total = legacy_total.saturating_add(sz);
                        any_legacy_sized = true;
                    }
                }
            }
        }

        tools.push(CacheToolStatus {
            id: spec.id.to_string(),
            display_name: spec.display_name.to_string(),
            category: spec.category,
            mechanism: spec.mechanism,
            detected,
            configured,
            active_on_caisson,
            has_custom_override,
            target_path: target_str,
            config_file: cfg_file.map(|p| p.display().to_string()),
            current_configured_value: current_val,
            caisson_bytes,
            legacy_paths_on_root,
            legacy_bytes: any_legacy_sized.then_some(legacy_total),
            note: spec.note.to_string(),
        });
    }

    CacheStatusReport {
        cache_root: cache_root.display().to_string(),
        cache_root_mounted,
        tools,
    }
}

/// Pin and open the parent directory of `target_file` via descriptor-relative `O_NOFOLLOW`
/// traversal starting from `anchor` (when `target_file` is inside `anchor`) or `/` otherwise.
/// Refuses symlinked parent components so dotfiles symlinks are never silently traversed.
fn open_pinned_parent_dir(anchor: &Path, target_file: &Path, create: bool) -> Result<OwnedFd> {
    let parent = target_file.parent().ok_or_else(|| {
        CaissonError::Message(format!("invalid config path '{}'", target_file.display()))
    })?;

    let (base_dir, rel_parent) = if let Ok(rel) = parent.strip_prefix(anchor) {
        (anchor.to_path_buf(), rel.to_path_buf())
    } else {
        (
            PathBuf::from("/"),
            parent.strip_prefix("/").unwrap_or(parent).to_path_buf(),
        )
    };

    let c_base = CString::new(base_dir.as_os_str().as_bytes()).map_err(|_| {
        CaissonError::Message(format!("invalid base path '{}'", base_dir.display()))
    })?;
    let base_fd = unsafe {
        libc::open(
            c_base.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if base_fd < 0 {
        return Err(CaissonError::Io(std::io::Error::last_os_error()));
    }
    let mut cur = unsafe { OwnedFd::from_raw_fd(base_fd) };

    for comp in rel_parent.components() {
        let name = match comp {
            Component::Normal(n) => n,
            Component::CurDir => continue,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(CaissonError::Message(format!(
                    "refusing unsupported path component in '{}'",
                    target_file.display()
                )));
            }
        };
        let c_name = CString::new(name.as_bytes()).map_err(|_| {
            CaissonError::Message(format!(
                "invalid path component in '{}'",
                target_file.display()
            ))
        })?;
        if create {
            let rc = unsafe { libc::mkdirat(cur.as_raw_fd(), c_name.as_ptr(), 0o755) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(CaissonError::Io(err));
                }
            }
        }
        let next_fd = unsafe {
            libc::openat(
                cur.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            let err = std::io::Error::last_os_error();
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let is_symlink = unsafe {
                libc::fstatat(
                    cur.as_raw_fd(),
                    c_name.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } == 0
                && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK;
            if is_symlink || err.raw_os_error() == Some(libc::ELOOP) {
                return Err(CaissonError::Message(format!(
                    "refusing to traverse symlinked parent directory for '{}'; update it manually in your dotfiles",
                    target_file.display()
                )));
            }
            return Err(CaissonError::Io(err));
        }
        cur = unsafe { OwnedFd::from_raw_fd(next_fd) };
    }

    Ok(cur)
}

/// Atomically write a user config file through a pinned parent directory descriptor:
/// - Refuses symlinks on both parent directories and the target file itself.
/// - Creates the temp file at mode `0600` (`O_CREAT | O_EXCL | O_NOFOLLOW`) so secrets like
///   `.npmrc` `_authToken` are never briefly world-readable.
/// - Sets final permissions through the open fd (`fchmod`, clamped to `max_mode`).
/// - Cleans up the temp file via `unlinkat` on every error path.
fn atomic_write_user_file(
    home: &Path,
    path: &Path,
    content: &str,
    default_mode: u32,
    max_mode: u32,
) -> Result<()> {
    let parent_fd = open_pinned_parent_dir(home, path, true)?;
    let leaf = path.file_name().ok_or_else(|| {
        CaissonError::Message(format!("invalid config path '{}'", path.display()))
    })?;
    let c_leaf = CString::new(leaf.as_bytes())
        .map_err(|_| CaissonError::Message(format!("invalid filename '{}'", path.display())))?;

    let mut existing_st: libc::stat = unsafe { std::mem::zeroed() };
    let existing_mode = if unsafe {
        libc::fstatat(
            parent_fd.as_raw_fd(),
            c_leaf.as_ptr(),
            &mut existing_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        let ftype = existing_st.st_mode & libc::S_IFMT;
        if ftype == libc::S_IFLNK {
            return Err(CaissonError::Message(format!(
                "refusing to overwrite symlinked config file '{}'; update it manually in your dotfiles",
                path.display()
            )));
        }
        if ftype != libc::S_IFREG {
            return Err(CaissonError::Message(format!(
                "refusing to overwrite non-regular path '{}'",
                path.display()
            )));
        }
        Some((existing_st.st_mode as u32) & 0o777)
    } else {
        None
    };

    let final_mode = existing_mode.unwrap_or(default_mode) & max_mode;
    let tmp_name = format!(
        ".{}.caisson-tmp-{}",
        leaf.to_string_lossy(),
        uuid::Uuid::new_v4()
    );
    let c_tmp = CString::new(tmp_name.as_bytes())
        .map_err(|_| CaissonError::Message("invalid temporary filename".to_string()))?;

    let raw_fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if raw_fd < 0 {
        return Err(CaissonError::Io(std::io::Error::last_os_error()));
    }
    let mut file = fs::File::from(unsafe { OwnedFd::from_raw_fd(raw_fd) });

    let write_res: Result<()> = (|| {
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        if unsafe { libc::fchmod(file.as_raw_fd(), final_mode as libc::mode_t) } != 0 {
            return Err(CaissonError::Io(std::io::Error::last_os_error()));
        }
        Ok(())
    })();

    drop(file);
    if let Err(err) = write_res {
        unsafe {
            libc::unlinkat(parent_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
        return Err(err);
    }

    if unsafe {
        libc::renameat(
            parent_fd.as_raw_fd(),
            c_tmp.as_ptr(),
            parent_fd.as_raw_fd(),
            c_leaf.as_ptr(),
        )
    } != 0
    {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::unlinkat(parent_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
        return Err(CaissonError::Io(err));
    }

    Ok(())
}

fn upsert_ini_key(
    home: &Path,
    path: &Path,
    key: &str,
    value: &str,
    default_mode: u32,
    max_mode: u32,
) -> Result<()> {
    let existing = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(CaissonError::Message(format!(
                "refusing to overwrite symlinked config file '{}'; update it manually in your dotfiles",
                path.display()
            )));
        }
        Ok(_) => read_regular_user_file_nofollow(home, path).ok_or_else(|| {
            CaissonError::Message(format!("could not safely read '{}'", path.display()))
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(CaissonError::Io(e)),
    };

    let replacement = format!("{key}={value}");
    let mut replaced = false;
    let mut lines: Vec<String> = Vec::new();
    for line in existing.lines() {
        if let Some((k, _)) = parse_ini_kv(line) {
            if k == key {
                if !replaced {
                    lines.push(replacement.clone());
                    replaced = true;
                }
                continue;
            }
        }
        lines.push(line.to_string());
    }
    if !replaced {
        lines.push(replacement);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    atomic_write_user_file(home, path, &out, default_mode, max_mode)
}

fn remove_ini_key_if_exact(
    home: &Path,
    path: &Path,
    key: &str,
    expected_exact: &str,
    default_mode: u32,
    max_mode: u32,
) -> Result<bool> {
    if fs::symlink_metadata(path).is_err() {
        return Ok(false);
    }
    let existing = read_regular_user_file_nofollow(home, path).ok_or_else(|| {
        CaissonError::Message(format!(
            "refusing to modify non-regular or symlinked '{}'",
            path.display()
        ))
    })?;
    let mut removed = false;
    let mut lines: Vec<String> = Vec::new();
    for line in existing.lines() {
        if let Some((k, val)) = parse_ini_kv(line) {
            if k == key && Path::new(val) == Path::new(expected_exact) {
                removed = true;
                continue;
            }
        }
        lines.push(line.to_string());
    }
    if !removed {
        return Ok(false);
    }
    let out = if lines.is_empty() {
        String::new()
    } else {
        let mut joined = lines.join("\n");
        joined.push('\n');
        joined
    };
    atomic_write_user_file(home, path, &out, default_mode, max_mode)?;
    Ok(true)
}

/// Formatting- and comment-preserving top-level TOML key upsert for `uv.toml`.
fn upsert_uv_cache_dir(home: &Path, path: &Path, value: &str) -> Result<()> {
    let existing = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(CaissonError::Message(format!(
                "refusing to overwrite symlinked config file '{}'; update it manually in your dotfiles",
                path.display()
            )));
        }
        Ok(_) => read_regular_user_file_nofollow(home, path).ok_or_else(|| {
            CaissonError::Message(format!("could not safely read '{}'", path.display()))
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(CaissonError::Io(e)),
    };

    if !existing.trim().is_empty() {
        let parsed: toml::Value = toml::from_str(&existing)?;
        if !parsed.is_table() {
            return Err(CaissonError::Message(format!(
                "expected TOML table in '{}'",
                path.display()
            )));
        }
    }

    let encoded_val = toml::Value::String(value.to_string()).to_string();
    let replacement = format!("cache-dir = {encoded_val}");

    let mut lines: Vec<String> = Vec::new();
    let mut in_top_level = true;
    let mut replaced = false;
    let mut insert_pos: Option<usize> = None;

    for line in existing.lines() {
        let trimmed = line.trim();
        if in_top_level && trimmed.starts_with('[') && !trimmed.starts_with("[[")
            || (in_top_level && trimmed.starts_with("[["))
        {
            if !replaced && insert_pos.is_none() {
                insert_pos = Some(lines.len());
            }
            in_top_level = false;
        }
        if in_top_level {
            if let Some((k, _)) = parse_ini_kv(trimmed) {
                let unquoted_k = k.trim_matches('"').trim_matches('\'');
                if unquoted_k == "cache-dir" {
                    if !replaced {
                        lines.push(replacement.clone());
                        replaced = true;
                    }
                    continue;
                }
            }
        }
        lines.push(line.to_string());
    }

    if !replaced {
        if let Some(pos) = insert_pos {
            lines.insert(pos, replacement);
        } else {
            lines.push(replacement);
        }
    }

    let mut out = lines.join("\n");
    out.push('\n');
    // Verify the edited document still parses cleanly as valid TOML before touching disk.
    let _: toml::Value = toml::from_str(&out)?;
    atomic_write_user_file(home, path, &out, 0o644, 0o644)
}

/// Formatting- and comment-preserving removal of top-level `cache-dir` in `uv.toml` when it
/// matches `expected_exact` verbatim.
fn remove_uv_cache_dir_if_exact(home: &Path, path: &Path, expected_exact: &str) -> Result<bool> {
    if fs::symlink_metadata(path).is_err() {
        return Ok(false);
    }
    let existing = read_regular_user_file_nofollow(home, path).ok_or_else(|| {
        CaissonError::Message(format!(
            "refusing to modify non-regular or symlinked '{}'",
            path.display()
        ))
    })?;
    if existing.trim().is_empty() {
        return Ok(false);
    }
    let parsed: toml::Value = toml::from_str(&existing)?;
    let matches = parsed
        .get("cache-dir")
        .and_then(|v| v.as_str())
        .map(|s| Path::new(s) == Path::new(expected_exact))
        .unwrap_or(false);
    if !matches {
        return Ok(false);
    }

    let mut lines: Vec<String> = Vec::new();
    let mut in_top_level = true;
    let mut removed = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        if in_top_level && trimmed.starts_with('[') {
            in_top_level = false;
        }
        if in_top_level {
            if let Some((k, _)) = parse_ini_kv(trimmed) {
                let unquoted_k = k.trim_matches('"').trim_matches('\'');
                if unquoted_k == "cache-dir" {
                    removed = true;
                    continue;
                }
            }
        }
        lines.push(line.to_string());
    }
    if !removed {
        return Ok(false);
    }
    let out = if lines.is_empty() {
        String::new()
    } else {
        let mut joined = lines.join("\n");
        joined.push('\n');
        joined
    };
    if !out.trim().is_empty() {
        let _: toml::Value = toml::from_str(&out)?;
    }
    atomic_write_user_file(home, path, &out, 0o644, 0o644)?;
    Ok(true)
}

fn ensure_cache_subdir(dir: &Path) -> Result<()> {
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        cur.push(comp);
        if is_macos_system_root_symlink(&cur) {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(CaissonError::Message(format!(
                    "refusing to use symlink or non-directory cache path '{}'",
                    cur.display()
                )));
            }
        }
    }
    fs::create_dir_all(dir)?;
    Ok(())
}

/// Configure selected (or detected) package/build caches onto a Caisson volume.
/// Refuses to overwrite existing non-Caisson custom cache paths unless `force` is true.
#[allow(clippy::too_many_arguments)]
pub fn setup_caches(
    home: &Path,
    config: &mut CaissonConfig,
    root_override: Option<&Path>,
    requested_tools: &[String],
    all_detected: bool,
    force: bool,
    dry_run: bool,
    check_path: bool,
) -> Result<CacheActionReport> {
    setup_caches_with_env(
        home,
        config,
        root_override,
        requested_tools,
        all_detected,
        force,
        dry_run,
        check_path,
        &CachePathEnv::from_process_env(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn setup_caches_with_env(
    home: &Path,
    config: &mut CaissonConfig,
    root_override: Option<&Path>,
    requested_tools: &[String],
    all_detected: bool,
    force: bool,
    dry_run: bool,
    check_path: bool,
    env: &CachePathEnv,
) -> Result<CacheActionReport> {
    let cache_root = resolve_cache_root(config, root_override);
    if !dry_run && !verify_cache_root_mounted(&cache_root) {
        return Err(CaissonError::Message(format!(
            "Caisson cache root '{}' is not on a mounted Caisson volume. Mount or initialize your volume (`caisson setup` or `sudo caisson init`) first.",
            cache_root.display()
        )));
    }

    let specs: Vec<&'static CacheToolSpec> = if !requested_tools.is_empty() {
        let mut resolved = Vec::new();
        for raw in requested_tools {
            let spec = find_tool(raw).ok_or_else(|| {
                CaissonError::Message(format!(
                    "unknown cache tool '{}'; supported tools: {}",
                    raw,
                    known_cache_tool_ids().join(", ")
                ))
            })?;
            if !resolved.iter().any(|s: &&CacheToolSpec| s.id == spec.id) {
                resolved.push(spec);
            }
        }
        resolved
    } else if all_detected {
        KNOWN_CACHE_TOOLS
            .iter()
            .filter(|s| detect_tool(home, s, check_path, env))
            .collect()
    } else {
        Vec::new()
    };

    let mut entries = Vec::new();
    let mut needs_shell_init_refresh = false;

    for spec in specs {
        let target_dir = cache_root.join(spec.subdir);
        let target_str = target_dir.display().to_string();
        let cfg_file = config_file_for_with_env(home, spec.id, env);

        // pnpm 11+ moved global settings from INI `rc` to `config.yaml`; fall back to
        // shell-env `PNPM_STORE_DIR` rather than silently writing an ignored `rc` file.
        let pnpm_v11_plus = spec.id == "pnpm"
            && check_path
            && detect_pnpm_major_version()
                .map(|m| m >= 11)
                .unwrap_or(false);
        let effective_mechanism = if pnpm_v11_plus {
            CacheMechanism::ShellEnv
        } else {
            spec.mechanism
        };

        // Preserve user's existing custom non-Caisson path unless `--force` is given.
        if effective_mechanism == CacheMechanism::NativeConfig && !force {
            if let Some(existing) = current_native_value_with_env(home, spec.id, env) {
                let prev_managed = config.caches.targets.get(spec.id).map(String::as_str);
                let is_already_caisson = Path::new(&existing) == target_dir
                    || prev_managed
                        .map(|m| Path::new(&existing) == Path::new(m))
                        .unwrap_or(false);
                if !is_already_caisson {
                    entries.push(CacheActionEntry {
                        id: spec.id.to_string(),
                        mechanism: effective_mechanism,
                        target_path: target_str,
                        config_file: cfg_file.map(|p| p.display().to_string()),
                        status: "skipped".to_string(),
                        detail: Some(format!(
                            "custom path already configured (`{existing}`); pass `--force` to overwrite"
                        )),
                    });
                    continue;
                }
            }
        }

        if effective_mechanism == CacheMechanism::ShellEnv {
            needs_shell_init_refresh = true;
        }

        let entry_note = if pnpm_v11_plus {
            "pnpm 11+ uses config.yaml instead of INI rc; configured via mount-guarded `PNPM_STORE_DIR` in `caisson shell-init`"
        } else {
            spec.note
        };

        if dry_run {
            entries.push(CacheActionEntry {
                id: spec.id.to_string(),
                mechanism: effective_mechanism,
                target_path: target_str,
                config_file: if effective_mechanism == CacheMechanism::NativeConfig {
                    cfg_file.map(|p| p.display().to_string())
                } else {
                    None
                },
                status: "planned".to_string(),
                detail: Some(entry_note.to_string()),
            });
            continue;
        }

        ensure_cache_subdir(&target_dir)?;
        if spec.id == "go" {
            ensure_cache_subdir(&target_dir.join("pkg-mod"))?;
            ensure_cache_subdir(&target_dir.join("build"))?;
        }

        let mut written_cfg_file: Option<String> = None;
        if effective_mechanism == CacheMechanism::NativeConfig {
            match spec.id {
                "pnpm" => {
                    let p = cfg_file.as_ref().unwrap();
                    upsert_ini_key(home, p, "store-dir", &target_str, 0o644, 0o644)?;
                    written_cfg_file = Some(p.display().to_string());
                }
                "uv" => {
                    let p = cfg_file.as_ref().unwrap();
                    upsert_uv_cache_dir(home, p, &target_str)?;
                    written_cfg_file = Some(p.display().to_string());
                }
                "npm" => {
                    let p = cfg_file.as_ref().unwrap();
                    // Clamp `.npmrc` to 0600 max because it frequently contains registry auth tokens.
                    upsert_ini_key(home, p, "cache", &target_str, 0o600, 0o600)?;
                    written_cfg_file = Some(p.display().to_string());
                }
                "go" => {
                    let p = cfg_file.as_ref().unwrap();
                    let build_dir = target_dir.join("build").display().to_string();
                    let mod_dir = target_dir.join("pkg-mod").display().to_string();
                    upsert_ini_key(home, p, "GOCACHE", &build_dir, 0o644, 0o644)?;
                    upsert_ini_key(home, p, "GOMODCACHE", &mod_dir, 0o644, 0o644)?;
                    written_cfg_file = Some(p.display().to_string());
                }
                _ => {}
            }
        }

        if !config.caches.enabled.iter().any(|e| e == spec.id) {
            config.caches.enabled.push(spec.id.to_string());
        }
        config
            .caches
            .targets
            .insert(spec.id.to_string(), target_str.clone());
        if let Some(ref wf) = written_cfg_file {
            config
                .caches
                .config_files
                .insert(spec.id.to_string(), wf.clone());
        }

        entries.push(CacheActionEntry {
            id: spec.id.to_string(),
            mechanism: effective_mechanism,
            target_path: target_str,
            config_file: written_cfg_file,
            status: "configured".to_string(),
            detail: Some(entry_note.to_string()),
        });
    }

    if !dry_run {
        config.caches.enabled.sort();
        config.caches.enabled.dedup();
    }

    Ok(CacheActionReport {
        action: "setup".to_string(),
        cache_root: cache_root.display().to_string(),
        dry_run,
        entries,
        needs_shell_init_refresh,
    })
}

/// Remove Caisson-managed cache redirects using exact per-tool tracked paths and recorded config
/// file paths (never touching non-Caisson user settings or neighboring directories).
pub fn reset_caches(
    home: &Path,
    config: &mut CaissonConfig,
    root_override: Option<&Path>,
    requested_tools: &[String],
    all: bool,
    dry_run: bool,
) -> Result<CacheActionReport> {
    reset_caches_with_env(
        home,
        config,
        root_override,
        requested_tools,
        all,
        dry_run,
        &CachePathEnv::from_process_env(),
    )
}

pub fn reset_caches_with_env(
    home: &Path,
    config: &mut CaissonConfig,
    root_override: Option<&Path>,
    requested_tools: &[String],
    all: bool,
    dry_run: bool,
    env: &CachePathEnv,
) -> Result<CacheActionReport> {
    let cache_root = resolve_cache_root(config, root_override);
    let cache_root_str = cache_root.display().to_string();

    let specs: Vec<&'static CacheToolSpec> = if !requested_tools.is_empty() {
        let mut resolved = Vec::new();
        for raw in requested_tools {
            let spec = find_tool(raw).ok_or_else(|| {
                CaissonError::Message(format!(
                    "unknown cache tool '{}'; supported tools: {}",
                    raw,
                    known_cache_tool_ids().join(", ")
                ))
            })?;
            if !resolved.iter().any(|s: &&CacheToolSpec| s.id == spec.id) {
                resolved.push(spec);
            }
        }
        resolved
    } else if all {
        KNOWN_CACHE_TOOLS.iter().collect()
    } else {
        KNOWN_CACHE_TOOLS
            .iter()
            .filter(|s| {
                let expected = config
                    .caches
                    .targets
                    .get(s.id)
                    .cloned()
                    .unwrap_or_else(|| cache_root.join(s.subdir).display().to_string());
                let cfg_path = config
                    .caches
                    .config_files
                    .get(s.id)
                    .map(PathBuf::from)
                    .or_else(|| config_file_for_with_env(home, s.id, env));
                config.caches.enabled.iter().any(|e| e == s.id)
                    || cfg_path
                        .as_deref()
                        .and_then(|p| current_native_value_at(home, p, s.id))
                        .map(|v| Path::new(&v) == Path::new(&expected))
                        .unwrap_or(false)
            })
            .collect()
    };

    let mut entries = Vec::new();
    let mut needs_shell_init_refresh = false;

    for spec in specs {
        let expected_target = config
            .caches
            .targets
            .get(spec.id)
            .cloned()
            .unwrap_or_else(|| cache_root.join(spec.subdir).display().to_string());
        // Prefer the exact native config file path we wrote during setup, even if env vars changed.
        let cfg_file = config
            .caches
            .config_files
            .get(spec.id)
            .map(PathBuf::from)
            .or_else(|| config_file_for_with_env(home, spec.id, env));

        if dry_run {
            entries.push(CacheActionEntry {
                id: spec.id.to_string(),
                mechanism: spec.mechanism,
                target_path: expected_target,
                config_file: cfg_file.map(|p| p.display().to_string()),
                status: "planned".to_string(),
                detail: Some("would remove Caisson-managed redirect".to_string()),
            });
            continue;
        }

        let mut changed = false;
        match spec.id {
            "pnpm" => {
                if let Some(ref p) = cfg_file {
                    changed |= remove_ini_key_if_exact(
                        home,
                        p,
                        "store-dir",
                        &expected_target,
                        0o644,
                        0o644,
                    )?;
                }
            }
            "uv" => {
                if let Some(ref p) = cfg_file {
                    changed |= remove_uv_cache_dir_if_exact(home, p, &expected_target)?;
                }
            }
            "npm" => {
                if let Some(ref p) = cfg_file {
                    changed |=
                        remove_ini_key_if_exact(home, p, "cache", &expected_target, 0o600, 0o600)?;
                }
            }
            "go" => {
                if let Some(ref p) = cfg_file {
                    let expected_build = Path::new(&expected_target)
                        .join("build")
                        .display()
                        .to_string();
                    let expected_mod = Path::new(&expected_target)
                        .join("pkg-mod")
                        .display()
                        .to_string();
                    changed |=
                        remove_ini_key_if_exact(home, p, "GOCACHE", &expected_build, 0o644, 0o644)?;
                    changed |= remove_ini_key_if_exact(
                        home,
                        p,
                        "GOMODCACHE",
                        &expected_mod,
                        0o644,
                        0o644,
                    )?;
                }
            }
            _ if spec.mechanism == CacheMechanism::ShellEnv
                && config.caches.enabled.iter().any(|e| e == spec.id) =>
            {
                needs_shell_init_refresh = true;
            }
            _ => {}
        }

        let before_len = config.caches.enabled.len();
        config.caches.enabled.retain(|e| e != spec.id);
        if config.caches.enabled.len() != before_len {
            changed = true;
        }
        if config.caches.targets.remove(spec.id).is_some() {
            changed = true;
        }
        if config.caches.config_files.remove(spec.id).is_some() {
            changed = true;
        }

        entries.push(CacheActionEntry {
            id: spec.id.to_string(),
            mechanism: spec.mechanism,
            target_path: expected_target,
            config_file: cfg_file.map(|p| p.display().to_string()),
            status: if changed { "reset" } else { "unchanged" }.to_string(),
            detail: None,
        });
    }

    if !dry_run && config.caches.enabled.is_empty() {
        config.caches.root = None;
    }

    Ok(CacheActionReport {
        action: "reset".to_string(),
        cache_root: cache_root_str,
        dry_run,
        entries,
        needs_shell_init_refresh,
    })
}

pub fn shell_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

/// Derive the expected volume root & `.caisson-volume.json` marker when `target` lies under `/Volumes/<vol>/...`.
fn volume_mount_and_marker_for_target(target: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut comps = target.components();
    if comps.next()? != Component::RootDir {
        return None;
    }
    if comps.next()? != Component::Normal(std::ffi::OsStr::new("Volumes")) {
        return None;
    }
    let Component::Normal(vol_name) = comps.next()? else {
        return None;
    };
    let vol_mount = PathBuf::from("/Volumes").join(vol_name);
    let marker = vol_mount.join(VOLUME_MARKER_FILENAME);
    Some((vol_mount, marker))
}

/// Render mount-guarded shell environment exports for enabled Caisson caches.
/// For `/Volumes/<name>/...` targets, verifies live mountpoint device identity (`stat -f %d`
/// differs from `/Volumes`), `.caisson-volume.json`, and the cache directory so a stale unmounted
/// directory on `/` never activates cache exports.
pub fn render_cache_env(config: &CaissonConfig, shell: ShellKind) -> String {
    if config.caches.enabled.is_empty() {
        return String::new();
    }
    struct EnvBlock {
        base: PathBuf,
        vol_guard: Option<(PathBuf, PathBuf)>,
        vars: Vec<(&'static str, PathBuf)>,
    }

    let default_cache_root = resolve_cache_root(config, None);
    let mut blocks: Vec<EnvBlock> = Vec::new();

    for id in &config.caches.enabled {
        let base = config
            .caches
            .targets
            .get(id)
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let subdir = find_tool(id).map(|t| t.subdir).unwrap_or(id.as_str());
                default_cache_root.join(subdir)
            });
        let vol_guard = volume_mount_and_marker_for_target(&base);
        let vars: Vec<(&'static str, PathBuf)> = match id.as_str() {
            "pnpm" => vec![("PNPM_STORE_DIR", base.clone())],
            "uv" => vec![("UV_CACHE_DIR", base.clone())],
            "npm" => vec![("NPM_CONFIG_CACHE", base.clone())],
            "sccache" => vec![("SCCACHE_DIR", base.clone())],
            "go" => vec![
                ("GOMODCACHE", base.join("pkg-mod")),
                ("GOCACHE", base.join("build")),
            ],
            "huggingface" => vec![("HF_HOME", base.clone())],
            "ollama" => vec![("OLLAMA_MODELS", base.clone())],
            _ => continue,
        };
        blocks.push(EnvBlock {
            base,
            vol_guard,
            vars,
        });
    }

    if blocks.is_empty() {
        return String::new();
    }

    let mut out =
        String::from("\n# Caisson shielded caches (active only when volume is mounted)\n");
    for EnvBlock {
        base,
        vol_guard,
        vars,
    } in blocks
    {
        let base_q = shell_single_quote(&base.display().to_string());
        match shell {
            ShellKind::Zsh | ShellKind::Bash => {
                if let Some((ref vol_mp, ref marker)) = vol_guard {
                    let mp_q = shell_single_quote(&vol_mp.display().to_string());
                    let m_q = shell_single_quote(&marker.display().to_string());
                    out.push_str(&format!(
                        "if [ -f {m_q} ] && [ -d {base_q} ] && [ \"$(stat -f %d {mp_q} 2>/dev/null)\" != \"$(stat -f %d /Volumes 2>/dev/null)\" ]; then\n"
                    ));
                } else {
                    out.push_str(&format!("if [ -d {base_q} ]; then\n"));
                }
                for (var, path) in vars {
                    let val_q = shell_single_quote(&path.display().to_string());
                    out.push_str(&format!("  export {var}={val_q}\n"));
                }
                out.push_str("fi\n");
            }
            ShellKind::Fish => {
                if let Some((ref vol_mp, ref marker)) = vol_guard {
                    let mp_q = shell_single_quote(&vol_mp.display().to_string());
                    let m_q = shell_single_quote(&marker.display().to_string());
                    out.push_str(&format!(
                        "if test -f {m_q}; and test -d {base_q}; and test (stat -f %d {mp_q} 2>/dev/null) != (stat -f %d /Volumes 2>/dev/null)\n"
                    ));
                } else {
                    out.push_str(&format!("if test -d {base_q}\n"));
                }
                for (var, path) in vars {
                    let val_q = shell_single_quote(&path.display().to_string());
                    out.push_str(&format!("  set -gx {var} {val_q}\n"));
                }
                out.push_str("end\n");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    #[test]
    fn setup_and_reset_native_and_env_caches_preserve_comments_and_other_settings() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let vol = dir.path().join("caisson-vol");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&vol).unwrap();
        let env = CachePathEnv::isolated();

        let pnpm_rc_path = config_file_for_with_env(&home, "pnpm", &env).unwrap();
        let uv_toml_path = config_file_for_with_env(&home, "uv", &env).unwrap();
        let npmrc_path = config_file_for_with_env(&home, "npm", &env).unwrap();
        let go_env_path = config_file_for_with_env(&home, "go", &env).unwrap();
        fs::create_dir_all(pnpm_rc_path.parent().unwrap()).unwrap();
        fs::create_dir_all(uv_toml_path.parent().unwrap()).unwrap();
        fs::create_dir_all(go_env_path.parent().unwrap()).unwrap();
        fs::write(&go_env_path, "# keep go comment\nGOPROXY=direct\n").unwrap();

        // Pre-populate user settings + comments (including quoted `"cache-dir"` key) that must be handled.
        fs::write(&pnpm_rc_path, "auto-install-peers = true\n# pnpm comment\n").unwrap();
        fs::write(
            &uv_toml_path,
            "# keep my uv comment\npython-downloads = \"manual\"\n\n[pip]\ncompile-bytecode = true\n",
        )
        .unwrap();
        fs::write(&npmrc_path, "//registry.npmjs.org/:_authToken=secret\n").unwrap();
        fs::set_permissions(&npmrc_path, fs::Permissions::from_mode(0o600)).unwrap();

        let mut cfg = CaissonConfig {
            volume_root: Some(vol.display().to_string()),
            ..Default::default()
        };

        let rep = setup_caches_with_env(
            &home,
            &mut cfg,
            None,
            &[
                "pnpm".to_string(),
                "uv".to_string(),
                "npm".to_string(),
                "sccache".to_string(),
                "go".to_string(),
                "huggingface".to_string(),
                "ollama".to_string(),
            ],
            false,
            false,
            false,
            false,
            &env,
        )
        .unwrap();

        assert_eq!(rep.entries.len(), 7);
        assert!(rep.needs_shell_init_refresh);
        assert!(vol.join("caches/pnpm").is_dir());
        assert!(vol.join("caches/uv").is_dir());
        assert!(vol.join("caches/npm").is_dir());
        assert!(vol.join("caches/sccache").is_dir());
        assert!(vol.join("caches/go/pkg-mod").is_dir());
        assert!(vol.join("caches/go/build").is_dir());

        // Verify .npmrc stayed strictly 0600!
        let npm_mode = fs::metadata(&npmrc_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(npm_mode, 0o600);

        let pnpm_rc = fs::read_to_string(&pnpm_rc_path).unwrap();
        assert!(pnpm_rc.contains("auto-install-peers = true"));
        assert!(pnpm_rc.contains("# pnpm comment"));
        assert!(pnpm_rc.contains("store-dir="));

        // Verify uv.toml preserved comments & [pip] table!
        let uv_toml = fs::read_to_string(&uv_toml_path).unwrap();
        assert!(uv_toml.contains("# keep my uv comment"));
        assert!(uv_toml.contains("python-downloads = \"manual\""));
        assert!(uv_toml.contains("[pip]"));
        assert!(uv_toml.contains("cache-dir = "));
        assert!(toml::from_str::<toml::Value>(&uv_toml).is_ok());

        let npmrc = fs::read_to_string(&npmrc_path).unwrap();
        assert!(npmrc.contains("_authToken=secret"));
        assert!(npmrc.contains("cache="));

        let go_env = fs::read_to_string(&go_env_path).unwrap();
        assert!(go_env.contains("# keep go comment"));
        assert!(go_env.contains("GOPROXY=direct"));
        assert!(go_env.contains("GOCACHE="));
        assert!(go_env.contains("GOMODCACHE="));

        // Inspect reflects configured state.
        let status = inspect_caches_with_env(&home, &cfg, None, false, false, &env);
        assert!(status.tools.iter().all(|t| t.configured));

        // Reset removes from the exact recorded config files even if XDG/GOENV env changes later!
        let shifted_env = CachePathEnv {
            xdg_config_home: Some(dir.path().join("other-xdg")),
            npm_config_userconfig: Some(dir.path().join("other-npmrc")),
            goenv: Some(dir.path().join("other-go-env")),
        };
        let reset =
            reset_caches_with_env(&home, &mut cfg, None, &[], true, false, &shifted_env).unwrap();
        assert!(reset.entries.iter().all(|e| e.status == "reset"));
        assert!(cfg.caches.enabled.is_empty());
        assert!(cfg.caches.targets.is_empty());
        assert!(cfg.caches.config_files.is_empty());

        let pnpm_after = fs::read_to_string(&pnpm_rc_path).unwrap();
        assert!(pnpm_after.contains("auto-install-peers = true"));
        assert!(!pnpm_after.contains("store-dir="));

        let uv_after = fs::read_to_string(&uv_toml_path).unwrap();
        assert!(uv_after.contains("# keep my uv comment"));
        assert!(uv_after.contains("[pip]"));
        assert!(!uv_after.contains("cache-dir"));

        let npm_after = fs::read_to_string(&npmrc_path).unwrap();
        assert!(npm_after.contains("_authToken=secret"));
        assert!(!npm_after.contains("cache="));

        let go_after = fs::read_to_string(&go_env_path).unwrap();
        assert!(go_after.contains("# keep go comment"));
        assert!(go_after.contains("GOPROXY=direct"));
        assert!(!go_after.contains("GOCACHE="));
        assert!(!go_after.contains("GOMODCACHE="));
    }

    #[test]
    fn uv_toml_handles_quoted_cache_dir_key_on_forced_setup_and_reset() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let vol = dir.path().join("vol");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&vol).unwrap();
        let env = CachePathEnv::isolated();

        let uv_path = config_file_for_with_env(&home, "uv", &env).unwrap();
        fs::create_dir_all(uv_path.parent().unwrap()).unwrap();
        fs::write(&uv_path, "\"cache-dir\" = \"/custom/uv\"\n").unwrap();

        let mut cfg = CaissonConfig {
            volume_root: Some(vol.display().to_string()),
            ..Default::default()
        };

        let forced = setup_caches_with_env(
            &home,
            &mut cfg,
            None,
            &["uv".to_string()],
            false,
            true,
            false,
            false,
            &env,
        )
        .unwrap();
        assert_eq!(forced.entries[0].status, "configured");
        let content = fs::read_to_string(&uv_path).unwrap();
        assert!(toml::from_str::<toml::Value>(&content).is_ok());
        assert_eq!(content.matches("cache-dir").count(), 1);

        let reset = reset_caches_with_env(
            &home,
            &mut cfg,
            None,
            &["uv".to_string()],
            false,
            false,
            &env,
        )
        .unwrap();
        assert_eq!(reset.entries[0].status, "reset");
        assert!(!fs::read_to_string(&uv_path).unwrap().contains("cache-dir"));
    }

    #[test]
    fn setup_caches_preserves_custom_override_unless_forced_and_reset_uses_exact_match() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let vol = dir.path().join("vol");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&vol).unwrap();
        let env = CachePathEnv::isolated();

        let pnpm_rc = config_file_for_with_env(&home, "pnpm", &env).unwrap();
        fs::create_dir_all(pnpm_rc.parent().unwrap()).unwrap();
        let sibling_backup = format!("{}-backup/pnpm", vol.join("caches").display());
        fs::write(&pnpm_rc, format!("store-dir = {sibling_backup}\n")).unwrap();

        let mut cfg = CaissonConfig {
            volume_root: Some(vol.display().to_string()),
            ..Default::default()
        };

        // Without `--force`, setup must skip the user's custom store-dir.
        let rep = setup_caches_with_env(
            &home,
            &mut cfg,
            None,
            &["pnpm".to_string()],
            false,
            false,
            false,
            false,
            &env,
        )
        .unwrap();
        assert_eq!(rep.entries[0].status, "skipped");
        assert!(fs::read_to_string(&pnpm_rc)
            .unwrap()
            .contains(&sibling_backup));

        // Reset must NOT delete `caches-backup/pnpm` (exact path check, not loose string prefix!).
        let reset = reset_caches_with_env(
            &home,
            &mut cfg,
            None,
            &["pnpm".to_string()],
            false,
            false,
            &env,
        )
        .unwrap();
        assert_eq!(reset.entries[0].status, "unchanged");
        assert!(fs::read_to_string(&pnpm_rc)
            .unwrap()
            .contains(&sibling_backup));

        // With `--force`, setup overwrites cleanly (and replaces `store-dir = ...` without duplicating).
        let forced = setup_caches_with_env(
            &home,
            &mut cfg,
            None,
            &["pnpm".to_string()],
            false,
            true,
            false,
            false,
            &env,
        )
        .unwrap();
        assert_eq!(forced.entries[0].status, "configured");
        let after = fs::read_to_string(&pnpm_rc).unwrap();
        assert_eq!(
            after
                .lines()
                .filter(|l| l.trim().starts_with("store-dir"))
                .count(),
            1
        );
    }

    #[test]
    fn setup_caches_refuses_symlinked_file_and_symlinked_parent_dir() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let vol = dir.path().join("vol");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&vol).unwrap();
        let env = CachePathEnv::isolated();

        // 1. Symlinked leaf file (`.npmrc`)
        let external = dir.path().join("dotfiles-npmrc");
        fs::write(&external, "registry=https://example.com\n").unwrap();
        symlink(&external, home.join(".npmrc")).unwrap();

        let mut cfg = CaissonConfig {
            volume_root: Some(vol.display().to_string()),
            ..Default::default()
        };

        let err = setup_caches_with_env(
            &home,
            &mut cfg,
            None,
            &["npm".to_string()],
            false,
            false,
            false,
            false,
            &env,
        )
        .unwrap_err();
        assert!(err.to_string().contains("symlinked config file"));

        // 2. Symlinked parent directory for uv config
        let ext_cfg_dir = dir.path().join("dotfiles-config");
        fs::create_dir_all(&ext_cfg_dir).unwrap();
        let uv_path = config_file_for_with_env(&home, "uv", &env).unwrap();
        let uv_parent = uv_path.parent().unwrap();
        fs::create_dir_all(uv_parent.parent().unwrap()).unwrap();
        symlink(&ext_cfg_dir, uv_parent).unwrap();

        let err2 = setup_caches_with_env(
            &home,
            &mut cfg,
            None,
            &["uv".to_string()],
            false,
            false,
            false,
            false,
            &env,
        )
        .unwrap_err();
        assert!(err2.to_string().contains("symlinked parent directory"));

        // 3. Reject `..` parent traversal in pinned directory walker
        assert!(open_pinned_parent_dir(&home, &home.join("a/../.npmrc"), false).is_err());
    }

    #[test]
    fn shell_env_guards_volumes_targets_with_live_mount_device_and_marker_check() {
        let mut cfg = CaissonConfig::default();
        cfg.caches.enabled = vec!["sccache".to_string(), "go".to_string()];
        cfg.caches.targets.insert(
            "sccache".to_string(),
            "/Volumes/caisson/caches/sccache".to_string(),
        );
        cfg.caches.targets.insert(
            "go".to_string(),
            "/Volumes/caisson-ssd/caches/go".to_string(),
        );

        let zsh = render_cache_env(&cfg, ShellKind::Zsh);
        assert!(zsh.contains("[ -f '/Volumes/caisson/.caisson-volume.json' ] && [ -d '/Volumes/caisson/caches/sccache' ] && [ \"$(stat -f %d '/Volumes/caisson' 2>/dev/null)\" != \"$(stat -f %d /Volumes 2>/dev/null)\" ]"));
        assert!(zsh.contains("'/Volumes/caisson-ssd/.caisson-volume.json'"));

        let fish = render_cache_env(&cfg, ShellKind::Fish);
        assert!(fish.contains("if test -f '/Volumes/caisson/.caisson-volume.json'; and test -d '/Volumes/caisson/caches/sccache'; and test (stat -f %d '/Volumes/caisson' 2>/dev/null) != (stat -f %d /Volumes 2>/dev/null)"));
    }

    #[test]
    fn setup_and_reset_ml_model_caches_huggingface_alias_and_ollama() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let vol = dir.path().join("caisson-vol");
        fs::create_dir_all(home.join(".cache/huggingface")).unwrap();
        fs::create_dir_all(home.join(".ollama/models")).unwrap();
        fs::create_dir_all(&vol).unwrap();
        let env = CachePathEnv::isolated();

        let mut cfg = CaissonConfig {
            volume_root: Some(vol.display().to_string()),
            ..Default::default()
        };

        // Detection works from legacy cache directories without binaries on PATH.
        let status_before = inspect_caches_with_env(&home, &cfg, None, false, false, &env);
        let hf = status_before
            .tools
            .iter()
            .find(|t| t.id == "huggingface")
            .unwrap();
        let ollama = status_before
            .tools
            .iter()
            .find(|t| t.id == "ollama")
            .unwrap();
        assert!(hf.detected);
        assert_eq!(hf.category, CacheCategory::MlModel);
        assert!(ollama.detected);
        assert_eq!(ollama.category, CacheCategory::MlModel);

        // Setup accepts `hf` alias and deduplicates against `huggingface`.
        let rep = setup_caches_with_env(
            &home,
            &mut cfg,
            None,
            &[
                "hf".to_string(),
                "huggingface".to_string(),
                "ollama".to_string(),
            ],
            false,
            false,
            false,
            false,
            &env,
        )
        .unwrap();
        assert!(rep.needs_shell_init_refresh);
        assert_eq!(rep.entries.len(), 2);
        assert_eq!(rep.entries[0].id, "huggingface");
        assert_eq!(rep.entries[1].id, "ollama");
        assert!(vol.join("caches/huggingface").is_dir());
        assert!(vol.join("caches/ollama").is_dir());

        // Shell exports emit HF_HOME and OLLAMA_MODELS cleanly for zsh and fish.
        let zsh = render_cache_env(&cfg, ShellKind::Zsh);
        assert!(zsh.contains("export HF_HOME="));
        assert!(zsh.contains("export OLLAMA_MODELS="));
        let fish = render_cache_env(&cfg, ShellKind::Fish);
        assert!(fish.contains("set -gx HF_HOME "));
        assert!(fish.contains("set -gx OLLAMA_MODELS "));

        // Reset clears both and signals shell-init refresh.
        let reset = reset_caches_with_env(
            &home,
            &mut cfg,
            None,
            &["hf".to_string(), "ollama".to_string()],
            false,
            false,
            &env,
        )
        .unwrap();
        assert!(reset.needs_shell_init_refresh);
        assert!(cfg.caches.enabled.is_empty());
    }
}
