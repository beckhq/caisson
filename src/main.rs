use caisson::agents::{
    auto_sync_installed_skills, dismiss_agents, inspect_agents, install_agent_skills,
    maybe_notify_new_agents, prompt_interactive_agent_setup, resolve_user_home,
    sync_installed_agent_skills, uninstall_agent_skills, AGENTS_MD_SNIPPET,
};
use caisson::apfs::clonefile::clone_path;
use caisson::apfs::shield::ShieldStepResult;
use caisson::apfs::volume::{
    adopt_volume, build_status_report_with_options, create_volume, destroy_volume,
    discover_unregistered_caisson_volumes, list_registered_volumes_with_options,
    sanitize_display_label, shield_volume, CreateVolumeOptions, QuotaSpec, VolumeBreakdown,
};
use caisson::bench::{format_bench_human, run_bench, BenchOptions};
use caisson::cache::{
    inspect_caches, render_cache_env, reset_caches, setup_caches, shell_single_quote,
};
use caisson::cli::{
    AgentCommands, CacheCommands, Cli, Commands, ConfigCommands, DaemonCommands, ShellKind,
    T3Commands, VolCommands, WtCommands,
};
use caisson::config::CaissonConfig;
use caisson::daemon::launchd::{
    daemon_status, install_daemon, mount_all, uninstall_daemon, LAUNCH_DAEMON_PLIST_PATH,
};
use caisson::doctor::{format_doctor_human, run_doctor};
use caisson::error::{CaissonError, Result};
use caisson::registry::{VolumeRegistry, VolumeTier};
use caisson::setup::{run_setup, SetupOptions};
use caisson::t3::{format_t3_next_steps, is_t3_installed, run_t3_setup, T3SetupOptions};
use caisson::tui::{is_interactive_tty, multi_select, Palette, ToggleOption};
use caisson::units::format_bytes;
use caisson::watch::{run_watch, WatchOptions};
use caisson::worktree::manager::{
    run_gc, wt_add, wt_hydrate, wt_ls, wt_path, wt_prune, wt_rm, wt_seed, WtAddOptions,
    WtHydrateOptions, WtPruneOptions, WtSeedOptions,
};
use clap::{CommandFactory, Parser};
use clap_complete::{generate, Shell};
use serde::Serialize;
use std::io;
use std::path::Path;
use std::process::ExitCode;

#[derive(Serialize)]
struct ErrorPayload<'a> {
    error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    quota_violation: Option<&'a caisson::error::QuotaViolation>,
}

fn print_shield_steps(steps: &[ShieldStepResult], indent: &str) {
    for step in steps {
        if let Some(ref cmd) = step.command {
            println!("{indent}- [{}] {}: {}", step.status, step.step, cmd);
        } else {
            println!("{indent}- [{}] {}", step.status, step.step);
        }
        if matches!(step.status.as_str(), "warning" | "skipped") {
            if let Some(ref detail) = step.detail {
                println!("{indent}    {detail}");
            }
        }
    }
}

fn print_shield_warning_summary(steps: &[ShieldStepResult], target: &str) {
    let warnings: Vec<&ShieldStepResult> = steps.iter().filter(|s| s.status == "warning").collect();
    if warnings.is_empty() {
        return;
    }
    let names: Vec<&str> = warnings.iter().map(|s| s.step.as_str()).collect();
    let needs_fda = warnings.iter().any(|s| {
        s.detail
            .as_deref()
            .map(|d| d.contains("Full Disk Access") || d.contains("TCC"))
            .unwrap_or(false)
    });
    println!(
        "\nWARNING: {} shield step(s) degraded ({}).",
        warnings.len(),
        names.join(", ")
    );
    if needs_fda {
        println!(
            "  1. Enable Full Disk Access for your terminal in System Settings -> Privacy & Security -> Full Disk Access."
        );
        println!("  2. Quit and reopen your terminal.");
        println!(
            "  3. Re-run `sudo caisson vol shield {target}` (no manual `rm -rf .Trashes` needed)."
        );
    } else {
        println!("  Re-run `sudo caisson vol shield {target}` after resolving the warning above.");
    }
}

