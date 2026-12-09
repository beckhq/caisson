# Caisson for Local AI & MLX on Apple Silicon

> **Keep your 100 MB LoRA adapters in Time Machine; put your 200 GB of HuggingFace shards and temp BF16 checkpoints in a shielded, snapshot-free APFS Caisson.**

Running local LLMs or fine-tuning models on a 64 GB, 128 GB, or 256 GB Mac generates massive, replaceable disk churn. A single two-hour MLX fine-tuning session on 30B-class models routinely moves **240+ GB** across disk:

- **~85 GB** of downloaded base model shards in `HF_HOME`
- **~60 GB** temporary dequantized BF16 merge directories created solely to quantize a clean 4-bit build, then deleted immediately
- **~100 GB** of intermediate 4-bit and 8-bit fused checkpoints

You do **not** need to use `git worktree` or any developer build tools to benefit from Caisson. In five minutes, Caisson gives your Mac a native sibling APFS volume (`/Volumes/caisson`) dedicated to replaceable model weights and checkpoints.

---

## Why a Shielded APFS Volume Helps Local AI

1. **Stops Time Machine local-snapshot "ghost storage" (`tm_excluded`):**
   When Time Machine is enabled on macOS (even with no backup drive plugged in), macOS takes hourly APFS local snapshots of Macintosh HD. Deleting a 60 GB temporary BF16 checkpoint on `/` does **not** immediately free disk space until that local snapshot expires, and Time Machine wastes backup space copying hundreds of GB of re-downloadable `.safetensors` and `.gguf` shards. On `/Volumes/caisson`, `rm -rf` reclaims 60 GB **immediately** and your backups stay small.
2. **Clean "Precious vs. Disposable" split:**
   - **Stay on Macintosh HD (backed up by Time Machine):** scripts, YAML configs, training datasets, evals, and small (~100 MB) LoRA adapters (for example in `~/llm/`).
   - **Live on `/Volumes/caisson` (excluded from Time Machine & Spotlight):** `HF_HOME`, Ollama models, LM Studio models, fused weights, and intermediate checkpoints.
3. **Zero Spotlight (`mds_stores`) and `fseventsd` I/O storms (`spotlight_disabled`, `fseventsd_no_log`):**
   Multi-shard HuggingFace downloads and training checkpoint writes stay off macOS indexing daemons so your SSD and unified memory bandwidth go to `mlx_lm`, `llama.cpp`, or Ollama.
4. **Avoids read-metadata write amplification (`noatime`):**
   Repeated `mmap` reads across multi-GB weight shards during evals, inference, and SSD-offloaded MoE passes do not trigger needless access-time metadata writes.
5. **Hard APFS quota protects macOS swap headroom:**
   Filling your boot SSD with forgotten 60 GB checkpoints starves macOS virtual memory right when you are loading 30B+ models. Caisson's hard volume quota caps model bloat cleanly while sharing free space dynamically with your Mac.
6. **Instant 0-byte model variants (`caisson clone`):**
   Cloning a 30-60 GB model folder on `/Volumes/caisson` to test a modified `chat_template` or `config.json` takes milliseconds and consumes **0 extra bytes** for the weight shards via Darwin `clonefile(2)`.

---

## Step 1: Install & Create `/Volumes/caisson` (2 Minutes)

```bash
brew install beckhq/tap/caisson
caisson setup
```

### Important macOS Privacy Note (Full Disk Access)

macOS protects `.Trashes` and Time Machine volume exclusions (`tmutil addexclusion -v`) behind **Full Disk Access**, even when running with `sudo`.

- If your terminal app (Terminal.app, Ghostty, iTerm2, etc.) does not yet have Full Disk Access, `caisson setup` will offer to open **System Settings -> Privacy & Security -> Full Disk Access** for you.
- Turn it on for your terminal, **quit and reopen the terminal**, and run:
  ```bash
  sudo caisson vol shield caisson
  ```
- You do **not** need to run `sudo rm -rf /Volumes/caisson/.Trashes` manually; once Full Disk Access is enabled, `sudo caisson vol shield caisson` handles it automatically.
- After the shields are applied once, they persist across reboots (you can even turn Full Disk Access back off for your terminal if you prefer).

---

## Step 2: Point Your Local AI Tools at `/Volumes/caisson`

Pick the tool(s) you use below.

### Option A: MLX / HuggingFace (`mlx_lm`, `transformers`, `hf` CLI)

