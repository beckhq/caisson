---
name: caisson
description: Use Caisson on macOS when creating/managing git worktrees (`caisson wt add/rm/ls`), hydrating fresh worktrees via APFS Copy-on-Write (`caisson wt hydrate`), redirecting package/build/ML caches (`caisson cache setup` for pnpm/uv/npm/sccache/go/huggingface/ollama), auditing macOS daemon/storage/ML-model overhead (`caisson doctor`), cloning large local AI models via 0-byte CoW (`caisson clone`), or migrating repositories onto `/Volumes/caisson`. Let the host manage worktrees when it owns them (T3 Code `workspaceStrategy`, Claude Code worktree isolation, or IDE worktree managers).
---

# Caisson (macOS APFS Worktrees & CoW Hydration)

## When to Use

- Use `caisson wt` when **you** would otherwise invoke `git worktree add` / `list` / `remove` directly on macOS.
- **Do not route around host-managed worktrees.** If your host environment creates or binds a worktree for the thread (such as T3 Code `workspaceStrategy`, Claude Code worktree isolation, or an IDE worktree manager), let the host manage worktree creation and use `caisson wt hydrate` inside it.

## Touchless Dependency Hydration in Fresh Worktrees (JS/TS)

Whenever you enter a git worktree on macOS and `node_modules/` is missing, **run `caisson wt hydrate --json` BEFORE running `pnpm install`, `npm ci`, or `bun install`**:

```bash
caisson wt hydrate --json
```

`caisson wt hydrate` is zero-`sudo`, idempotent, clone-only by default (does not execute `post_create` hooks unless `--run-post-create` is passed), touches only the current worktree, and auto-detects `node_modules` for `package.json` repos even when `.caisson.toml` is absent.

Handle its JSON output carefully:
- **`status: "cloned"` and `lockfile_match: true`:** Dependencies were APFS CoW-cloned from a donor whose installed lockfile snapshot matches byte-for-byte. Run a quick offline verify (e.g. `CI=true pnpm install --offline --frozen-lockfile --ignore-scripts`) or proceed directly to tests and fall back to install if any package is missing.
- **`status: "cloned"` and `lockfile_match: false` (including `donor_stale: true`):** Most packages are already cloned, but either the branch lockfile differs or the donor's `node_modules` was stale relative to its own lockfile. Run a fast incremental install (e.g. `CI=true pnpm install --offline --frozen-lockfile --ignore-scripts` or `CI=true pnpm install`) to reconcile the diff.
- **`status: "skipped"`:** No same-volume donor exists yet (e.g. first worktree on this volume). Fall back to normal package install.

## One-Time Proactive Setup Offer (Low-Noise)

Do **not** interrupt coding tasks to pitch Caisson, and never run `sudo` or edit T3/IDE settings without explicit user consent.