fn print_volume_breakdown(breakdown: &VolumeBreakdown, indent: &str, show_sizes: bool) {
    if breakdown.buckets.is_empty() {
        return;
    }
    if show_sizes {
        for b in &breakdown.buckets {
            let sz = b
                .bytes
                .map(format_bytes)
                .unwrap_or_else(|| "unknown".to_string());
            println!(
                "{indent}{:<15} {:>10}  ({} item(s))",
                b.name, sz, b.item_count
            );
        }
        println!(
            "{indent}(per-bucket sizes are non-additive `du -skx` estimates; APFS CoW clones share blocks)"
        );
    } else {
        let parts: Vec<String> = breakdown
            .buckets
            .iter()
            .map(|b| format!("{}={}", b.name, b.item_count))
            .collect();
        println!("{indent}buckets: {}", parts.join(", "));
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = cli.json;

    match dispatch(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if json {
                let payload = match &err {
                    CaissonError::QuotaExceeded { violation, .. } => ErrorPayload {
                        error: err.to_string(),
                        quota_violation: Some(violation),
                    },
                    _ => ErrorPayload {
                        error: err.to_string(),
                        quota_violation: None,
                    },
                };
                if let Ok(rendered) = serde_json::to_string_pretty(&payload) {
                    println!("{rendered}");
                } else {
                    eprintln!("error: {err}");
                }
            } else {
                eprintln!("error: {err}");
                if let CaissonError::QuotaExceeded { violation, .. } = &err {
                    eprintln!(
                        "  current: {} | limit: {}",
                        violation.current, violation.limit
                    );
                    if violation.reclaimable_worktrees > 0 {
                        eprintln!(
                            "  reclaimable inactive worktrees: {}",
                            violation.reclaimable_worktrees
                        );
                    }
                    eprintln!("  hint: run `{}`", violation.suggested_command);
                }
            }
            ExitCode::FAILURE
        }
    }
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn dispatch(cli: Cli) -> Result<()> {
    let json = cli.json;
    let registry_path = VolumeRegistry::default_path();
    let config_path = CaissonConfig::default_path();

    match cli.command {
        Commands::Setup {
            dry_run,
            no_daemon,
            no_shell,
            no_agents,
            no_t3,
            no_caches,
            no_probe,
        } => {
            let report = run_setup(
                &registry_path,
                &config_path,
                &SetupOptions {
                    dry_run,
                    no_daemon,
                    no_shell,
                    no_agents,
                    no_t3,
                    no_caches,
                    no_probe,
                },
            )?;
            if json {
                print_json(&report)?;
            }
        }

        Commands::Init {
            name,
            quota,
            no_quota,
            case_sensitive,
            nobrowse,
            container,
            on,
            mount,
            dry_run,
            no_agents,
        } => {
            let quota_spec = if no_quota {
                QuotaSpec::None
            } else {
                QuotaSpec::parse(&quota)?
            };
            let report = create_volume(
                &CreateVolumeOptions {
                    name,
                    tier: VolumeTier::Tier1,
                    container,
                    on_volume: on,
                    mount_point: mount,
                    quota: quota_spec,
                    case_sensitive,
                    nobrowse,
                    dry_run,
                },
                &registry_path,
            )?;
            if json {
                print_json(&report)?;
            } else {
                let prefix = if report.dry_run { "[dry-run] " } else { "" };
                println!(
                    "{prefix}Tier-1 volume '{}' -> {} (container {})",
                    report.name, report.mount_point, report.container
                );
                println!("  command: {}", report.diskutil_command);
                match report.quota_bytes {
                    Some(q) => println!("  hard APFS quota: {}", format_bytes(q)),
                    None => println!("  hard APFS quota: none"),
                }
                if let Some(ref uuid) = report.uuid {
                    println!("  uuid: {uuid}");
                }
                println!("  shields ({} steps):", report.shield_report.steps.len());
                print_shield_steps(&report.shield_report.steps, "    ");
                if !dry_run {
                    print_shield_warning_summary(&report.shield_report.steps, &report.name);
                    let home = resolve_user_home();
                    if !no_agents {
                        let mut cfg = CaissonConfig::load_from(&config_path)?;
                        if let Some(agent_report) =
                            prompt_interactive_agent_setup(&home, &config_path, &mut cfg)?
                        {
                            println!(
                                "Installed Caisson skill for {} agent(s):",
                                agent_report.targets.len()
                            );
                            for t in &agent_report.targets {
                                println!("  - {} -> {}", t.id, t.skill_path);
                            }
                        }
                    }
                    if is_t3_installed(&home) {
                        println!(
                            "\n{}",
                            format_t3_next_steps(
                                &Path::new(&report.mount_point).join("t3-worktrees")
                            )
                        );
                    }
                }
            }
        }

        Commands::Vol { action } => match action {
            VolCommands::Create {
                name,
                quota,
                case_sensitive,
                nobrowse,
                container,
                on,
                mount,
                dry_run,
            } => {
                let quota_spec = match quota {
                    Some(ref q) => QuotaSpec::parse(q)?,
                    None => QuotaSpec::None,
                };
                let report = create_volume(
                    &CreateVolumeOptions {
                        name,
                        tier: VolumeTier::Tier2,
                        container,
                        on_volume: on,
                        mount_point: mount,
                        quota: quota_spec,
                        case_sensitive,
                        nobrowse,
                        dry_run,
                    },
                    &registry_path,
                )?;
                if json {
                    print_json(&report)?;
                } else {
                    let prefix = if report.dry_run { "[dry-run] " } else { "" };
                    println!(
                        "{prefix}Tier-2 volume '{}' -> {} (container {})",
                        report.name, report.mount_point, report.container
                    );
                    println!("  command: {}", report.diskutil_command);
                    match report.quota_bytes {
                        Some(q) => println!("  hard APFS quota: {}", format_bytes(q)),
                        None => println!("  hard APFS quota: none"),
                    }
                    if let Some(ref uuid) = report.uuid {
                        println!("  uuid: {uuid}");
                    }
                    println!("  shields ({} steps):", report.shield_report.steps.len());
                    print_shield_steps(&report.shield_report.steps, "    ");
                    if !dry_run {
                        print_shield_warning_summary(&report.shield_report.steps, &report.name);
                        let home = resolve_user_home();
                        if is_t3_installed(&home) {
                            println!(
                                "\n{}",
                                format_t3_next_steps(
                                    &Path::new(&report.mount_point).join("t3-worktrees")
                                )
                            );
                        }
                    }
                }
            }

            VolCommands::Ls { breakdown } => {
                let volumes = list_registered_volumes_with_options(&registry_path, breakdown)?;
                if json {
                    print_json(&volumes)?;
                } else if volumes.is_empty() {
                    let custom_reg = std::env::var("CAISSON_REGISTRY")
                        .ok()
                        .filter(|s| !s.trim().is_empty());
                    let unregistered = discover_unregistered_caisson_volumes(&volumes);
                    if let Some(ref reg_override) = custom_reg {
                        println!("No Caisson volumes registered in {reg_override}.");
                    } else {
                        println!("No Caisson volumes registered.");
                    }
                    if !unregistered.is_empty() {
                        println!(
                            "Found {} existing Caisson volume(s) mounted on disk not listed in this registry:",
                            unregistered.len()
                        );
                        for (path, marker) in &unregistered {
                            let raw_path = path.display().to_string();
                            let clean_path = sanitize_display_label(&raw_path);
                            println!(
                                "  - '{}' ({}) -> {}",
                                sanitize_display_label(&marker.name),
                                sanitize_display_label(&marker.uuid),
                                clean_path
                            );
                            if !raw_path.chars().any(|c| c.is_control()) && path.to_str().is_some()
                            {
                                let quoted_path = shell_single_quote(&raw_path);
                                println!("      adopt: sudo caisson vol adopt {quoted_path}");
                            }
                        }
                        if custom_reg.is_some() {
                            println!(
                                "Hint: unset `CAISSON_REGISTRY` to view the default system registry."
                            );
                        }
                    } else if custom_reg.is_none() {
                        println!("Run `caisson setup` or `sudo caisson init` to create one.");
                    }
                } else {
                    println!(
                        "{:<18} {:<7} {:<10} {:<10} {:<10} MOUNT",
                        "NAME", "TIER", "USED", "QUOTA", "SHIELDS"
                    );
                    for v in &volumes {
                        let tier = match v.tier {
                            VolumeTier::Tier1 => "tier-1",
                            VolumeTier::Tier2 => "tier-2",
                        };
                        let quota_str = v
                            .quota_bytes
                            .map(format_bytes)
                            .unwrap_or_else(|| "none".to_string());
                        let shields = if !v.mounted {
                            "unmounted"
                        } else if v.shields.all_healthy {
                            "healthy"
                        } else {
                            "degraded"
                        };
                        println!(
                            "{:<18} {:<7} {:<10} {:<10} {:<10} {}",
                            v.name,
                            tier,
                            format_bytes(v.used_bytes),
                            quota_str,
                            shields,
                            v.mount_point
                        );
                        if breakdown {
                            if let Some(ref bd) = v.breakdown {
                                print_volume_breakdown(bd, "    ", true);
                            }
                        }
                    }
                }
            }

            VolCommands::Adopt {
                mount_point,
                name,
                dry_run,
            } => {
                let report = adopt_volume(&mount_point, name.as_deref(), &registry_path, dry_run)?;
                if json {
                    print_json(&report)?;
                } else {
                    let prefix = if report.dry_run { "[dry-run] " } else { "" };
                    if report.already_registered {
                        println!(
                            "{prefix}Volume '{}' ({}) at {} is already registered.",
                            report.name, report.uuid, report.mount_point
                        );
                    } else {
                        println!(
                            "{prefix}Adopted volume '{}' ({}) at {} (container {}, external={})",
                            report.name,
                            report.uuid,
                            report.mount_point,
                            report.container,
                            report.is_external
                        );
                        if !report.dry_run {
                            println!(
                                "  next: run `sudo caisson vol shield {}` and `sudo caisson daemon install` if shields/daemon are not active on this Mac.",
                                report.name
                            );
                        }
                    }
                }
            }

            VolCommands::Shield {
                target,
                nobrowse,
                dry_run,
            } => {
                let nb = nobrowse.then_some(true);
                let report = shield_volume(&target, &registry_path, nb, dry_run)?;
                if json {
                    print_json(&report)?;
                } else {
                    let prefix = if report.dry_run { "[dry-run] " } else { "" };
                    println!("{prefix}Shielded {}:", report.mount_point);
                    print_shield_steps(&report.steps, "  ");
                    if !report.dry_run {
                        print_shield_warning_summary(&report.steps, &target);
                    }
                }
            }

            VolCommands::Destroy {
                target,
                yes,
                dry_run,
            } => {
                let report = destroy_volume(&target, &registry_path, yes, dry_run)?;
                if json {
                    print_json(&report)?;
                } else {
                    let prefix = if report.dry_run { "[dry-run] " } else { "" };
                    println!(
                        "{prefix}Destroyed volume '{}' ({} / {}): triple-check safety guard passed",
                        report.name, report.uuid, report.device_identifier
                    );
                    if report.dry_run {
                        println!("  command: {}", report.command);
                    }
                }
            }
        },

        Commands::Status { breakdown } => {
            auto_sync_installed_skills(&config_path, json);
            let config = CaissonConfig::load_from(&config_path)?;
            let status = build_status_report_with_options(&registry_path, &config, breakdown)?;
            if json {
                print_json(&status)?;
            } else {
                if !status.containers.is_empty() {
                    println!("Containers:  {} APFS container(s)", status.containers.len());
                    for c in &status.containers {
                        let loc = if c.internal { "internal" } else { "external" };
                        let mounts = if c.mount_points.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", c.mount_points.join(", "))
                        };
                        println!(
                            "  - {} ({}, {} free / {} total, {} vols){}",
                            c.container_reference,
                            loc,
                            format_bytes(c.capacity_free),
                            format_bytes(c.capacity_ceiling),
                            c.volume_count,
                            mounts
                        );
                    }
                } else if let Some(ref c) = status.internal_container {
                    println!(
                        "Container:   {} ({} free / {} total, {} volumes)",
                        c.container_reference,
                        format_bytes(c.capacity_free),
                        format_bytes(c.capacity_ceiling),
                        c.volume_count
                    );
                }
                println!(
                    "Tier-1 root: {} ({})",
                    status.tier1_root,
                    if status.tier1_root_exists {
                        "present"
                    } else {
                        "not initialized"
                    }
                );
                println!(
                    "Boot daemon: {} (installed={}, loaded={})",
                    status.daemon.label, status.daemon.installed, status.daemon.loaded
                );
                println!(
                    "Soft quotas: max_per_repo={}, max_total={}, soft_disk={}, min_host_free={}",
                    status.config.quotas.max_worktrees_per_repo,
                    status.config.quotas.max_worktrees_total,
                    status.config.quotas.soft_disk_limit,
                    status.config.quotas.min_host_free
                );
                if !status.config.caches.enabled.is_empty() {
                    println!(
                        "Caches:      {} (root: {})",
                        status.config.caches.enabled.join(", "),
                        caisson::cache::resolve_cache_root(&status.config, None).display()
                    );
                }
                println!("Volumes:     {} registered", status.volumes.len());
                for v in &status.volumes {
                    println!(
                        "  - {} ({}) used={} shields={}",
                        v.name,
                        v.mount_point,
                        format_bytes(v.used_bytes),
                        if v.shields.all_healthy {
                            "healthy"
                        } else {
                            "degraded"
                        }
                    );
                    if let Some(ref bd) = v.breakdown {
                        print_volume_breakdown(bd, "      ", breakdown);
                    }
                }
                maybe_notify_new_agents(&config, json);
            }
        }

        Commands::Cache { action } => {
            let home = resolve_user_home();
            let mut cfg = CaissonConfig::load_from(&config_path)?;
            match action {
                CacheCommands::Status { fast } => {
                    let report = inspect_caches(&home, &cfg, None, !fast, true);
                    if json {
                        print_json(&report)?;
                    } else {
                        println!(
                            "Cache root: {} ({})",
                            report.cache_root,
                            if report.cache_root_mounted {
                                "mounted"
                            } else {
                                "not mounted"
                            }
                        );
                        println!(
                            "{:<12} {:<10} {:<12} {:<14} {:<12} LEGACY ON /",
                            "TOOL", "DETECTED", "STATE", "MECHANISM", "CAISSON"
                        );
                        for t in &report.tools {
                            let state = if t.active_on_caisson {
                                "shielded"
                            } else if t.configured {
                                "configured"
                            } else if t.detected {
                                "unshielded"
                            } else {
                                "not-found"
                            };
                            let mech = match t.mechanism {
                                caisson::cache::CacheMechanism::NativeConfig => "native-cfg",
                                caisson::cache::CacheMechanism::ShellEnv => "shell-env",
                            };
                            let caisson_sz = t
                                .caisson_bytes
                                .map(format_bytes)
                                .unwrap_or_else(|| "-".to_string());
                            let legacy_col = if t.legacy_paths_on_root.is_empty() {
                                "-".to_string()
                            } else if let Some(lb) = t.legacy_bytes {
                                format!(
                                    "{} ({})",
                                    format_bytes(lb),
                                    t.legacy_paths_on_root.join(", ")
                                )
                            } else {
                                t.legacy_paths_on_root.join(", ")
                            };
                            println!(
                                "{:<12} {:<10} {:<12} {:<14} {:<12} {}",
                                t.id, t.detected, state, mech, caisson_sz, legacy_col
                            );
                        }
                    }
                }

                CacheCommands::Setup {
                    tools,
                    all,
                    root,
                    force,
                    dry_run,
                    yes,
                } => {
                    let prompted_interactive =
                        tools.is_empty() && !all && !yes && !json && is_interactive_tty();
                    let selected_tools = if prompted_interactive {
                        let status = inspect_caches(&home, &cfg, root.as_deref(), false, true);
                        let candidates: Vec<_> = status
                            .tools
                            .iter()
                            .filter(|t| t.detected || !t.legacy_paths_on_root.is_empty())
                            .collect();
                        if candidates.is_empty() {
                            Vec::new()
                        } else {
                            let pal = Palette::auto();
                            let mut toggles: Vec<ToggleOption> = candidates
                                .iter()
                                .map(|t| ToggleOption {
                                    label: format!("{} ({})", t.id, t.display_name),
                                    detail: Some(if t.has_custom_override {
                                        format!(
                                            "custom path set (`{}`); pass `--force` to overwrite",
                                            t.current_configured_value.as_deref().unwrap_or("")
                                        )
                                    } else {
                                        t.note.clone()
                                    }),
                                    checked: !t.has_custom_override,
                                })
                                .collect();
                            multi_select(
                                &format!(
                                    "Select package/build caches to redirect into `{}`:",
                                    status.cache_root
                                ),
                                &mut toggles,
                                &pal,
                            )?;
                            toggles
                                .iter()
                                .enumerate()
                                .filter(|(_, opt)| opt.checked)
                                .map(|(i, _)| candidates[i].id.clone())
                                .collect()
                        }
                    } else {
                        tools
                    };

                    let use_all_detected =
                        all || (!prompted_interactive && selected_tools.is_empty());
                    let prev_cfg = cfg.clone();
                    let setup_res = setup_caches(
                        &home,
                        &mut cfg,
                        root.as_deref(),
                        &selected_tools,
                        use_all_detected,
                        force,
                        dry_run,
                        true,
                    );
                    if !dry_run && cfg != prev_cfg {
                        cfg.save_to(&config_path)?;
                    }
                    let report = setup_res?;
                    if json {
                        print_json(&report)?;
                    } else if report.entries.is_empty() {
                        println!(
                            "No supported cache tools selected or detected (pass explicit tool IDs: {}).",
                            caisson::cache::known_cache_tool_ids().join(", ")
                        );
                    } else {
                        let prefix = if report.dry_run { "[dry-run] " } else { "" };
                        println!("{prefix}Cache root: {}", report.cache_root);
                        for e in &report.entries {
                            if let Some(ref cf) = e.config_file {
                                println!(
                                    "  - [{}] {} -> {} (config: {})",
                                    e.status, e.id, e.target_path, cf
                                );
                            } else {
                                println!(
                                    "  - [{}] {} -> {} (via shell-init)",
                                    e.status, e.id, e.target_path
                                );
                            }
                            if e.status == "skipped" || e.id == "ollama" {
                                if let Some(ref d) = e.detail {
                                    println!("      {d}");
                                }
                            }
                        }
                        if report.needs_shell_init_refresh {
                            println!(
                                "note: env-based caches (`sccache` / `huggingface` / `ollama` / `pnpm` 11+) activate in new shells via `eval \"$(caisson shell-init zsh)\"` (or `caisson cache env zsh`)."
                            );
                        }
                    }
                }

                CacheCommands::Reset {
                    tools,
                    all,
                    dry_run,
                } => {
                    let prev_cfg = cfg.clone();
                    let reset_res = reset_caches(&home, &mut cfg, None, &tools, all, dry_run);
                    if !dry_run && cfg != prev_cfg {
                        cfg.save_to(&config_path)?;
                    }
                    let report = reset_res?;
                    if json {
                        print_json(&report)?;
                    } else if report.entries.is_empty() {
                        println!("No Caisson-managed caches configured.");
                    } else {
                        let prefix = if report.dry_run { "[dry-run] " } else { "" };
                        for e in &report.entries {
                            println!("  - [{}] {} ({})", e.status, e.id, e.target_path);
                        }
                        if report.needs_shell_init_refresh {
                            println!("{prefix}Restart your shell to clear exported env vars.");
                        }
                    }
                }

                CacheCommands::Env { shell } => {
                    let snippet = render_cache_env(&cfg, shell);
                    print!("{snippet}");
                }
            }
        }

        Commands::Daemon { action } => {
            let plist_path = Path::new(LAUNCH_DAEMON_PLIST_PATH);
            match action {
                DaemonCommands::Install { bin, dry_run } => {
                    let report = install_daemon(bin.as_deref(), plist_path, dry_run)?;
                    if json {
                        print_json(&report)?;
                    } else {
                        let prefix = if report.dry_run { "[dry-run] " } else { "" };
                        println!(
                            "{prefix}LaunchDaemon {} -> {}",
                            report.label, report.plist_path
                        );
                        for cmd in &report.commands {
                            println!("  - {cmd}");
                        }
                    }
                }
                DaemonCommands::Uninstall { dry_run } => {
                    let report = uninstall_daemon(plist_path, dry_run)?;
                    if json {
                        print_json(&report)?;
                    } else {
                        let prefix = if report.dry_run { "[dry-run] " } else { "" };
                        println!(
                            "{prefix}Removed LaunchDaemon {} ({})",
                            report.label, report.plist_path
                        );
                        for cmd in &report.commands {
                            println!("  - {cmd}");
                        }
                    }
                }
                DaemonCommands::Status => {
                    let status = daemon_status(plist_path);
                    if json {
                        print_json(&status)?;
                    } else {
                        println!("Label:     {}", status.label);
                        println!("Plist:     {}", status.plist_path);
                        println!("Installed: {}", status.installed);
                        println!("Loaded:    {}", status.loaded);
                        if !status.program_arguments.is_empty() {
                            println!("Command:   {}", status.program_arguments.join(" "));
                        }
                    }
                }
            }
        }

        Commands::MountAll { dry_run } => {
            let report = mount_all(&registry_path, dry_run)?;
            if json {
                print_json(&report)?;
            } else {
                let prefix = if report.dry_run { "[dry-run] " } else { "" };
                if report.volumes.is_empty() {
                    println!("{prefix}No registered Caisson volumes to mount.");
                } else {
                    for v in &report.volumes {
                        if let Some(ref err) = v.error {
                            println!("{prefix}{} ({}): ERROR {err}", v.name, v.mount_point);
                        } else {
                            println!(
                                "{prefix}{} ({}): {}",
                                v.name, v.mount_point, v.mounted_action
                            );
                        }
                    }
                }
            }
            if report.has_errors() {
                return Err(CaissonError::Message(
                    "one or more volumes failed during `mount-all`".to_string(),
                ));
            }
        }

        Commands::Config { action } => match action {
            ConfigCommands::Show => {
                let cfg = CaissonConfig::load_from(&config_path)?;
                if json {
                    print_json(&cfg)?;
                } else {
                    println!("# {}", config_path.display());
                    print!("{}", toml::to_string_pretty(&cfg)?);
                }
            }
            ConfigCommands::Get { key } => {
                let cfg = CaissonConfig::load_from(&config_path)?;
                let val = cfg.get_key(&key)?;
                if json {
                    #[derive(Serialize)]
                    struct Kv<'a> {
                        key: &'a str,
                        value: String,
                    }
                    print_json(&Kv {
                        key: &key,
                        value: val,
                    })?;
                } else {
                    println!("{val}");
                }
            }
            ConfigCommands::Set { key, value } => {
                let mut cfg = CaissonConfig::load_from(&config_path)?;
                cfg.set_key(&key, &value)?;
                cfg.save_to(&config_path)?;
                let updated = cfg.get_key(&key)?;
                if json {
                    #[derive(Serialize)]
                    struct Kv<'a> {
                        key: &'a str,
                        value: String,
                        path: String,
                    }
                    print_json(&Kv {
                        key: &key,
                        value: updated,
                        path: config_path.display().to_string(),
                    })?;
                } else {
                    println!("{key} = {updated}");
                }
            }
        },

        Commands::Doctor => {
            auto_sync_installed_skills(&config_path, json);
            let cfg = CaissonConfig::load_from(&config_path)?;
            let report = run_doctor(&registry_path, &cfg)?;
            if json {
                print_json(&report)?;
            } else {
                print!("{}", format_doctor_human(&report));
                maybe_notify_new_agents(&cfg, json);
            }
        }

        Commands::Bench { files, target } => {
            let cfg = CaissonConfig::load_from(&config_path)?;
            let report = run_bench(
                &cfg,
                &BenchOptions {
                    files,
                    target_dir: target,
                },
            )?;
            if json {
                print_json(&report)?;
            } else {
                print!("{}", format_bench_human(&report));
            }
        }

        Commands::Watch {
            label,
            out,
            interval,
            watch_pid,
            post_settle,
            summarize,
            append,
        } => {
            let (summary, summary_path) = run_watch(&WatchOptions {
                label,
                out,
                interval_secs: interval,
                watch_pid,
                post_settle_secs: post_settle,
                summarize,
                append,
            })?;
            if json || summary_path.is_none() {
                print_json(&summary)?;
            } else if let Some(sp) = summary_path {
                println!(
                    "Saved summary -> {} (wall={:.2}s, samples={}, daemon_cpu={:.3}s)",
                    sp.display(),
                    summary.wall_s,
                    summary.samples,
                    summary.daemon_total_cpu_s
                );
            }
        }

        Commands::Clone { src, dst } => {
            clone_path(&src, &dst)?;
            if json {
                #[derive(Serialize)]
                struct CloneResult {
                    src: String,
                    dst: String,
                    cloned: bool,
                }
                print_json(&CloneResult {
                    src: src.display().to_string(),
                    dst: dst.display().to_string(),
                    cloned: true,
                })?;
            } else {
                println!("Cloned {} -> {} (APFS CoW)", src.display(), dst.display());
            }
        }

        Commands::Wt { action } => {
            // Only run passive skill auto-sync on mutating worktree commands (never on `--dry-run`,
            // preview-only `wt prune`, or read-only `wt ls`/`wt path`).
            let should_sync = match &action {
                WtCommands::Add { .. } | WtCommands::Rm { .. } => true,
                WtCommands::Prune { apply, .. } => *apply,
                WtCommands::Hydrate { dry_run, .. } | WtCommands::Seed { dry_run, .. } => !*dry_run,
                WtCommands::Ls { .. } | WtCommands::Path { .. } => false,
            };
            if should_sync {
                auto_sync_installed_skills(&config_path, json);
            }
            let cfg = CaissonConfig::load_from(&config_path)?;
            match action {
                WtCommands::Add {
                    branch,
                    from,
                    name,
                    repo,
                    no_cow,
                    force,
                } => {
                    let report = wt_add(
                        &cfg,
                        &WtAddOptions {
                            branch,
                            from_ref: from,
                            name,
                            repo_path: repo,
                            no_cow,
                            force,
                        },
                    )?;
                    if json {
                        print_json(&report)?;
                    } else {
                        for w in &report.warnings {
                            eprintln!("warning: {w}");
                        }
                        for c in &report.cow_clones {
                            if c.status == "cloned" {
                                eprintln!(
                                    "cow-cloned '{}' from {}",
                                    c.entry,
                                    c.source.as_deref().unwrap_or("")
                                );
                            } else if let Some(ref detail) = c.detail {
                                eprintln!("cow-copy '{}' ({}): {detail}", c.entry, c.status);
                            }
                        }
                        for f in &report.copied_files {
                            if f.status == "copied" {
                                eprintln!("copied '{}' from main repo", f.entry);
                            } else if let Some(ref detail) = f.detail {
                                eprintln!("copy-file '{}' ({}): {detail}", f.entry, f.status);
                            }
                        }
                        if !report.missing_env_files.is_empty() {
                            eprintln!(
                                "note: main repo has env file(s) not present in this worktree: {} (opt in via `.caisson.toml` `copy_files`)",
                                report.missing_env_files.join(", ")
                            );
                        }
                        // Print canonical worktree path on stdout for easy shell capture (`cd "$(caisson wt add ...)"`).
                        println!("{}", report.path);
                        maybe_notify_new_agents(&cfg, json);
                    }
                }

                WtCommands::Ls { repo, all } => {
                    let entries = wt_ls(&cfg, repo.as_deref(), all)?;
                    if json {
                        print_json(&entries)?;
                    } else if entries.is_empty() {
                        println!("No managed Caisson worktrees found.");
                    } else {
                        println!(
                            "{:<22} {:<20} {:<8} {:<10} {:<14} PATH",
                            "SLUG", "BRANCH", "IDLE", "SIZE", "STATE"
                        );
                        for e in &entries {
                            let mut flags = Vec::new();
                            if e.dirty {
                                flags.push("dirty");
                            }
                            if e.unpushed {
                                flags.push("unpushed");
                            }
                            if e.inspection_failed {
                                flags.push("unknown");
                            }
                            if e.orphaned {
                                flags.push("orphaned");
                            }
                            let state = if flags.is_empty() {
                                "clean".to_string()
                            } else {
                                flags.join(",")
                            };
                            println!(
                                "{:<22} {:<20} {:<8} {:<10} {:<14} {}",
                                e.slug,
                                e.branch.as_deref().unwrap_or("-"),
                                e.inactive_human,
                                format_bytes(e.disk_bytes),
                                state,
                                e.path
                            );
                        }
                    }
                }

                WtCommands::Path { target, repo } => {
                    let entry = wt_path(&cfg, &target, repo.as_deref(), json)?;
                    if json {
                        print_json(&entry)?;
                    } else {
                        println!("{}", entry.path);
                    }
                }

                WtCommands::Rm {
                    target,
                    repo,
                    force,
                    sync,
                } => {
                    let report = wt_rm(&cfg, &target, repo.as_deref(), force, sync)?;
                    if json {
                        print_json(&report)?;
                    } else {
                        let mode = if report.cleaned_sync {
                            "unlinked synchronously"
                        } else {
                            "unlinking in background"
                        };
                        println!(
                            "Removed worktree '{}' in {:.2} ms ({mode})",
                            report.slug, report.rename_ms
                        );
                    }
                }

                WtCommands::Prune {
                    inactive,
                    include_dirty,
                    include_unpushed,
                    all,
                    repo,
                    apply,
                    sync,
                } => {
                    let report = wt_prune(
                        &cfg,
                        &WtPruneOptions {
                            inactive,
                            include_dirty,
                            include_unpushed,
                            all,
                            repo_path: repo,
                            apply,
                            sync,
                        },
                    )?;
                    if json {
                        print_json(&report)?;
                    } else {
                        let prefix = if report.dry_run { "[dry-run] " } else { "" };
                        println!(
                            "{prefix}Prune (inactive >= {}): {} candidate(s) ({}), {} protected, {} active",
                            report.inactive_threshold,
                            report.pruned.len(),
                            format_bytes(report.reclaimed_bytes),
                            report.skipped_protected.len(),
                            report.active_count
                        );
                        for w in &report.pruned {
                            println!(
                                "  {} {} (idle {}, {})",
                                if report.dry_run {
                                    "would remove"
                                } else {
                                    "removed"
                                },
                                w.slug,
                                w.inactive_human,
                                format_bytes(w.disk_bytes)
                            );
                        }
                        for s in &report.skipped_protected {
                            println!(
                                "  skipped {} (idle {}, protected: {})",
                                s.slug, s.inactive_human, s.reason
                            );
                        }
                        if report.dry_run && !report.pruned.is_empty() {
                            println!(
                                "Re-run with `--apply` to remove these {} worktree(s).",
                                report.pruned.len()
                            );
                        }
                    }
                }

                WtCommands::Hydrate {
                    path,
                    dry_run,
                    run_post_create,
                    fallback_install,
                } => {
                    let report = wt_hydrate(
                        &cfg,
                        &WtHydrateOptions {
                            path,
                            dry_run,
                            run_post_create,
                            fallback_install,
                        },
                    )?;
                    if json {
                        print_json(&report)?;
                    } else {
                        let prefix = if report.dry_run { "[dry-run] " } else { "" };
                        if report.cow_clones.is_empty()
                            && report.copied_files.is_empty()
                            && report.fallback_install.is_none()
                            && report.post_create_command.is_none()
                        {
                            println!(
                                "{prefix}Hydrate {}: no .caisson.toml cow_copy entries configured.",
                                report.worktree_path
                            );
                        } else {
                            for c in &report.cow_clones {
                                let lf_note = match (c.lockfile_match, c.donor_stale) {
                                    (Some(true), _) => " (lockfile match)",
                                    (Some(false), Some(true)) => {
                                        " (donor node_modules stale vs lockfile: run install)"
                                    }
                                    (Some(false), _) => {
                                        " (lockfile differs: run incremental install)"
                                    }
                                    (None, _) => "",
                                };
                                match c.status.as_str() {
                                    "cloned" => println!(
                                        "{prefix}cow-cloned '{}' from {}{lf_note}",
                                        c.entry,
                                        c.source.as_deref().unwrap_or("")
                                    ),
                                    "planned" => println!(
                                        "{prefix}would cow-clone '{}' from {}{lf_note}",
                                        c.entry,
                                        c.source.as_deref().unwrap_or("")
                                    ),
                                    _ => println!(
                                        "{prefix}cow-copy '{}' ({}): {}",
                                        c.entry,
                                        c.status,
                                        c.detail.as_deref().unwrap_or("")
                                    ),
                                }
                            }
                            for f in &report.copied_files {
                                match f.status.as_str() {
                                    "copied" => {
                                        println!("{prefix}copied '{}' from main repo", f.entry)
                                    }
                                    "planned" => {
                                        println!("{prefix}would copy '{}' from main repo", f.entry)
                                    }
                                    _ => println!(
                                        "{prefix}copy-file '{}' ({}): {}",
                                        f.entry,
                                        f.status,
                                        f.detail.as_deref().unwrap_or("")
                                    ),
                                }
                            }
                            if let Some(ref fb) = report.fallback_install {
                                match fb.status.as_str() {
                                    "installed" => println!(
                                        "fallback-installed via `{}` (reason: {})",
                                        fb.command, fb.reason
                                    ),
                                    "planned" => println!(
                                        "{prefix}would run fallback install `{}` (reason: {})",
                                        fb.command, fb.reason
                                    ),
                                    _ => println!(
                                        "{prefix}fallback-install ({}): {}",
                                        fb.status,
                                        fb.detail.as_deref().unwrap_or("")
                                    ),
                                }
                            }
                            if let Some(ref hook) = report.post_create_command {
                                if report.dry_run {
                                    println!("{prefix}would run post_create: {hook}");
                                } else if report.post_create_ran {
                                    println!("ran post_create: {hook}");
                                }
                            }
                        }
                        if report.warm_seed_updated {
                            println!(
                                "warm-seeded same-volume cache for '{}' (future worktrees stay fast even after pruning)",
                                report.repo_id
                            );
                        }
                        if !report.missing_env_files.is_empty() {
                            println!(
                                "note: main repo has env file(s) not present in this worktree: {} (opt in via `.caisson.toml` `copy_files`)",
                                report.missing_env_files.join(", ")
                            );
                        }
                    }
                }

                WtCommands::Seed {
                    path,
                    force,
                    dry_run,
                } => {
                    let report = wt_seed(
                        &cfg,
                        &WtSeedOptions {
                            path,
                            force,
                            dry_run,
                        },
                    )?;
                    if json {
                        print_json(&report)?;
                    } else {
                        let prefix = if report.dry_run { "[dry-run] " } else { "" };
                        if report.seeded_entries.is_empty() {
                            println!(
                                "{prefix}No present `cow_copy` / `node_modules` directories to seed from {}.",
                                report.source_worktree
                            );
                        } else {
                            println!(
                                "{prefix}Warm-seeded {} -> {} (entries: {}{})",
                                report.source_worktree,
                                report.seed_path,
                                report.seeded_entries.join(", "),
                                if report.seeded_lockfiles.is_empty() {
                                    String::new()
                                } else {
                                    format!("; lockfiles: {}", report.seeded_lockfiles.join(", "))
                                }
                            );
                        }
                    }
                }
            }
        }

        Commands::Gc { repo } => {
            let cfg = CaissonConfig::load_from(&config_path)?;
            let report = run_gc(&cfg, repo.as_deref())?;
            if json {
                print_json(&report)?;
            } else {
                println!(
                    "GC complete: drained {} trash item(s) ({}), pruned {} repo(s), removed {} empty repo dir(s)",
                    report.trash.entries_removed,
                    format_bytes(report.trash.bytes_reclaimed),
                    report.pruned_repos.len(),
                    report.removed_empty_repo_dirs
                );
            }
        }

        Commands::Completions { shell } => {
            let mut cmd = Cli::command();
            let clap_shell = match shell {
                ShellKind::Zsh => Shell::Zsh,
                ShellKind::Bash => Shell::Bash,
                ShellKind::Fish => Shell::Fish,
            };
            generate(clap_shell, &mut cmd, "caisson", &mut io::stdout());
        }

        Commands::ShellInit { shell, alias } => {
            let cfg = CaissonConfig::load_from(&config_path).unwrap_or_default();
            print!("{}", render_shell_init(shell, alias.as_deref(), &cfg));
        }

        Commands::Agent { action } => {
            let home = resolve_user_home();
            let mut cfg = CaissonConfig::load_from(&config_path)?;
            match action {
                AgentCommands::Status => {
                    let statuses = inspect_agents(&home, &cfg);
                    if json {
                        print_json(&statuses)?;
                    } else {
                        println!(
                            "{:<14} {:<10} {:<14} {:<10} SKILL PATH",
                            "AGENT", "DETECTED", "STATE", "DISMISSED"
                        );
                        for s in &statuses {
                            let state = if !s.installed {
                                "not-installed"
                            } else if s.up_to_date {
                                "up-to-date"
                            } else if s.customized {
                                "customized"
                            } else {
                                "outdated"
                            };
                            println!(
                                "{:<14} {:<10} {:<14} {:<10} {}",
                                s.id, s.detected, state, s.dismissed, s.skill_path
                            );
                        }
                    }
                }

                AgentCommands::Install {
                    targets,
                    all,
                    dry_run,
                } => {
                    let report = if targets.is_empty() && !all && !dry_run && !json {
                        let interactive = unsafe {
                            libc::isatty(libc::STDIN_FILENO) != 0
                                && libc::isatty(libc::STDOUT_FILENO) != 0
                        };
                        if interactive {
                            match prompt_interactive_agent_setup(&home, &config_path, &mut cfg)? {
                                Some(r) => r,
                                None => {
                                    println!("No new agent skills installed.");
                                    return Ok(());
                                }
                            }
                        } else {
                            let r = install_agent_skills(&home, &mut cfg, &[], false, false)?;
                            cfg.save_to(&config_path)?;
                            r
                        }
                    } else {
                        let r = install_agent_skills(&home, &mut cfg, &targets, all, dry_run)?;
                        if !dry_run {
                            cfg.save_to(&config_path)?;
                        }
                        r
                    };

                    if json {
                        print_json(&report)?;
                    } else if report.targets.is_empty() {
                        println!("No matching coding agents detected (pass explicit IDs like `caisson agent install claude codex`).");
                    } else {
                        let prefix = if report.dry_run { "[dry-run] " } else { "" };
                        println!(
                            "{prefix}Installed Caisson skill for {} agent(s):",
                            report.targets.len()
                        );
                        for t in &report.targets {
                            println!("  - {} ({}) -> {}", t.id, t.display_name, t.skill_path);
                        }
                    }
                }

                AgentCommands::Uninstall {
                    targets,
                    all,
                    dry_run,
                } => {
                    let report = uninstall_agent_skills(&home, &mut cfg, &targets, all, dry_run)?;
                    if !dry_run {
                        cfg.save_to(&config_path)?;
                    }
                    if json {
                        print_json(&report)?;
                    } else {
                        let prefix = if report.dry_run { "[dry-run] " } else { "" };
                        println!(
                            "{prefix}Removed Caisson skill for {} agent(s):",
                            report.targets.len()
                        );
                        for t in &report.targets {
                            println!("  - {} ({})", t.id, t.skill_path);
                        }
                    }
                }

                AgentCommands::Update { force, dry_run } => {
                    let report = sync_installed_agent_skills(&home, &mut cfg, force, dry_run)?;
                    if !dry_run {
                        cfg.save_to(&config_path)?;
                    }
                    if json {
                        print_json(&report)?;
                    } else {
                        let prefix = if report.dry_run { "[dry-run] " } else { "" };
                        if report.updated.is_empty() && report.skipped_customized.is_empty() {
                            if report.already_up_to_date.is_empty() {
                                println!(
                                    "{prefix}No Caisson agent skills installed (run `caisson agent install`)."
                                );
                            } else {
                                println!(
                                    "{prefix}All installed agent skills are up to date ({}).",
                                    report.already_up_to_date.join(", ")
                                );
                            }
                        } else {
                            if !report.updated.is_empty() {
                                println!(
                                    "{prefix}{} Caisson skill for {} agent(s) (v{}):",
                                    if report.dry_run {
                                        "Would update"
                                    } else {
                                        "Updated"
                                    },
                                    report.updated.len(),
                                    report.version
                                );
                                for t in &report.updated {
                                    println!("  - {} -> {}", t.id, t.skill_path);
                                }
                            }
                            for s in &report.skipped_customized {
                                println!(
                                    "{prefix}Skipped customized skill for {} ({}); pass `--force` to overwrite.",
                                    s.id, s.skill_path
                                );
                            }
                        }
                    }
                }

                AgentCommands::Dismiss { targets } => {
                    let report = dismiss_agents(&home, &mut cfg, &targets)?;
                    cfg.save_to(&config_path)?;
                    if json {
                        print_json(&report)?;
                    } else {
                        println!(
                            "Silenced passive discovery tips for: {}",
                            report
                                .targets
                                .iter()
                                .map(|t| t.id.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                    }
                }

                AgentCommands::Snippet => {
                    if json {
                        #[derive(Serialize)]
                        struct SnippetOut {
                            snippet: &'static str,
                        }
                        print_json(&SnippetOut {
                            snippet: AGENTS_MD_SNIPPET,
                        })?;
                    } else {
                        print!("{AGENTS_MD_SNIPPET}");
                    }
                }
            }
        }

        Commands::T3 { action } => match action {
            T3Commands::Setup {
                volume,
                path,
                dry_run,
                yes,
            } => {
                let home = resolve_user_home();
                let report = run_t3_setup(
                    &home,
                    &registry_path,
                    &T3SetupOptions {
                        volume,
                        path,
                        dry_run,
                        yes,
                    },
                )?;
                if json {
                    print_json(&report)?;
                } else {
                    let prefix = if report.dry_run { "[dry-run] " } else { "" };
                    println!("{prefix}T3 Code settings: {}", report.settings_path);
                    println!(
                        "  Worktree location: {} -> {}",
                        report
                            .previous_worktrees_directory
                            .as_deref()
                            .unwrap_or("<default ~/.t3/worktrees>"),
                        report.target_worktrees_directory
                    );
                    if !report.target_volume_shielded {
                        println!(
                            "  warning: target directory is not on a healthy shielded Caisson volume"
                        );
                    }
                    if report.changed {
                        if let Some(ref bak) = report.backup_path {
                            println!("  backup saved: {bak}");
                        }
                        println!("Updated T3 Code Worktree location.");
                    } else if !report.dry_run {
                        println!("Already configured to this path; no changes made.");
                    }
                    println!("  next (Node/Python repos): {}", report.project_script_hint);
                }
            }
        },
    }

    Ok(())
}

