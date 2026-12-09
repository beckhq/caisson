# Caisson Best Practices: Swim, Snorkel, Dive

Every developer organizes repositories differently (`~/workspace`, `~/code`, `~/src`, `~/Projects`, or multiple folders). Caisson never forces you to reorganize your Mac up front. Instead, adopt it progressively across three independent layers: **Swim**, **Snorkel**, and **Dive**.

---

## 1. Swim (2 minutes, zero repo moves): Shielded Worktrees & Auto-Warm CoW

Keep your main repositories right where they already live. Let Caisson shield your worktrees.

```bash
# Guided setup (one sudo prompt for volume + LaunchDaemon; never writes to $HOME as root)
caisson setup
```

What you get immediately:
- **Daemon-shielded `/Volumes/caisson`:** Spotlight off, `.fseventsd/no_log`, `.Trashes` blocked, Time Machine excluded, `noatime` active and persisted across reboots by `dev.caisson.mount`.
- **Instant APFS CoW worktrees:** Run `caisson wt add <branch>` from any repo (or let T3 Code / your IDE create worktrees under `/Volumes/caisson/t3-worktrees` and hydrate them with `caisson wt hydrate`).
- **Warm-seed CoW cache:** Even when your main repo stays on `/`, Worktree #1 installs once and Worktrees #2..N CoW-clone dependencies from it in milliseconds. You can explicitly snapshot any clean, hydrated worktree into `/Volumes/caisson/cache/<repo_id>/` (~20 ms, ~0 extra bytes, atomically swapped via APFS `RENAME_SWAP`) anytime with `caisson wt seed`. Even if you prune every feature worktree later, the next worktree still hydrates from that warm seed.

---

## 2. Snorkel (30 seconds, zero repo moves): Shared Package & Build Caches

Even with worktrees on `/Volumes/caisson`, package managers still default to writing millions of tiny cache files onto `/` (`~/Library/pnpm/store`, `~/.cache/uv`, `~/.npm`, `~/Library/Caches/Mozilla.sccache`, `~/go/pkg/mod`). Redirecting them onto `/Volumes/caisson/caches/` gives you two wins without touching your repo folders:
1. Eliminates Spotlight, `fseventsd`, and Time Machine churn from package caches on `/`.
2. Places `pnpm` and `uv` stores on the **same APFS volume** as your worktrees, so even cold first-time installs inside a worktree use kernel `clonefile(2)` CoW straight out of the store.

```bash
# Inspect detected tools, active cache paths, and legacy caches still on `/`
caisson cache status

# Interactive checkbox picker (or pass explicit tools: pnpm uv npm sccache go huggingface ollama)
caisson cache setup
```

*(Note: `--all` targets only tools currently detected on `PATH` or with existing cache dirs; pass tool names explicitly to pre-wire caches over SSH or before installing a toolchain.)*

How Caisson wires caches cleanly for both terminals **and** GUI/agent hosts (T3 Code, Cursor, VS Code, Claude Code):
- **Native-config-first (`pnpm`, `uv`, `npm`, `go`):** Writes `store-dir` in `~/Library/Preferences/pnpm/rc` (or `$XDG_CONFIG_HOME/pnpm/rc`), `cache-dir` in `~/.config/uv/uv.toml` (or `$XDG_CONFIG_HOME/uv/uv.toml`), `cache` in `~/.npmrc` (or `$NPM_CONFIG_USERCONFIG`), and `GOCACHE`/`GOMODCACHE` in `~/Library/Application Support/go/env` (or `$GOENV`), preserving comments/other keys, refusing symlinked dotfiles/parents, keeping `.npmrc` strictly `0600`, and skipping existing custom paths unless `--force` is passed. Because these are native tool configs, GUI apps and non-interactive agent subprocesses inherit them automatically without relying on `~/.zshrc`. *(Note: native configs persist across disconnects, so keep them on your internal `/Volumes/caisson` volume or run `caisson cache reset` before unplugging an external SSD.)*
- **Mount-guarded shell exports (`sccache`, `huggingface`, `ollama`, plus `pnpm` 11+ fallback):** `caisson shell-init zsh` (or `bash`/`fish`) wraps `SCCACHE_DIR`, `HF_HOME`, and `OLLAMA_MODELS` (plus `PNPM_STORE_DIR` / `GOMODCACHE` / `GOCACHE`) inside a `[ -f /Volumes/<vol>/.caisson-volume.json ] && [ -d <target> ]` guard so unmounted external SSDs and stale directories fall back safely. For local AI tools including **LM Studio**, **Ollama.app**, and **MLX**, see [`docs/LOCAL_AI.md`](./LOCAL_AI.md).
- **Why `CARGO_TARGET_DIR` is NOT shared globally:** Parallel Rust agents lock and thrash a shared global `target/` directory across branches. Keep per-worktree `target/` on `/Volumes/caisson` and use `sccache` for safe cross-worktree Rust compilation caching.
- **Reversible anytime:** `caisson cache reset --all` removes only the exact paths Caisson recorded in `~/.config/caisson/config.toml` and leaves your own settings untouched.