Caisson configures `HF_HOME` natively via mount-guarded shell exports (zero `sudo`):

```bash
caisson cache setup huggingface
```

Open a new terminal (assuming you enabled `caisson shell-init` during `caisson setup`), then verify:

```bash
echo "$HF_HOME"
# /Volumes/caisson/caches/huggingface
```

**Recommended folder split for fine-tuning:**
- Keep precious files on Macintosh HD: `~/llm/{scripts,configs,datasets,adapters}/`
- Put fused models & scratch checkpoints on Caisson: `/Volumes/caisson/llm/{models,checkpoints}/`

*(If you already have tens of GB in `~/.cache/huggingface`, move it over once with `ditto ~/.cache/huggingface /Volumes/caisson/caches/huggingface`, verify your tools load models cleanly, then remove `~/.cache/huggingface`.)*

### Option B: LM Studio (GUI)

LM Studio has a built-in folder picker, so no terminal tricks are required:

1. Create a folder for your models:
   ```bash
   mkdir -p /Volumes/caisson/llm/lmstudio
   ```
2. Open **LM Studio -> My Models** (folder icon in the left sidebar).
3. Click **Change** next to the current Models Directory (`~/.lmstudio/models`) and select `/Volumes/caisson/llm/lmstudio`.
4. *(Optional)* If you already downloaded models into `~/.lmstudio/models`, move the publisher/model folders over with Finder (or `ditto ~/.lmstudio/models /Volumes/caisson/llm/lmstudio`) so LM Studio sees them immediately, then delete the old copy on Macintosh HD.

### Option C: Ollama (`Ollama.app` or CLI)

On macOS, **CLI `ollama serve`** reads `OLLAMA_MODELS` from your shell, while **`Ollama.app` (the menu bar app)** ignores `~/.zshrc` completely.

- **If you use `Ollama.app` (most Mac users):** Symlinking `~/.ollama/models` is permanent, survives reboots, and works for both the menu bar app and the CLI:
  1. **Quit Ollama** completely from the macOS menu bar.
  2. Move any existing models to `/Volumes/caisson/caches/ollama` and create the symlink:
     ```bash
     mkdir -p /Volumes/caisson/caches/ollama
     # If ~/.ollama/models already exists with models, copy it first:
     ditto ~/.ollama/models /Volumes/caisson/caches/ollama
     mv ~/.ollama/models ~/.ollama/models.pre-caisson
     ln -s /Volumes/caisson/caches/ollama ~/.ollama/models
     ```
  3. Reopen **Ollama.app** and verify `ollama list` shows your models. Once verified, delete `~/.ollama/models.pre-caisson`.
  *(If you use an external Caisson SSD instead of internal `/Volumes/caisson`, make sure the SSD is plugged in before launching Ollama.app.)*

- **If you run `ollama serve` from your terminal / scripts only:**
  ```bash
  caisson cache setup ollama
  ```
  This exports mount-guarded `OLLAMA_MODELS="/Volumes/caisson/caches/ollama"` via `caisson shell-init`.

---

## Step 3: Instant Zero-Byte Model Variants (`caisson clone`)

Want to test a different `chat_template`, `tokenizer_config.json`, or `generation_config.json` on a 30-60 GB model without duplicating the `.safetensors` shards?

Both source and destination must be on `/Volumes/caisson`:

```bash
caisson clone /Volumes/caisson/llm/models/my-30b-v1 /Volumes/caisson/llm/models/my-30b-v1-template-test
```

APFS `clonefile(2)` finishes in milliseconds and uses **0 extra bytes** for the shared weight shards. Edit the small JSON files inside the clone freely; only the modified files allocate new blocks.

---

## Step 4: Verify Nothing Large Is Left on Macintosh HD

Run Caisson's read-only health audit anytime (zero `sudo`):

```bash
caisson doctor
```

- Confirms `/Volumes/caisson` shields are `[HEALTHY]` (`noatime`, Spotlight off, `fseventsd` no-log, Time Machine excluded, `.Trashes` blocked).
- Automatically flags **`UNSHIELDED_ML_MODEL_CACHES`** if **5 GiB or more** of `~/.cache/huggingface`, `~/.ollama/models`, or `~/.lmstudio/models` is still sitting unshielded on Macintosh HD (`/`).
- Checks `caisson status --breakdown` so you can see exact physical vs. logical APFS storage on `/Volumes/caisson`.