fn render_shell_init(shell: ShellKind, alias: Option<&str>, cfg: &CaissonConfig) -> String {
    let mut script = match shell {
        ShellKind::Zsh | ShellKind::Bash => String::from(
            r#"# Caisson shell integration: enables `caisson wt cd <target>`
caisson() {
  if [ "$1" = "wt" ] && [ "$2" = "cd" ] && [ -n "$3" ]; then
    local target_dir
    target_dir="$(command caisson wt path "$3")" || return $?
    builtin cd "$target_dir" || return $?
    return 0
  fi
  command caisson "$@"
}
"#,
        ),
        ShellKind::Fish => String::from(
            r#"# Caisson shell integration: enables `caisson wt cd <target>`
function caisson --wraps caisson
    if test (count $argv) -ge 3; and test "$argv[1]" = "wt"; and test "$argv[2]" = "cd"
        set -l target_dir (command caisson wt path "$argv[3]")
        or return $status
        builtin cd "$target_dir"
        return $status
    end
    command caisson $argv
end
"#,
        ),
    };

    if let Some(short) = alias {
        let trimmed = short.trim();
        if !trimmed.is_empty()
            && trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            match shell {
                ShellKind::Zsh | ShellKind::Bash => {
                    script.push_str(&format!("alias {trimmed}=caisson\n"));
                }
                ShellKind::Fish => {
                    script.push_str(&format!("alias {trimmed} caisson\n"));
                }
            }
        }
    }
    script.push_str(&render_cache_env(cfg, shell));
    script
}