Only if `caisson wt hydrate --json` reports **`volume_shielded: false`** (or `caisson doctor` flags `UNSHIELDED_T3_WORKTREES`), offer **at most once per thread** (concisely, without blocking the user's task):
- Ask whether the user wants to move future worktrees onto a shielded Caisson volume (`caisson t3 setup --dry-run` or `T3 Code -> Settings -> Worktrees -> Worktree location`) and/or add a `caisson wt hydrate` project action (`Settings -> Projects -> Actions -> + Add action`, with `Run automatically on worktree creation` and `Wait for it to finish before the agent starts` enabled, which you can configure via `t3_project_update` if the user says yes in T3 Code).

## Preflight & Failure Cases

Check availability before creating a worktree:

```bash
command -v caisson && caisson status --json
```

Handle each state explicitly:
- **`caisson` not installed:** Fall back to standard `git worktree`.
- **Not initialized (`tier1_root_exists: false` and no `caisson` volume registered):** Do not run `sudo caisson init` yourself. Fall back to standard `git worktree` and tell the user they can run `sudo caisson init` once.
- **Registered but unmounted (`mounted: false`, e.g. after a reboot without the LaunchDaemon):** Tell the user to mount it (`sudo caisson mount-all` or `diskutil mount caisson`), or fall back to standard `git worktree` if immediate progress is required.
- **Mounted with degraded shields (`shields.all_healthy: false`, e.g. `trashes_blocked: false` or `tm_excluded: false`):** This is almost always macOS TCC blocking `.Trashes` and `tmutil` because `sudo caisson init` ran from a terminal without Full Disk Access. **Never** tell the user to run `sudo rm -rf /Volumes/caisson/.Trashes` (it will also fail with `Operation not permitted`, and Caisson already removes empty `.Trashes/<uid>` subdirectories automatically). Tell the user to enable **System Settings -> Privacy & Security -> Full Disk Access** for their terminal, quit and reopen the terminal, and re-run `sudo caisson vol shield <name>`.
- **Ready (`tier1_root_exists: true` and `shields.all_healthy: true`):** Use `caisson wt` below.

## Outside-the-Project Working Directory Gotcha

Worktrees created by `caisson wt add` live under `/Volumes/caisson/worktrees/...`, which is outside the original repository directory. Agents with directory-scoped write approvals (such as Claude Code) will prompt on every file edit unless `/Volumes/caisson` (or the worktree path) is permitted via `--add-dir /Volumes/caisson` or `additionalDirectories` in settings.

## Standard Commands (All Zero-`sudo`)

Always pass `--json` when parsing output programmatically.

```bash
# Create a worktree on /Volumes/caisson
caisson wt add <branch> [--from <ref>] [--name <slug>] --json

# Hydrate an existing worktree (e.g. host-managed) from `.caisson.toml` via same-volume APFS CoW
caisson wt hydrate [--dry-run] [--fallback-install] [--run-post-create] --json

# List managed worktrees (current repo, or --all across repos)
caisson wt ls --json
caisson wt ls --all --json

# Snapshot a clean hydrated worktree's deps + lockfiles into the same-volume warm cache
caisson wt seed --json

# Print canonical filesystem path of a worktree
caisson wt path <slug-or-branch>

# Remove a clean worktree (atomic rename to .trash/ + git worktree prune + background unlink)
caisson wt rm <slug-or-branch> --json
# Only pass --force if the user explicitly asked to discard uncommitted or unpushed work:
caisson wt rm <slug-or-branch> --force --json

# Preview inactive worktrees eligible for cleanup (dry-run by default)
caisson wt prune --inactive 7d --json

# Inspect or redirect shared package/build/ML caches (pnpm, uv, npm, sccache, go, huggingface, ollama) onto Caisson (zero sudo)
caisson cache status --json
caisson cache setup --dry-run --json

# Read-only macOS daemon & storage health audit (and volume disk breakdown)
caisson doctor --json
caisson status --breakdown --json
```

## Progressive Setup & Repo Migration ("Swim, Snorkel, Dive")

Caisson never requires moving `~/workspace` or `~/code`. Guide users progressively based on their actual setup:

1. **Swim (worktrees only, zero repo moves):** Keep repos where they are; create/hydrate worktrees on `/Volumes/caisson`. Run `caisson wt seed --json` from a clean, hydrated worktree so CoW hydration stays warm even if all feature worktrees are pruned.
2. **Snorkel (shared caches, zero repo moves):** If `caisson doctor --json` reports `UNSHIELDED_PACKAGE_CACHES` or `UNSHIELDED_ML_MODEL_CACHES`, suggest `caisson cache setup` (zero `sudo`). It redirects concurrency-safe caches (`pnpm`, `uv`, `npm`, `go` via native tool configs so both terminals and GUI/agent hosts inherit them; `sccache`, `huggingface` (`HF_HOME`), and CLI `ollama` (`OLLAMA_MODELS`) via mount-guarded `shell-init` exports). Note that `--all` targets only tools currently detected on `PATH` or with existing legacy cache dirs; pass explicit tool names (e.g. `caisson cache setup --yes pnpm npm uv go sccache huggingface`) when pre-wiring over SSH or before toolchains are installed. Never share `CARGO_TARGET_DIR` globally across parallel Rust agents. Note that native configs persist when a removable SSD is unplugged, so prefer internal `/Volumes/caisson` or run `caisson cache reset` before disconnecting an external drive.
   - **Local AI / MLX pattern:** Keep small, irreplaceable artifacts (`scripts/`, `configs/`, `datasets/`, LoRA adapters) on Macintosh HD so Time Machine backs them up, while placing `HF_HOME`, Ollama/LM Studio models, fused weights, and temporary BF16 checkpoints on `/Volumes/caisson` (avoiding Time Machine local-snapshot ghost storage and Spotlight storms). For `Ollama.app` (which ignores `~/.zshrc`) or LM Studio GUI setup, point users to `docs/LOCAL_AI.md`. Use `caisson clone <src> <dst>` on `/Volumes/caisson` for instant 0-byte model variants when testing `chat_template` or `config.json` tweaks.
3. **Dive (optional repo relocation behind symlinks):** When a user asks to move a workspace or heavy repo onto `/Volumes/caisson`, follow this **4-gate reversible playbook**:
   - **Gate 1 (Read-only audit & approval before copying):**
     - Run `caisson doctor --json`, `caisson status --json`, `git worktree list`, and `du -sh` (per top-level repo if the user asked about a whole `~/workspace` folder). Default to moving the 1-2 heaviest actively-built repos individually behind symlinks rather than blindly relocating unrelated projects.
     - Verify dual-copy headroom (original + copy coexist until verified) and confirm no active build (`ninja`, `cargo`, `xcodebuild`) or DB is writing to the repo.
     - Identify untracked non-git files (secrets, signing certs, local evidence/logs/profiles) that rely on Time Machine, since Caisson volumes are Time-Machine-excluded. Present the plan and disk math to the user before copying.
   - **Gate 2 (Copy & dry-run while original stays untouched):**
     - Copy with **`ditto`** (preserves nanosecond `mtime`s and hardlinks; **never** use stock macOS `/usr/bin/rsync`, which truncates nanoseconds and invalidates Ninja `.ninja_deps`, and **never** use `cp -a`, which breaks hardlinks). Skip APFS CoW snapshot directories (e.g., `out-snapshots/`) so cross-volume copies do not expand shared blocks, then re-snapshot on `/Volumes/caisson`.
     - Check for embedded absolute paths (`.venv/bin/*`, `build.ninja`, `args.gn`) and run a build dry-run on the copy before swapping: use the project's own build entry point (e.g. `scripts/chromium.py build --dry-run`) or the checkout's pinned `ninja` by full path (never a PATH `ninja`, since a newer Homebrew `ninja` can rewrite `.ninja_log` and force a full rebuild). Expect the **same** dry-run plan as on the original (not necessarily `0` steps if the original already had pending work).
   - **Gate 3 (Reversible symlink swap):**
     - Warn if the active shell/agent CWD is inside the repo being moved.
     - Rename the original to `<repo>.pre-caisson`, create a symlink `<repo> -> /Volumes/caisson/...`, run `git -C <repo> worktree repair`, and re-verify the dry-run through the symlink.
   - **Gate 4 (Explicit cleanup approval):**
     - **Never delete `<repo>.pre-caisson` automatically.** Keep it until a real build passes and the user explicitly approves deletion.

## Optional `.caisson.toml` & Large Repos

`caisson wt add` checks out **tracked git files only** plus any relative paths listed under `cow_copy` in `<repo>/.caisson.toml`:

```toml
[worktree]
cow_copy = ["node_modules", ".venv", ".turbo"]
# Optional: explicitly copy non-committed regular files from the main repo checkout (mode 0600 for `.env*`)
copy_files = [".env.local"]
```

- `wt add --json` and `wt hydrate --json` also surface `missing_env_files` (top-level `.env*` files present in the main checkout but absent in the worktree) without ever auto-copying secrets unless listed in `copy_files`.
- Safe on large (e.g. Chromium-scale) repos: untracked build output directories (`out/`, `target/`, `DerivedData/`) are not copied unless listed in `cow_copy`.
- **Never put build output directories in `cow_copy`**; restrict `cow_copy` to dependency/package caches.

## Same-Volume Limit for `caisson clone`

```bash
caisson clone <src> <dst> --json
```

`caisson clone` invokes Darwin `clonefile(2)` directly. **It fails with `EXDEV` if `<src>` and `<dst>` are on different volumes** (for example, `/` to `/Volumes/caisson`) and does **not** fall back to a byte copy. Both paths must reside on the same APFS volume.

## Soft Quotas & Rules

- If `caisson wt add --json` exits non-zero with a `quota_violation` object, inspect `quota_violation.rule`, `quota_violation.reclaimable_worktrees`, and `quota_violation.suggested_command`. Preview with `caisson wt prune --json` and ask the user before running `--apply` or `--force`.
- **Never run `sudo` commands** (`caisson init`, `caisson vol ...`, `caisson daemon ...`) from an agent turn.
- **Never pass `--force` to `caisson wt rm`** unless the user explicitly requested discarding uncommitted or unpushed changes.