---

## 3. Dive (Optional, per heavy repo): Relocate Large Checkouts Behind Symlinks

Most developers never need to move `~/workspace` or `~/code`. Moving an individual repository onto `/Volumes/caisson` is worth it when:
- You run heavy builds directly inside the main checkout (Chromium, huge Rust/C++/Swift monorepos) and want `fseventsd`, Spotlight, and Time Machine snapshots off the main tree too.
- You want APFS `clonefile(2)` CoW directly from the main checkout (e.g., cloning a full Chromium checkout for a major branch roll or hydrating the very first worktree from the main checkout).

### Safe Repo Migration Playbook (Reversible)

1. **Check Time Machine needs first:** Caisson volumes are Time-Machine-excluded by design. Git-backed code is safe when pushed, and build outputs are regenerable, but keep untracked secrets, signing certs, local databases, or non-git research artifacts on `/` (or symlinked back from `/`) if you rely on Time Machine for them.
2. **Copy with `ditto` (NOT stock macOS `rsync` and NOT `cp -a`):**
   - Stock macOS `/usr/bin/rsync` (`openrsync` protocol 29) **truncates nanosecond `mtime`s to `.000000000`**, which invalidates Ninja `.ninja_deps` and triggers multi-hour rebuilds.
   - `cp -a` preserves nanoseconds but breaks hardlinks.
   - **`ditto`** preserves nanosecond `mtime`s, hardlinks, symlinks, xattrs, and permissions:
     ```bash
     ditto ~/workspace/my-heavy-repo /Volumes/caisson/workspace/my-heavy-repo
     ```
   - *(If your tree contains APFS CoW snapshot directories like `out-snapshots/`, skip them during cross-volume copies so they are not expanded into full duplicate copies, and take fresh snapshots on `/Volumes/caisson`.)*
3. **Verify before swapping:** Run a build dry-run on the copy using the project's own build entry point (or the checkout's pinned `ninja` binary by full path; **never** a PATH `ninja`, since a newer Homebrew `ninja` can rewrite `.ninja_log` and force a full rebuild). Expect the **same** dry-run plan as on the original (not necessarily `0` steps if the original already had pending work).
4. **Swap behind a symlink and repair worktrees:**
   ```bash
   mv ~/workspace/my-heavy-repo ~/workspace/my-heavy-repo.pre-caisson
   ln -s /Volumes/caisson/workspace/my-heavy-repo ~/workspace/my-heavy-repo
   git -C ~/workspace/my-heavy-repo worktree repair
   ```
   Keeping the symlink at the original path means existing scripts, IDE projects, and T3 threads keep working unchanged.
5. **Keep `.pre-caisson` until one real build passes**, then delete it once verified.

---

## macOS Privacy Settings Worth Enabling Once

Two macOS Sequoia / macOS 26 privacy toggles dramatically improve developer workflows and are disabled by default for all terminals (`Terminal.app`, Ghostty, iTerm2, Warp, WezTerm, VS Code, Cursor):

1. **Developer Tools** (`System Settings -> Privacy & Security -> Developer Tools`):
   - Exempts locally compiled unsigned binaries from Gatekeeper/`syspolicyd` first-exec scans (~95 to 150 ms per fresh binary -> ~2 ms).
   - `caisson doctor` and `caisson setup` run a live 2-binary probe and alert you automatically if your terminal or agent host is stalling.
2. **Full Disk Access** (`System Settings -> Privacy & Security -> Full Disk Access`):
   - Required by macOS TCC for `tmutil addexclusion -v` and modifying `.Trashes` / `.fseventsd` metadata from an interactive terminal (even under `sudo`).
   - If you run `caisson init` or `sudo caisson vol shield` without FDA, Caisson still completes `noatime` and ownership safely and prints a warning summary pointing to this setting.
   - After enabling Full Disk Access, **quit and reopen your terminal**, then run `sudo caisson vol shield <name>`. You never need to manually run `sudo rm -rf /Volumes/caisson/.Trashes` (Caisson safely clears empty `.Trashes/<uid>` subdirectories automatically once FDA is enabled).

---

## Moving an External Caisson SSD Between Macs

External APFS SSDs carry their `.caisson-volume.json` marker on disk. Plug the drive into a second Mac and adopt it into that Mac's registry in one command:

```bash
sudo caisson vol adopt /Volumes/caisson-ssd
sudo caisson vol shield caisson-ssd
sudo caisson daemon install
```
