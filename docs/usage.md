# Usage

Every launch rents a paid machine. `gpu <command> --help` lists every flag. Provider-specific notes are in [providers.md](providers.md).

## Launch a workspace

```sh
gpu up                            # pick repo, mode, GPU and offer
gpu up --repo sgl-project/sglang  # public repo
gpu up --no-repo                  # empty /workspace
gpu up --repo gpu-kernels --mode container --gpu 'RTX 4090' \
  --max-price 0.50 --disk 30 --expire 2h --yes
```

A container suits general work; a VM adds CUDA 12.8 and Nsight Compute for profiling. The repo is cloned to `/workspace/<name>` without `.git`, and `uv sync` runs if it has `pyproject.toml`.

In the picker, type to filter, use arrows to move, and type `yes` then Enter to approve a paid launch. If the offer is gone by then, nothing is rented and the picker returns to the offer list with the reason. Ctrl-C quits.

- `--yes` without `--offer` takes the cheapest matching offer, or a known-good machine priced close to it (see [Known-good machines](#known-good-machines)). Flag launches use verified hosts only; `--unverified` adds the rest.
- `--min-gpu-ram GB` keeps only offers with at least that much memory per GPU, for models sold in several sizes: `gpu up --gpu 'RTX 5060 Ti' --min-gpu-ram 15` skips the 8 GB cards. It is Vast's own `gpu_ram` search filter (GB, as in `vastai search offers 'gpu_ram>=15'`), so the cheapest pick, `--yes`, `--dry-run` and the picker all respect it, and an `--offer` below it is refused with its memory. `gpu up`, `gpu run` and `gpu job start` take it on Vast. Every offer list and the picker show each offer's memory per GPU (`gpu_ram=16.3GB`); with `--json` the result has `gpu_ram_gb`. Vast reports MB, so a 16 GB card reads 16.3 and an 8 GB card 8.2. Modal and TPUs do not accept the flag: a Modal GPU name sets its memory (`A100-40GB`, `A100-80GB`) and a TPU type has fixed memory.
- `--min-gpu-power W` and `--max-gpu-power W` keep only offers whose GPU power limit is inside the bounds, in whole watts per GPU, both inclusive: `gpu run --gpu 'RTX 3090' --min-gpu-power 300 ...` skips cards capped below 300 W, which suits a sweep over power limits. They are Vast's `gpu_max_power` search filter (watts, as in `vastai search offers 'gpu_max_power>=300'`), sent to Vast and checked again by gpu on every offer, so the cheapest pick, `--yes`, `--dry-run`, the picker, an `--offer ID` and the retries of `gpu run` and `gpu job start` all stay inside them. An offer that lists no power limit never matches a power bound. Each bound must be a whole number greater than 0, and `--min-gpu-power` must not exceed `--max-gpu-power`; both are refused before any search. No offer inside the bounds exits 10, as any other unmatched filter does. `gpu up`, `gpu run`, `gpu job start` and `gpu offers` take them on Vast; Modal, TPUs and AMD providers refuse them. `gpu offers` shows the limit in its `Pwr` column (`?` when Vast lists none) and as `gpu_max_power_w` in `--json` rows (null when unknown).
- `--repo NAME` uses your configured owner or `gh` login. Other HTTPS hosts work; `git@` URLs need keys already on the instance.
- Private GitHub repos need `GH_TOKEN` set in your Vast account environment. `gpu` never uploads your local GitHub token or Vast API key.
- `--expire 2h` counts from now, boot included, and is armed on the instance before SSH works, so it holds if you press Ctrl-C or your computer dies.

### Compare Vast offers: `gpu offers --provider vast`

```sh
gpu offers --provider vast --gpu 'RTX 5060 Ti'                      # cheapest 20, rents nothing
gpu offers --provider vast --gpu 'RTX 5060 Ti' --min-gpu-ram 15 --json
gpu offers --provider vast --num-gpus 2 --max-price 1.5 --sort reliability --limit 50
gpu offers --provider vast --gpu 'RTX 3090' --min-gpu-power 300 --max-gpu-power 350
gpu run --gpu 'RTX 5060 Ti' --min-gpu-ram 15 --offer 12345 --expire 30m --yes -- python train.py
```

It lists every matching offer with its ID, Vast machine, GPU model and count, memory per GPU, GPU power limit, hourly price, reliability, host verification and location. The hourly price includes the disk the launch would rent (the `disk` or `vm_disk` config value, or `--disk`), because Vast's price grows with the storage an instance allocates: a search names that disk (`vastai search offers --storage GB`) rather than Vast's 5 GB default, so `--max-price`, the cheapest pick, estimates and spend caps all use the price the instance will bill. gpu checks `--max-price` itself against that price rather than sending it to Vast, whose own price filter prices differently and could drop an offer gpu would list at or under the cap; so an offer `gpu offers` lists at a price is accepted by `gpu run` and `gpu job start` with exactly that `--max-price`. Interruptible bids are still capped by Vast (`min_bid`). A VM's 130 GB can add a third or more to the hourly price shown at 5 GB. It takes the launch filters with their `gpu up` meanings: `--gpu` (omit it to search every model), `--num-gpus`, `--min-gpu-ram`, `--min-gpu-power`, `--max-gpu-power`, `--max-price`, `--interruptible`, `--disk`, `--reliability`, `--unverified` and `--mode` (default `container`; `gpu run` and `gpu job start` take it too, see [Profile on a VM](#profile-on-a-vast-vm---mode-vm)). It runs the same search as a launch with `--yes`, verified hosts only unless `--unverified`, so an ID it lists is one `gpu up`, `gpu run` or `gpu job start` accepts with the same flags and `--offer ID`. Without `--sort` the rows are cheapest first, so the first row is what `--yes` rents unless a known-good machine is within the margin (see [Known-good machines](#known-good-machines)); `--sort price|gpu-ram|reliability` reorders them. A known-good machine has a `*` after its machine ID, with a footnote under the table. `--limit` (default 20) caps the rows; `matched` counts them all. With `--interruptible` the price is the minimum bid, as a launch reports it, while the default order stays the one `--yes` uses (`--sort price` orders by the bid). No match exits 10, or (without a terminal) 11 when only `--max-price` excludes offers, as the launch would.

With `--json` the result has `provider`, `mode`, the Vast `query`, `matched`, and `offers`: a list of `{"id", "machine_id", "gpu", "num_gpus", "gpu_ram_gb", "gpu_max_power_w", "price_per_hour", "reliability", "verification", "location", "known_good"}`, in the units the launch commands report; `known_good` is true for a known-good machine in the searched `--mode`. A script or agent should search like this, pick an offer, then launch it with `--offer`, instead of retrying `--dry-run` or calling `vastai` itself. Vast offer IDs are not stable between searches: a search shows one offer per machine, but which of a machine's offers it shows changes, and Vast cannot search by offer ID. So `--offer ID` first looks for the ID in a fresh search with the same flags and, when it is missing there, searches that offer's machine (remembered for 6 hours from any recent search, in `~/.cache/gpu/vast_offer_machines.json`) with the same flags. A machine search also shows one offer per machine and varies which, so when it shows another offer on that machine that meets every filter instead of the named one, gpu launches that offer: it prints a one-line note, the dry run's request names it, and `--json` reports `offer_requested` (your ID) and `offer_id` (the one launched; the same ID when nothing was substituted). If the machine has no matching offer left, the launch exits 10; if Vast still has the offer but it fails a filter, the error names which (GPU RAM, GPU power limit, price, GPU count, reliability, verification and so on). Nothing is rented in either case; run `gpu offers` again.

## Run a one-shot job

```sh
gpu run --gpu 'RTX 4090' --expire 30m --dry-run -- python bench.py   # list files, rent nothing
gpu run --gpu 'RTX 4090' --expire 30m --yes --env HF_TOKEN -- python train.py
```

`gpu run` rents a Vast container (or a VM with `--mode vm`), uploads your files, runs setup and the command, downloads results, then destroys the instance.

- Upload: the current folder and below, nothing above it; the job starts in that folder. In a git repo, every non-ignored file there including uncommitted edits; elsewhere, all files minus `.venv`, `node_modules` and caches. `--dry-run` lists them. Secret-looking files (`.env*`, SSH keys including the [`ssh_key`](#ssh-key-ssh_key) one, `*.pem`, `.netrc`, `.aws/`, `credentials*.json`) are refused unless you pass `--allow-secrets`. The cap is `--max-upload` (default 1G).
- `--include PATH` (repeatable) also uploads a file that git ignores or does not track, such as a job script you just wrote: `gpu run --gpu 'RTX 4090' --expire 30m --include gpu-runs/job.sh --yes -- sh gpu-runs/job.sh`. The path must stay inside the current folder (no absolute paths, `..`, directories or escaping symlinks) and goes through the same secret check, `--max-upload` and `--dry-run` listing.
- `--source-repo REPO --ref REF` (both required together, on `gpu run` and `gpu job start`) upload a git commit instead of the current folder, for a caller that cannot share its files, such as a cloud session that pushed a branch: `gpu job start --gpu 'RTX 4090' --expire 30m --source-repo acme/widgets --ref my-branch --yes -- python train.py`. `REPO` is resolved like `gpu up --repo` (`owner/name`, a bare name under your configured owner, or an HTTPS/`git@` URL). Your machine clones it with your local git credentials into a temporary folder, resolves `REF` (commit, branch or tag) to a full commit SHA, uploads that tree (committed files only) and deletes the clone, including on failure; no credential is sent to the rented machine. Secret refusal, `--max-upload`, `--include` (still read from the current folder) and `--dry-run` apply to the fetched files, and `--dry-run` shows the resolved commit. With `--json`, `gpu run`, `gpu job start` and `gpu job status` add `source_repo`, `source_ref` and `source_commit` (and the job record keeps them); without the flags nothing changes. Unknown repositories, unknown refs and refused credentials are reported as separate errors.
- Setup: `uv.lock`, `pyproject.toml` or `requirements.txt` is installed with uv. On a CUDA/torch `--image`, pass `--no-setup` or your own `--setup CMD` so uv does not reinstall torch.
- Secrets: `--env NAME` sends a local variable over SSH stdin, never in arguments or Vast metadata. Job output is not filtered.
- Results: write to `outputs/`. They land in `./gpu-runs/<time>-<id>/` with `log.txt` and `result.json`; add `gpu-runs/` to `.gitignore`.
- `--expire` must exceed 10 minutes, which are reserved for downloading results. `--timeout` limits the readiness wait (SSH; on Modal, image build/pull and GPU scheduling), not the job.
- Retries: when gpu picked the offer (`--yes`, no `--offer`) and the host fails before your command starts (it never answers SSH, stays loading, vanishes, drops SSH during setup or upload, cannot create the container or VM, or does not finish downloading a VM's image within 15 minutes or loads it and never starts the VM, or the instance vanishes from the account while booting; an image Vast cannot pull is not retried, since every host would fail the same way), gpu destroys it, confirms the destroy, and launches again on another machine, up to `--retries N` more times (default 2; `0` turns it off). Each retry searches again with the same flags and caps and skips every machine that already failed in this launch. It keeps the original `--expire` deadline, counts the earlier attempts' bills against `max_session_spend` and `max_daily_spend`, and is refused with exit 15 like any launch when a cap would be passed. A failure after the start request (a non-zero exit, a crash, a timeout, an instance lost mid-run) is never retried, nor is a refusal, a provider rejection, or a launch with `--offer` (gpu suggests dropping it). Each failed attempt prints one line with its machine, location, stage, reason and bill; with `--json` the result has `attempts`, a list of `{"machine_id", "offer_id", "id", "gpu", "location", "price_per_hour", "phase", "error", "billed_seconds", "cost", "job_id"}`, oldest first, where `phase` is how far the attempt got (`searching`, `requested`, `created`, `booting`, `uploading` or `started`) and `error` is the exit code name, or null for the attempt that succeeded.
- Launch timings: with `--json`, `gpu run`, `gpu job start` and `gpu job status` report `timings`: `requested_at` (when the create request went out) and the seconds from it to each phase the launch reached, `created`, `ssh_reachable`, `expiry_armed`, `upload_done`, `setup_ready` (the boot script's uv or VM tools setup finished), `command_started` and `command_finished`, then `create_to_command_start` again on its own. A phase not reached yet is null. The first four come from the launching machine's clock and the last three from the instance's (the job runner writes them to `times` in the job's state directory), so an offset that mixes the two includes any difference between the clocks. `setup_ready` can come before `upload_done`, since the boot setup runs while gpu connects and uploads. `gpu job start` returns before the command starts, so its result has only the first four; `gpu job status` adds the rest and the job record keeps them. With retries, `timings` describes the last attempt.
- Boot-started jobs: a Vast job whose code comes from `--source-repo` starts from the instance's boot script instead of waiting for SSH, when `GPU_KIT_DIR` (an absolute directory) and `GPU_KIT_URL` (an https URL of at most 120 characters that serves that directory, such as the MCP server's `/job-kit`) are set. gpu fetches the commit on the launching machine, packs it with the job runner and its settings into a kit, and writes the kit to `GPU_KIT_DIR` under its SHA-256, which is also its single-use name in the URL. The onstart waits for the expiry guard to report armed, downloads the kit once, checks its SHA-256 and the commit, and starts the job under the usual runner, so `gpu job status`, `logs`, `outputs` and `cancel` work unchanged. gpu still connects over SSH to verify the expiry and follow the job. A download, checksum, commit or unpack failure becomes a failed job whose log says why; as for any failed job, `gpu run` destroys the instance, and a `gpu job` instance is destroyed by `gpu job outputs` or `cancel`, or at its expiry. A host that never fetches its kit before the kit expires (readiness timeout plus 5 minutes) is retried like a host that never answered SSH. A local folder, `--env` values or a provider other than Vast keep the SSH upload. With `--json`, `launch_path` is `boot` or `ssh` and `launch_path_reason` says why a job took SSH.
- Ctrl-C once stops the job, downloads partial outputs and destroys the instance; twice skips the download; three times exits at once and prints the cleanup command. If the CLI dies, only the deadline remains.

The job's exit code passes through. `run` adds 17 job timeout, 18 instance lost, 19 cleanup unverified (it may still bill: run `gpu down ID --yes`) and 130 cancelled.

### Profile on a Vast VM: `--mode vm`

Rented containers usually block the GPU's performance counters, so Nsight Compute (`ncu`) cannot collect most metrics there. A Vast VM exposes them. `gpu run` and `gpu job start` take `--mode vm` (default `container`):

```sh
gpu offers --provider vast --gpu 'RTX 4090' --mode vm               # VM-capable offers
gpu run --mode vm --gpu 'RTX 4090' --expire 45m --yes \
  --setup 'apt-get install -y nsight-compute-2025.1.1' -- \
  /opt/nvidia/nsight-compute/2025.1.1/ncu --set full -o outputs/report python bench.py
gpu job start --mode vm --gpu 'RTX 4090' --expire 45m --yes --json -- bash profile.sh
```

Which `ncu` to run: the default image's own Nsight Compute 2025.4.0 (the `ncu` on `PATH`) is newer than the NVIDIA driver some hosts run, and refuses with `Cuda driver is not compatible with Nsight Compute` (seen on driver 575.51.03). Installing Nsight Compute 2025.1.1 from the NVIDIA repository the image already configures works there with full hardware counters: run `apt-get install -y nsight-compute-2025.1.1` (as `--setup`, or first in your script) and call `/opt/nvidia/nsight-compute/2025.1.1/ncu` by its full path, since the older `ncu` on `PATH` stays first. A live check on an RTX 4070 Ti VM collected `DRAM Throughput` and `Duration` this way. `nvidia-smi` shows the host's driver version.

- The search keeps only offers with VM support (`vms_enabled=true`), and the instance is created like `gpu up --mode vm`: the `vm_image` (default `docker.io/vastai/kvm:cuda-12.8.1-auto`; Vast publishes no `latest` tag for it, so a custom `vm_image` needs an explicit tag such as one `vastai search templates image=vastai/kvm` lists) and `vm_disk` (default 130 GB) config values, unless `--disk` says otherwise. `--image` sets a container image, so it is refused with `--mode vm`; set `vm_image` in `config.json` instead. Only Vast rents VMs: `--mode vm` with another `--provider` is refused, and the picker offers no Modal GPUs.
- The VM's startup is the `gpu up --mode vm` tooling. The default image ships Nsight Compute 2025.4.0 and the CUDA 12.8 compiler in `/opt/nvidia/nsight-compute/2025.4.0` and `/usr/local/cuda-12.8/bin` but not on `PATH`; startup adds them to `PATH` and installs from NVIDIA's Ubuntu 22.04 repository only what is still missing (`ncu`, `nvcc`, `g++`, `curl`), then uv. The job waits for it, like a container job waits for uv, and its setup and command find `ncu` and `nvcc` on `PATH`. If startup fails, the job fails (exit 1) before its command runs, and its log shows `Instance startup failed.` with the end of the VM's startup log, `/root/gpu-onstart.log`, which names the command that failed. The job runs as root, so the NVIDIA driver's default of allowing performance counters to administrators only needs no change.
- A VM answers SSH only directly, on its public address and the host port Vast maps to its port 22 (what `vastai ssh-url` prints); Vast's SSH proxy, which containers use, never connects. gpu recognizes a VM by its `vastai/kvm` image and writes that direct endpoint into the `vast-ID` alias, so `gpu ssh`, `gpu exec`, `gpu cp` and the job commands reach it like a container.
- A VM pulls a large image and boots a whole OS: in testing one VM took about 8 minutes from create to `running` (half of it pulling the image) and another did not answer within 20, so the default `--timeout` is 1800 seconds instead of 600; `--timeout` still overrides it, and `--expire` still bounds it (10 minutes stay reserved for results). Leave room: `--expire 45m` or more.
- While it waits, gpu prints each change of Vast's status for the instance. If the wait times out, the error and the `readiness` result field say what it last saw: Vast's `actual_status` and `status_msg`, the SSH endpoint and route (`direct` for a VM, `proxy` for a container) it probed with the last SSH error and the number of attempts, and how many provider reads failed. A slow `vastai show` (each read may take up to 45 seconds) is retried and never ends the wait; a read Vast refuses with HTTP 429 (too many API requests) is retried after a back-off of 5 to 40 seconds and reported separately (`provider_rate_limited`).
- A VM host can fail to finish downloading the image: a VM still `created` or `loading` 15 minutes after its launch began, without Vast reporting the image loaded, fails the same way (exit 21, destroyed, settled, retried on another machine when gpu picked the offer). Live VM images loaded in 4 to 9 minutes.
- A VM host can load the image and then never start the VM. A VM that is still `created` or `loading` 8 minutes after Vast reported its image loaded fails the launch with exit 21 (`launch_failed`) instead of waiting out the whole boot wait; the instance is destroyed and its billed time settled, and when gpu picked the offer it retries on another machine (see Retries above). A live VM started about 4 minutes after its image loaded.
- A VM can answer SSH before its GPU is usable (a driver still loading, or a host whose passthrough is broken), and a job would then fail with `No devices were found`. So once SSH answers, a VM launch also waits, for at most 5 minutes within the same boot wait, until `nvidia-smi -L` lists every GPU the offer has; a host that does not is treated as failed, and a launch that picked its offer retries on another machine. If it never does, the launch fails with exit 14 and names what `nvidia-smi` printed (`listed 0 of 1 GPU(s)`); the instance is destroyed and its billed time settled, and the job never starts.
- The instance's own expiry uses the same instance credentials on a VM: Vast puts `CONTAINER_ID` and `CONTAINER_API_KEY` in the VM's `/etc/environment`, which the boot guard and `gpu expire` read, and the boot guard starts from the VM's startup as on a container.
- Everything after boot is the same as a container: upload, logs, outputs, `--linger`, cancel, the instance's own expiry, destroy and spend caps. A VM that never answers is destroyed and its billed time settled exactly like a container. With `--json` the result has `mode`, and `gpu job status` and `gpu job ls` report each job's `mode`.
- Write the report under `outputs/` (`ncu -o outputs/report ...` writes `outputs/report.ncu-rep`) so `gpu job outputs` or the end of `gpu run` downloads it; open it locally with Nsight Compute.

### Launch log: `gpu launches`

`gpu run` and `gpu job start` append one JSON line per launch attempt to `~/.local/state/gpu/launches.jsonl` (`$XDG_STATE_HOME/gpu/`, next to `spend.json`), and `gpu up` appends one when its instance answered SSH (it waits for that when `--expire` arms the instance's expiry): `time`, `owner`, `provider`, `mode` (`container` or `vm`), `machine_id`, `offer_id`, `id` (the instance), `gpu`, `location`, `price_per_hour`, `phase` (how far it got; `started` for a `gpu up` instance that answered SSH), `outcome` (`ok` or the exit code name), `host_failed` (it failed before the command started, through no fault of the request), `billed_seconds`, `cost` and `job_id` when there is one. It never holds the command, its arguments, file names, environment or anything secret. Each write replaces the file whole under a lock, so a line is all there or absent, and drops lines older than 30 days. The log never blocks or fails a launch: a log that cannot be read or written, or a damaged line, is reported once and ignored.

A new launch skips offers on machines with a `host_failed` line in the last 24 hours, and says how many it skipped; `--retry-bad-hosts` uses them anyway, and a launch with `--offer` is never filtered. When every match was skipped, the launch exits 10 and names the flag.

#### Known-good machines

A Vast machine is known-good in a mode when, in the last 7 days, a launch in that mode started on it (`phase` `started` with `outcome` `ok`: a `gpu job start` whose job runs, a `gpu run` whose command exited 0, or a `gpu up` instance that answered SSH) and no `host_failed` line for it came later, in either mode. Lines written before the log recorded `mode` never make a machine known-good. Vast's reliability score does not capture this: a machine that keeps working can score lower than ones that fail.

When gpu picks the offer itself (`gpu up`, `gpu run` and `gpu job start` with `--yes` and no `--offer`, and each retry), it first applies every filter, `--max-price` on the price it reports, and (for `gpu run` and `gpu job start`) the bad-host skip, then takes the cheapest offer on a known-good machine whose price is at most `known_good_margin` (default `0.25`, so 25%; set it in `config.json`, `0` prefers one only at the cheapest price) above the cheapest offer left. With none, it takes the cheapest offer as before. A pick that passes over a cheaper offer prints which machine it chose and why, and `--json` reports `known_good` (whether the rented offer's machine is known-good). An `--offer` is never replaced, and a retry measures the margin from the cheapest offer it has left. `gpu offers` marks known-good machines with the same rule.

To clear a machine's record, for example one blamed for a failure that was not its fault, forget it: `gpu launches --forget MACHINE_ID` appends a line `{"time", "event": "forget", "machine_id"}`, and only lines written after a machine's latest `forget` line count for it, so it is neither skipped nor preferred until a new attempt says otherwise. Nothing is removed: the earlier lines stay, and `gpu launches` lists the forget line too. A machine with no attempt since its last forget has nothing to forget, and no line is written. Unlike a launch, `--forget` fails when the log cannot be read or written. With `--json` the result has `machine_id`, `forgotten` (whether a line was written), `was_bad` and `was_known_good` (in either mode).

```sh
gpu launches                       # the 20 most recent attempts, newest first
gpu launches --limit 100 --json
gpu launches --forget 12345        # stop skipping or preferring machine 12345
```

With `--json` the result has `launches` (the log lines, newest first) and `damaged_lines`.

### Async jobs: `gpu job`

`gpu run` waits for the job. When the caller cannot wait (a script, an agent tool call), split it into separate calls:

```sh
gpu job start --gpu 'RTX 4090' --expire 2h --yes --json -- python train.py   # returns once the job runs
gpu job status JOB_ID            # booting, running, succeeded, failed, cancelled, expired, lost or destroying; exit code; elapsed; cost
gpu job logs JOB_ID --follow     # the output so far; --follow streams until the job ends
gpu job outputs JOB_ID           # downloads outputs, then destroys the instance
gpu job cancel JOB_ID            # stops the job and destroys the instance
gpu job ls --owner alice         # jobs and their states
```

- `gpu job start` takes the flags of `gpu run` and goes through the same checks (required `--expire`, spend caps, `--owner`, secret refusal, `--include`, `--max-upload`), then prints the job ID. With `--json` the result has `job_id`, `id` (the Vast instance), `provider`, `mode`, `owner` and `expires_at`. `gpu run` is the same steps plus waiting and collecting, so it behaves exactly as before.
- The job is saved as `~/.local/state/gpu/jobs/JOB_ID.json` (under `$XDG_STATE_HOME`), so any later `gpu` process finds it by ID; the Vast instance ID works too. The record holds no credentials.
- The exit code, log and outputs stay on the instance after the job ends. The instance destroys itself at `--expire` whether or not anyone collects them, so run `gpu job outputs` before then.
- `gpu job outputs` downloads `--outputs` into `./gpu-runs/JOB_ID/` (with `log.txt` and `result.json`) and then destroys the instance, unless the job was started with `--linger DURATION`, which keeps it that long. A job that is still running is refused. If the download fails the instance is kept so you can retry.
- `status` cost is an estimate: the rented hourly price times the time since creation, until the instance is destroyed. `gpu job logs --json` returns the text in `log` with `next_offset`; pass it to `--offset` to read only what is new.
- A job whose instance vanished before collection is `expired` (it reached its deadline) or `lost`; its exit code stays in `status`, its outputs are gone.
- A job reads `destroying` when `gpu job outputs` or `gpu job cancel` asked Vast to destroy its instance and the destroy was not confirmed: the instance may still bill until its deadline. `gpu job outputs`, `gpu job cancel` and `gpu job ls` retry the destroy, and the job reads `cancelled`, `succeeded` and so on once it goes through. `--json` results carry `destroy_pending: true` until then.
- Job records written by an earlier gpu (record versions 1 and 2, before `mode` was saved) keep working, as container jobs. One version 1 record saved as `cancelled`, or as collected with no `--linger`, without its instance destroyed is read as `destroying`, so its destroy is retried. A record written by a newer gpu is refused with a message to upgrade.
- `status`, `logs` and `ls` check the Vast instance list first and only SSH to a running instance, with a short connect timeout, so they return quickly. A stopped or exited instance is reported `lost` with its `provider_status`; it still bills until `gpu job cancel` destroys it. A job whose supervisor is gone (`lost` while the instance runs) will not finish; `gpu job outputs` still downloads what its outputs folder holds and destroys the instance.
- Vast only. Modal sandboxes tie their helper process and output volume to one attached process, so Modal stays on blocking `gpu run`.

## Owners

Several agents can rent through one account. Label your launches so `gpu ls` shows who started what: pass `--owner NAME` to `gpu up` or `gpu run`, or set `GPU_OWNER=NAME` (the flag wins). NAME is 1-32 lowercase letters, digits, `_` or `-`. The owner is stored on the instance, so it survives across processes: in the label as `REPO@NAME` on Vast, Runpod and Modal, as the `gpu-owner` TPU label on Google Cloud, and as a `gpu-owner:NAME` tag on DigitalOcean (Droplet names must be hostnames).

```sh
GPU_OWNER=firstmate gpu up --no-repo --gpu 'RTX 4090' --expire 2h --yes
gpu ls --owner firstmate        # only that owner's instances; `--json` rows carry "owner"
```

If the same owner already has an instance on the provider being launched that has not ended (created, loading, running, READY and similar; not exited, stopped or deleted), `gpu up`/`gpu run` print a warning naming its ID and still launch (`owner_warning` with `--json`). Only that provider is queried, and other owners' instances never trigger it. Instances without an owner show a blank Owner column.

## Connect and edit

```sh
gpu ls                          # IDs, status, price, uptime, owner
gpu ssh 12345678 --exec         # connect; without --exec, print the command
gpu edit 12345678 --editor code # cursor, code, zed or nvim
gpu edit 12345678 --editor nvim --nvim-config ~/.config/nvim
```

Omit the ID to pick an instance.

- Cursor and VS Code need the Remote SSH extension and the `cursor` or `code` shell command; Zed needs `cli: install`.
- Neovim runs over SSH. `gpu` installs it on Linux hosts that lack it. `--nvim-config` takes a folder or git URL; it can run code, so use only configs you trust.

### SSH key: `ssh_key`

The Vast (`vast-ID`), Runpod and DigitalOcean (`~/.ssh/gpu_amd/`) aliases log in with `~/.ssh/id_ed25519`. To use another key, such as RSA-4096 or ECDSA P-384, set `ssh_key` in `~/.config/gpu/config.json` to its private key; the public key must be the same path plus `.pub`:

```json
{"ssh_key": "~/.ssh/id_rsa_gpu"}
```

Make the key, register its public half with Vast, and check it:

```sh
ssh-keygen -t rsa -b 4096 -f ~/.ssh/id_rsa_gpu       # RSA-4096
ssh-keygen -t ecdsa -b 384 -f ~/.ssh/id_ecdsa_p384   # or ECDSA P-384
vastai create ssh-key "$(cat ~/.ssh/id_rsa_gpu.pub)"
gpu setup --provider vast                            # checks the key files
gpu up --no-repo --mode container --gpu 'RTX 4090' --expire 2h --yes --dry-run
                                                     # prints SSH alias IdentityFile: ~/.ssh/id_rsa_gpu
```

For Runpod and DigitalOcean, register the `.pub` with their CLI as in [providers.md](providers.md#amd-instinct-experimental).

- The path starts with `~/` or `/`, names the private key (not the `.pub`), and contains no `"`, `\`, `%`, `$` or control characters, which ssh would expand or misread. A path with spaces is quoted in the alias.
- When `ssh_key` is set, `gpu setup --provider vast|runpod|do`, `gpu up` (also with `--dry-run`) on Vast, Runpod and DigitalOcean, and `gpu run`/`gpu job start` on Vast stop with exit 12 before anything is rented unless both files are readable regular files and the private key is not readable by other users (`chmod 600`, as ssh requires). gpu checks the files' type and permissions without opening the private key; it reads only the `.pub`, to match the keys registered on Runpod and DigitalOcean. A dry run also reports the key as `ssh_key` with `--json`.
- Unset, gpu uses `~/.ssh/id_ed25519` and checks it only where it always did (the Runpod and DigitalOcean `.pub` registration check).
- Vast adds account keys to an instance when it is created. An instance created before you registered the new key does not accept it: attach it with `vastai attach ssh ID "$(cat ~/.ssh/id_rsa_gpu.pub)"` or launch a new one. gpu rewrites each `vast-ID` alias with the current setting the next time it waits for that instance (`gpu ssh`, `gpu exec`, `gpu wait`), keeping the host key it recorded for it, and each Runpod/DigitalOcean alias on its next connection.
- Uploads and pulls refuse files named like the configured key or its `.pub`, like `id_rsa*`, `id_ecdsa*`, `id_ed25519*` and `id_dsa*`.
- Google Cloud TPUs use their own `~/.ssh/google_compute_engine`, not this setting.

## Attach a GPU to a local directory

For code that lives only on your computer: copy it up once, edit on the GPU (Zed or VS Code remote, or Neovim over SSH), and let `gpu sync` mirror the GPU's changes back. The GPU copy leads; the local directory is a mirror. Vast, Runpod, DigitalOcean and Google Cloud only; Modal has no SSH. In the interactive `gpu up` Repository picker, "From local directory..." (key 7) does the same: it asks for a path (Enter for the current directory), then asks about autosync.

```sh
gpu up --dir .                          # normal picker (it asks about autosync), then copy this folder to /workspace/NAME
gpu up --dir . --autosync               # same, answering yes without asking
gpu link 12345678 [--autosync]          # or attach an instance that is already running
gpu edit 12345678                       # opens /workspace/NAME, not /workspace
gpu sync                                # list linked instances and pull the GPU's changes here
gpu sync --watch                        # keep pulling until Ctrl-C
gpu sync --autosync                     # keep pulling in the background; gpu sync --no-autosync stops it
gpu sync 12345678 --include outputs     # also pull a gitignored folder (remembered)
gpu unlink 12345678
```

- Copy up: the same files as `gpu run` (everything non-ignored below the folder, uncommitted edits included), once, at launch or link. Secret-looking files are never sent. The cap is `--max-upload` (default 1G); `--dry-run` lists the upload. It needs rsync on both sides; `gpu` installs it on the instance if it can.
- Pull: the instance lists its files over SSH (inotify when available, polling otherwise); bursts of saves become one rsync of the changed files. `gpu sync` shows each linked instance as `in sync` or `behind by N files`.
- Conflicts: your local file is never overwritten silently. If you edited a file here since the last sync and the GPU changed it too, your file stays and the GPU version is saved beside it as `NAME.gpu-ID-TIME.EXT`, with a `CONFLICT` line. Move the saved copy over yours to take it. Local files are never deleted, including ones deleted on the GPU.
- What is pulled: new and changed GPU files that git would not ignore here, so `.venv`, caches and outputs stay on the GPU unless named with `--include`. Secret-looking files stay put. Files above `--max-file` (default 256M) are skipped with a warning; a terminal asks first.
- `gpu down` pulls once more before it destroys a linked instance. If that pull fails, skips files, or leaves changed gitignored or secret-looking files on the GPU, it stops: fix it (`gpu sync ID --include PATH` brings ignored files home), or pass `--discard-unsynced` to destroy anyway. Auto-destroy (`--expire`, `gpu expire`) cannot pull first, so changes not yet synced are lost at the deadline (`gpu expire` and `gpu link` say so for a linked instance); run autosync (below), keep `gpu sync --watch` running, or run `gpu sync` beforehand. `gpu sync` forgets links whose instance is gone.
- Autosync is `--watch` in a detached background process, one per link, so it outlives the terminal. It reconnects with a growing pause (10s up to 5 minutes) after a dropped connection or a sleeping laptop, and ends by itself when the instance is destroyed or the link removed. `gpu sync` lists each link's autosync as `running`, `running, reconnecting` or `off`, with its recent errors; `gpu down` stops it after the final pull, and `gpu unlink` stops it. While it runs it also pulls once more about three minutes before an armed auto-destroy deadline, if the instance can be reached; changes made after that, or while it cannot connect, are still lost. It does not start again after a reboot. Starting and stopping it is the only background work `gpu` does for you; there is nothing to install on the instance.
- Links and their last-synced state live in `~/.local/state/gpu/sync/`, and so do each autosync's log (`ID-HASH.log`, never secrets) and status. Only one sync of a link runs at a time; a manual `gpu sync` waits for autosync's pull in progress.

## Stop or destroy

```sh
gpu stop 12345678       # stop compute, keep the disk
gpu down 12345678       # delete the instance and disk; --yes skips the prompt
```

A stopped instance still bills for storage. When `gpu down` destroys a running instance, it prints the runtime and an estimated cost (hourly price times runtime; `billed_usd` and `runtime_seconds` with `--json`); Vast's own billing is authoritative.

## Auto-destroy a Vast instance

```sh
gpu expire 12345678 1h30m
gpu expire 12345678 18:30       # next 18:30 local time
gpu expire 12345678 show
gpu expire 12345678 cancel
```

Setting a deadline approves destruction, disk included, with no further prompt. A new deadline replaces the old one. Formats: `45m`, `1h30m`, `6pm`, `18:30`, or ISO `2027-01-15T18:30:00-08:00`. A bare number is an instance ID, so write `18:00`, not `18`.

The timer runs on the instance using its own Vast key, so your computer can go offline. It is not a billing guarantee: a stop, host failure or lost HTTPS access prevents expiry. After a reboot or a failed `expire`, run `gpu expire ID show`, then re-arm or run `gpu down ID`. The host needs bash, curl, flock and setsid. Sources: [instance keys](https://docs.vast.ai/api-reference/hello-world), [destroy endpoint](https://docs.vast.ai/api-reference/instances/destroy-instance).

## Scripts and JSON

Without a terminal, `gpu` never prompts. Vast/TPU `up` needs hardware, `--repo` or `--no-repo`, `--mode` (Vast) or `--zone` (TPU), `--expire` and `--yes`. To choose a Vast offer, search with `gpu offers --provider vast --json` and the same filter flags, then pass `--offer ID` (see [Compare Vast offers](#compare-vast-offers-gpu-offers---provider-vast)). Manual AMD workspaces instead require explicit hardware/repo and `--yes`, with no supported deadline. `down` needs an ID and `--yes`.

```sh
gpu offers --provider vast --gpu 'RTX 4090' --json        # read-only: matching offers, cheapest first
gpu up --no-repo --mode container --gpu 'RTX 4090' --expire 2h --yes --wait --json
gpu exec 12345678 -- python -c 'print("hello")'
gpu cp 12345678 ./data :/workspace/data -r
gpu cp 12345678 :/workspace/results ./results -r
```

`--wait-setup` also waits for the clone and setup. `exec` returns the remote exit code; use `sh -c` for shell syntax.

`gpu job` commands take `--json` too (`command` is `job start`, `job status`, and so on).

With `--json`, each command prints one object, `{"command":...,"ok":...,"result":...}`, plus `error` on failure. `gpu ls --json` prints a bare array unless you add `--envelope`.

| Exit | Meaning |
| --- | --- |
| 1 | error |
| 2 | usage or missing flags |
| 10 | no capacity |
| 11 | over `--max-price` |
| 12 | not set up (`gpu setup`) |
| 13 | sign-in expired |
| 14 | readiness timeout (also `gpu job logs` when the instance does not answer in time) |
| 15 | over `max_session_spend` or `max_daily_spend` |
| 16 | ID not found |
| 20 | `--command-timeout` or Modal helper timeout |
| 21 | Vast could not start the instance (see below) |

While a launch waits for a new Vast instance (`gpu run`, `gpu job start`, `gpu up` with `--expire` or `--wait`, and `gpu wait`), it reads Vast's status message on every poll. A definite launch error, such as an image that cannot be pulled (`manifest ... not found`, `pull access denied`, `repository does not exist`) or a container or VM that cannot be created, ends the wait at once instead of after the whole `--timeout`: `gpu run`, `gpu job start` and `gpu up --expire` destroy the new instance, settle the time it billed (`billed_seconds` in `--json`) and exit 21 with Vast's message. `gpu wait`, and `gpu up --wait` without `--expire` in a terminal, exit 21 and leave the instance for `gpu down ID --yes`. A slow pull or a plain `loading` keeps waiting. Containers and VMs behave the same.

A create timeout does not mean nothing was created: check `gpu ls` before retrying.
