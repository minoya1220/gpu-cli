# gpu

`gpu` rents GPU workspaces on Vast.ai, Runpod and DigitalOcean, TPU VMs on Google Cloud, and runs one-shot jobs on Vast or Modal. It runs on macOS and Linux.

Every launch rents a paid machine. Use `--expire` where supported; experimental AMD workspaces require manual deletion. Check `gpu ls` for anything still running. `gpu <command> --help` lists every flag.

## Install

1. Install [Rust](https://rustup.rs/), the [`vastai` CLI](https://github.com/vast-ai/vast-python) and [GitHub CLI](https://cli.github.com/).
2. Sign in to `vastai`, and run `gh auth login` so `gpu` can list your repos.
3. From this checkout:

   ```sh
   cargo install --path . --locked
   gpu up --no-repo --mode container --gpu 'RTX 4090' --yes --dry-run   # preview, rents nothing
   ```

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

- `--yes` without `--offer` takes the cheapest matching offer. Flag launches use verified hosts only; `--unverified` adds the rest.
- `--min-gpu-ram GB` keeps only offers with at least that much memory per GPU, for models sold in several sizes: `gpu up --gpu 'RTX 5060 Ti' --min-gpu-ram 15` skips the 8 GB cards. It is Vast's own `gpu_ram` search filter (GB, as in `vastai search offers 'gpu_ram>=15'`), so the cheapest pick, `--yes`, `--dry-run` and the picker all respect it, and an `--offer` below it is refused with its memory. `gpu up`, `gpu run` and `gpu job start` take it on Vast. Every offer list and the picker show each offer's memory per GPU (`gpu_ram=16.3GB`); with `--json` the result has `gpu_ram_gb`. Vast reports MB, so a 16 GB card reads 16.3 and an 8 GB card 8.2. Modal and TPUs do not accept the flag: a Modal GPU name sets its memory (`A100-40GB`, `A100-80GB`) and a TPU type has fixed memory.
- `--repo NAME` uses your configured owner or `gh` login. Other HTTPS hosts work; `git@` URLs need keys already on the instance.
- Private GitHub repos need `GH_TOKEN` set in your Vast account environment. `gpu` never uploads your local GitHub token or Vast API key.
- `--expire 2h` counts from now, boot included, and is armed on the instance before SSH works, so it holds if you press Ctrl-C or your computer dies.

### Compare Vast offers: `gpu offers --provider vast`

```sh
gpu offers --provider vast --gpu 'RTX 5060 Ti'                      # cheapest 20, rents nothing
gpu offers --provider vast --gpu 'RTX 5060 Ti' --min-gpu-ram 15 --json
gpu offers --provider vast --num-gpus 2 --max-price 1.5 --sort reliability --limit 50
gpu run --gpu 'RTX 5060 Ti' --min-gpu-ram 15 --offer 12345 --expire 30m --yes -- python train.py
```

It lists every matching offer with its ID, Vast machine, GPU model and count, memory per GPU, hourly price, reliability, verification and location. It takes the launch filters with their `gpu up` meanings: `--gpu` (omit it to search every model), `--num-gpus`, `--min-gpu-ram`, `--max-price`, `--interruptible`, `--disk`, `--reliability`, `--unverified` and `--mode` (default `container`, which `gpu run` and `gpu job start` use). It runs the same search as a launch with `--yes`, verified hosts only unless `--unverified`, so an ID it lists is one `gpu up`, `gpu run` or `gpu job start` accepts with the same flags and `--offer ID`. Without `--sort` the rows are in the order `--yes` picks from, cheapest first, so the first row is what `--yes` rents; `--sort price|gpu-ram|reliability` reorders them. `--limit` (default 20) caps the rows; `matched` counts them all. With `--interruptible` the price is the minimum bid, as a launch reports it, while the default order stays the one `--yes` uses (`--sort price` orders by the bid). No match exits 10, or (without a terminal) 11 when only `--max-price` excludes offers, as the launch would.

With `--json` the result has `provider`, `mode`, the Vast `query`, `matched`, and `offers`: a list of `{"id", "machine_id", "gpu", "num_gpus", "gpu_ram_gb", "price_per_hour", "reliability", "verification", "location"}`, in the units the launch commands report. A script or agent should search like this, pick an offer, then launch it with `--offer`, instead of retrying `--dry-run` or calling `vastai` itself. Vast offer IDs are not stable between searches: a search shows one offer per machine, but which of a machine's offers it shows changes, and Vast cannot search by offer ID. So `--offer ID` first looks for the ID in a fresh search with the same flags and, when it is missing there, searches that offer's machine (remembered for 6 hours from any recent search, in `~/.cache/gpu/vast_offer_machines.json`) with the same flags. A machine search also shows one offer per machine and varies which, so when it shows another offer on that machine that meets every filter instead of the named one, gpu launches that offer: it prints a one-line note, the dry run's request names it, and `--json` reports `offer_requested` (your ID) and `offer_id` (the one launched; the same ID when nothing was substituted). If the machine has no matching offer left, the launch exits 10; if Vast still has the offer but it fails a filter, the error names which (GPU RAM, price, GPU count, reliability, verification and so on). Nothing is rented in either case; run `gpu offers` again.

## Run a one-shot job

```sh
gpu run --gpu 'RTX 4090' --expire 30m --dry-run -- python bench.py   # list files, rent nothing
gpu run --gpu 'RTX 4090' --expire 30m --yes --env HF_TOKEN -- python train.py
```

`gpu run` rents a Vast container, uploads your files, runs setup and the command, downloads results, then destroys the instance.

- Upload: the current folder and below, nothing above it; the job starts in that folder. In a git repo, every non-ignored file there including uncommitted edits; elsewhere, all files minus `.venv`, `node_modules` and caches. `--dry-run` lists them. Secret-looking files (`.env*`, SSH keys, `*.pem`, `.netrc`, `.aws/`, `credentials*.json`) are refused unless you pass `--allow-secrets`. The cap is `--max-upload` (default 1G).
- `--include PATH` (repeatable) also uploads a file that git ignores or does not track, such as a job script you just wrote: `gpu run --gpu 'RTX 4090' --expire 30m --include gpu-runs/job.sh --yes -- sh gpu-runs/job.sh`. The path must stay inside the current folder (no absolute paths, `..`, directories or escaping symlinks) and goes through the same secret check, `--max-upload` and `--dry-run` listing.
- `--source-repo REPO --ref REF` (both required together, on `gpu run` and `gpu job start`) upload a git commit instead of the current folder, for a caller that cannot share its files, such as a cloud session that pushed a branch: `gpu job start --gpu 'RTX 4090' --expire 30m --source-repo acme/widgets --ref my-branch --yes -- python train.py`. `REPO` is resolved like `gpu up --repo` (`owner/name`, a bare name under your configured owner, or an HTTPS/`git@` URL). Your machine clones it with your local git credentials into a temporary folder, resolves `REF` (commit, branch or tag) to a full commit SHA, uploads that tree (committed files only) and deletes the clone, including on failure; no credential is sent to the rented machine. Secret refusal, `--max-upload`, `--include` (still read from the current folder) and `--dry-run` apply to the fetched files, and `--dry-run` shows the resolved commit. With `--json`, `gpu run`, `gpu job start` and `gpu job status` add `source_repo`, `source_ref` and `source_commit` (and the job record keeps them); without the flags nothing changes. Unknown repositories, unknown refs and refused credentials are reported as separate errors.
- Setup: `uv.lock`, `pyproject.toml` or `requirements.txt` is installed with uv. On a CUDA/torch `--image`, pass `--no-setup` or your own `--setup CMD` so uv does not reinstall torch.
- Secrets: `--env NAME` sends a local variable over SSH stdin, never in arguments or Vast metadata. Job output is not filtered.
- Results: write to `outputs/`. They land in `./gpu-runs/<time>-<id>/` with `log.txt` and `result.json`; add `gpu-runs/` to `.gitignore`.
- `--expire` must exceed 10 minutes, which are reserved for downloading results. `--timeout` limits the readiness wait (SSH; on Modal, image build/pull and GPU scheduling), not the job.
- Retries: when gpu picked the offer (`--yes`, no `--offer`) and the host fails before your command starts (it never answers SSH, stays loading, vanishes, or drops SSH during setup or upload), gpu destroys it, confirms the destroy, and launches again on another machine, up to `--retries N` more times (default 2; `0` turns it off). Each retry searches again with the same flags and caps and skips every machine that already failed in this launch. It keeps the original `--expire` deadline, counts the earlier attempts' bills against `max_session_spend` and `max_daily_spend`, and is refused with exit 15 like any launch when a cap would be passed. A failure after the start request (a non-zero exit, a crash, a timeout, an instance lost mid-run) is never retried, nor is a refusal, a provider rejection, or a launch with `--offer` (gpu suggests dropping it). Each failed attempt prints one line with its machine, location, stage, reason and bill; with `--json` the result has `attempts`, a list of `{"machine_id", "offer_id", "id", "gpu", "location", "price_per_hour", "phase", "error", "billed_seconds", "cost", "job_id"}`, oldest first, where `phase` is how far the attempt got (`searching`, `requested`, `created`, `booting`, `uploading` or `started`) and `error` is the exit code name, or null for the attempt that succeeded.
- Ctrl-C once stops the job, downloads partial outputs and destroys the instance; twice skips the download; three times exits at once and prints the cleanup command. If the CLI dies, only the deadline remains.

The job's exit code passes through. `run` adds 17 job timeout, 18 instance lost, 19 cleanup unverified (it may still bill: run `gpu down ID --yes`) and 130 cancelled.

### Launch log: `gpu launches`

`gpu run` and `gpu job start` append one JSON line per launch attempt to `~/.local/state/gpu/launches.jsonl` (`$XDG_STATE_HOME/gpu/`, next to `spend.json`): `time`, `owner`, `provider`, `machine_id`, `offer_id`, `id` (the instance), `gpu`, `location`, `price_per_hour`, `phase` (how far it got), `outcome` (`ok` or the exit code name), `host_failed` (it failed before the command started, through no fault of the request), `billed_seconds`, `cost` and `job_id` when there is one. It never holds the command, its arguments, file names, environment or anything secret. Each write replaces the file whole under a lock, so a line is all there or absent, and drops lines older than 30 days. The log never blocks or fails a launch: a log that cannot be read or written, or a damaged line, is reported once and ignored.

A new launch skips offers on machines with a `host_failed` line in the last 24 hours, and says how many it skipped; `--retry-bad-hosts` uses them anyway, and a launch with `--offer` is never filtered. When every match was skipped, the launch exits 10 and names the flag.

```sh
gpu launches               # the 20 most recent attempts, newest first
gpu launches --limit 100 --json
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

- `gpu job start` takes the flags of `gpu run` and goes through the same checks (required `--expire`, spend caps, `--owner`, secret refusal, `--include`, `--max-upload`), then prints the job ID. With `--json` the result has `job_id`, `id` (the Vast instance), `provider`, `owner` and `expires_at`. `gpu run` is the same steps plus waiting and collecting, so it behaves exactly as before.
- The job is saved as `~/.local/state/gpu/jobs/JOB_ID.json` (under `$XDG_STATE_HOME`), so any later `gpu` process finds it by ID; the Vast instance ID works too. The record holds no credentials.
- The exit code, log and outputs stay on the instance after the job ends. The instance destroys itself at `--expire` whether or not anyone collects them, so run `gpu job outputs` before then.
- `gpu job outputs` downloads `--outputs` into `./gpu-runs/JOB_ID/` (with `log.txt` and `result.json`) and then destroys the instance, unless the job was started with `--linger DURATION`, which keeps it that long. A job that is still running is refused. If the download fails the instance is kept so you can retry.
- `status` cost is an estimate: the rented hourly price times the time since creation, until the instance is destroyed. `gpu job logs --json` returns the text in `log` with `next_offset`; pass it to `--offset` to read only what is new.
- A job whose instance vanished before collection is `expired` (it reached its deadline) or `lost`; its exit code stays in `status`, its outputs are gone.
- A job reads `destroying` when `gpu job outputs` or `gpu job cancel` asked Vast to destroy its instance and the destroy was not confirmed: the instance may still bill until its deadline. `gpu job outputs`, `gpu job cancel` and `gpu job ls` retry the destroy, and the job reads `cancelled`, `succeeded` and so on once it goes through. `--json` results carry `destroy_pending: true` until then.
- Job records written by an earlier gpu (record version 1) keep working. One saved as `cancelled`, or as collected with no `--linger`, without its instance destroyed is read as `destroying`, so its destroy is retried. A record written by a newer gpu is refused with a message to upgrade.
- `status`, `logs` and `ls` check the Vast instance list first and only SSH to a running instance, with a short connect timeout, so they return quickly. A stopped or exited instance is reported `lost` with its `provider_status`; it still bills until `gpu job cancel` destroys it. A job whose supervisor is gone (`lost` while the instance runs) will not finish; `gpu job outputs` still downloads what its outputs folder holds and destroys the instance.
- Vast only. Modal sandboxes tie their helper process and output volume to one attached process, so Modal stays on blocking `gpu run`.

### Modal

Modal needs [uv](https://docs.astral.sh/uv/getting-started/installation/), not the `modal` command.

```sh
uvx modal@1.6.3 token new
gpu setup --provider modal
gpu run --provider modal --gpu T4 --expire 30m --yes -- python train.py
gpu ls --provider modal
gpu down modal:sb-EXAMPLE --yes
```

- Use Modal GPU names. `--cpu` (default 4) and `--memory` (GiB, default 16) set the size. `--expire` must exceed 10 minutes and be at most 24 hours; build, scheduling, upload and setup count against it.
- `--timeout` defaults to 20 minutes on Modal, as the first pull of a large CUDA image can take over 10. The wait is also capped at `--expire` minus 10 minutes. A timeout says whether the image or GPU scheduling was still pending.
- Behind a proxy, Modal uses `HTTPS_PROXY`/`ALL_PROXY` (HTTP or SOCKS) and `NO_PROXY`.
- `--max-price`, `max_session_spend` and `max_daily_spend` check an estimate, not your bill; Modal also bills setup, idle and download time.
- GPU Sandboxes can be preempted and the job is never rerun. Outputs sync to a Volume every 30 seconds; checkpoint your work.
- If the CLI dies, the Sandbox still ends at its deadline, but its output Volume keeps billing storage. `gpu ls --provider modal` shows it as `outputs-only`. Recover and delete it:

  ```sh
  gpu cp modal:volume:gpu-cli-run-<run-id> :/ ./recovered --recursive
  gpu down modal:volume:gpu-cli-run-<run-id> --yes
  ```

While a Sandbox runs, `gpu exec`, `gpu cp` and `gpu ssh --exec` work on its `modal:sb-...` ID. Modal has no `up`, `edit`, `stop` or `expire`.

## AMD Instinct (experimental)

Runpod Secure Cloud containers and DigitalOcean VMs support **one MI300X only**. Both backends are **untested against real rentals**; stock, image/SSH/copy and profiler hardware counters remain unverified. No automatic fallback.

Install `runpodctl >= 3.1.1` or `doctl >= 2.4.0`; authenticate with that CLI, never gpu config. Register `~/.ssh/id_ed25519.pub` with the provider. Add provider settings to `~/.config/gpu/config.json` (no secrets):

```json
{
  "runpod": {"image": "YOUR_ROCM_IMAGE@sha256:DIGEST", "datacenter": "DATACENTER"},
  "do": {"region": "atl1", "ssh_keys": "REGISTERED_KEY_ID"}
}
```

AMD repositories clone to `/workspace/repo`; no automatic dependency install. The Runpod image must start sshd/SFTP from its own start command and provide bash, git and tar; gpu keeps that command and starts workspace setup on the first SSH connection (`gpu wait ID --wait-setup`, `ssh`, `exec`, `cp` or an editor). Port 22 must map to a public IP. Proxy SSH cannot support copy/editors. DO resolves `gpu-amd-base` to an image ID; override with `do.image` after validation. These paths never install CUDA or Nsight.

```sh
gpu setup --provider runpod       # or --provider do; read-only CLI/auth/key checks
gpu offers --provider runpod      # choose runpod.datacenter from stock hints
gpu up --provider runpod --gpu MI300X --no-repo --dry-run
gpu up --provider do --gpu MI300X --no-repo --yes --wait
gpu ls --provider do
gpu cp do:atl1:ID ./input :/workspace/input
gpu down do:atl1:ID --yes          # polls for verified absence
```

Manual AMD workspaces have **no auto-destroy**. `--yes` approves renting until manual deletion; remove `default_expire` to use them. `--expire`, `gpu expire`, live `gpu run` and a configured `max_session_spend` or `max_daily_spend` on manual launches fail closed. `gpu run --provider runpod|do --gpu MI300X --expire 30m --dry-run -- COMMAND` uses the shared upload/planning checks only; its estimate is hypothetical, not an enforced deadline.

`--max-price` checks the hourly estimate: Runpod includes container disk ($0.10/GB-month, estimated at 730h/month); DO includes its fixed boot disk. Network/tax and independent retained resources are extra. Runpod stop loses the container filesystem and still bills retained storage; DO power-off continues **full GPU billing**. `down` deletes the Pod/Droplet, not independent volumes, snapshots or backups. IDs are `runpod:ID` and `do:REGION:ID`; bare numbers remain Vast.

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

## Google Cloud TPUs

Setup, once:

1. Install [gcloud](https://cloud.google.com/sdk/docs/install) and run `gcloud auth login`. Use a throwaway project with billing, TPU quota, a default VPC and SSH firewall access, and `roles/tpu.admin`, `roles/editor` or `roles/owner`.
2. Run `gpu setup`, pick Google Cloud, and type the project ID to approve.

Setup enables the Compute, TPU, Cloud Tasks and Cloud Billing APIs and creates a `gpu-expiry` queue. It changes no IAM, networks or billing. TPU VMs run as the project's default Compute service account, so anyone on the VM gets its roles, possibly including deleting any TPU in the project. Let only trusted users and code on.

```sh
gpu setup --provider gcp --project PROJECT --location us-central1 --confirm-project PROJECT
gpu setup --provider gcp --remove --project PROJECT --confirm-project PROJECT
```

Launch and manage:

```sh
gpu up --tpu v6e-1 --no-repo --expire 2h --spot --yes
gpu ls --provider gcp
gpu ssh gcp:PROJECT:ZONE:NAME --exec
gpu stop gcp:PROJECT:ZONE:NAME            # on-demand only; expiry stays armed
gpu down gcp:PROJECT:ZONE:NAME --yes
gpu expire gcp:PROJECT:ZONE:NAME show
```

Short names from `gpu ls` work in place of full IDs. Without a terminal, also pass `--zone`. Prices are list rates without storage, network or tax.

Every TPU launch needs a deadline, 1 minute to 29 days ahead. Cloud Tasks deletes the node then, even with your computer and the VM offline. It is not a billing guarantee: a failed delete is not retried, so check the node is gone. Keep the setup config until every node is gone.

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

A create timeout does not mean nothing was created: check `gpu ls` before retrying.

## MCP server for Claude

`mcp/` is a small MCP server that lets Claude sessions, including claude.ai and cloud sessions, run `gpu job`s. It runs on your Mac, listens only on localhost, and is reached through Tailscale Funnel. Callers log in with GitHub; only the accounts in its config get in.

Tools: `search_offers` (the matching Vast offers from `gpu offers --provider vast`, cheapest first, at most `limit` of them (default 10, up to 25), each with its estimated cost for `expire`), `run_job` (code from `source_repo` at `ref`, plus optional small inline `files`, and optionally an `offer` ID from `search_offers`, which gpu checks against the same filters and the price cap; both take `min_gpu_ram` in GB per GPU), `job_status`, `job_logs` (tail or from an offset, size-capped; for a finished job whose machine does not answer in time it returns `retryable: true` instead of an error, and after `job_outputs` it reads the collected log), `job_outputs` (downloads results, destroys the instance, returns small text files inline and the rest as a list with sizes, readable in chunks), `cancel_job` and `list_jobs`. There is no `up`, `exec`, `ssh`, `cp`, `--env` or `--allow-secrets`, and results go only back to the caller.

- Each job's `--owner` is the caller's lowercased GitHub login (or `[owner_labels]`); a job owned by anyone else is "not found".
- Slow calls return quickly: `run_job` gives a `launch_id` to poll with `job_status` while the machine boots, and `job_outputs`/`cancel_job` say `collecting`/`cancelling` until done. Claude documents a 300-second tool timeout for custom connectors, but some clients drop calls at 60 seconds, so no call waits longer than `tool_wait_seconds` (default 20). A server restart forgets pending `launch_id`s; the gpu processes carry on and `list_jobs` shows the job once it runs.
- Server caps: `max_price_per_hour` and `max_expire` per job, and `daily_spend_per_caller` over the last 24 hours. A launch reserves the hourly price it will rent at times its lifetime: `run_job` first runs the same search as `search_offers` (`gpu offers --provider vast` with the launch's filters and price cap) and takes the cheapest match, or the named `offer`'s price, then starts gpu with that price as `--max-price`, so neither the first attempt nor a retry rents dearer. No matching offer refuses the launch and reserves nothing; an offer that is gone or got dearer before the create makes gpu find nothing under that price, which gives the reservation back. gpu's attempts run one after another under the launch's one deadline, so together they bill at most the reservation; if gpu ever reports renting above it, the result carries a `warning` and the daily cap counts the most the launch can bill. The reservation becomes the rented price times the lifetime once the job runs. Once its instance is destroyed (seen by `job_outputs`, `cancel_job`, `job_status`, `list_jobs` or another call on the job), it settles at the rented price times the time the instance billed, from gpu's job record; a launch that rented an instance, failed, and was destroyed settles the same way from gpu's `billed_seconds`. A launch whose gpu output shows it never reached the create request gives its reservation back, one whose destroy gpu could not confirm settles at the rented price times the lifetime, and one that died without output keeps it. `run_job` passes nothing new for retries, so gpu's default `--retries 2` applies: its result (and a failed launch's `start_failed` poll) carries gpu's `attempts` list, with `instance_id` in place of `id`, and each failed attempt's bill moves out of the launch's reservation into its own ledger entry. A settled launch, failed attempts included, counts at most its reservation, so a late destroy never pushes a caller over the cap. A cap that is not a finite positive number is refused at startup. gpu's own `max_session_spend`/`max_daily_spend` still apply as a total cap for the server's account.
- `audit.jsonl` in `data_dir` has one JSON line per tool call and login: time, caller, tool, arguments (inline files as names and sizes), job ID and status. Calls the SDK rejects for a wrong argument type never reach the server code and are not logged.
- Tokens are the server's own (1 hour access, 30-day rotating refresh), stored as SHA-256 hashes in `oauth.json`. Registered clients without a live token are forgotten after an hour (oldest first when 100 are stored), so open registration cannot fill the store. The allowlist is checked at login and on every call, so removing an account from the config cuts it off on its next call.
- List callers by numeric GitHub user ID in `allowed_github_ids`. A GitHub login can be renamed and then taken by another account; the ID stays with the account. `gh api users/USERNAME --jq .id` prints it. `allowed_github_users` still works, matched case-insensitively against the login, and the server warns at startup while it is in use. Tokens issued before the server knew IDs carry none, so an ID-only config asks those callers to log in again. Owner labels and spend ledger keys still follow the login, so a renamed caller gets a fresh label and ledger.

Setup:

1. Create a macOS user for the server, e.g. `gpumcp`, as a Standard user. Install `gpu` and `vastai` for it, run `vastai set api-key` as that user, and give it a gpu config with `max_daily_spend`. It holds only the Vast key: public repos need nothing more; for private repos give it a fine-grained read-only GitHub token limited to those repos (for example with `gh auth login` as that user), never your own credentials.
2. Create a GitHub OAuth app (Settings → Developer settings → OAuth Apps) with homepage `https://MACHINE.TAILNET.ts.net` and callback `https://MACHINE.TAILNET.ts.net/github/callback`. Keep its client ID and secret in the server's environment only, as `GPU_MCP_GITHUB_CLIENT_ID` and `GPU_MCP_GITHUB_CLIENT_SECRET`.
3. Install the server as that user, from this checkout: `uv sync --locked --directory mcp`. Write `~/.config/gpu-mcp/config.toml` (or pass `--config`, or set `GPU_MCP_CONFIG`) and check it with `mcp/.venv/bin/gpu-mcp --check`:

   ```toml
   public_url = "https://MACHINE.TAILNET.ts.net"
   allowed_github_ids = [12345678]  # yours: gh api users/YOUR_GITHUB_USER --jq .id
   # allowed_github_users = ["YOUR_GITHUB_USER"]   # still works, with a startup warning
   port = 8765                      # always bound to 127.0.0.1
   gpu_binary = "/Users/gpumcp/.cargo/bin/gpu"
   # data_dir = "~/.local/state/gpu-mcp"   # tokens, audit log, spend ledger, job folders
   # redirect_uris = ["https://claude.ai/api/mcp/auth_callback", "https://claude.com/api/mcp/auth_callback"]
   # allow_loopback_redirects = false     # true for `claude mcp add` in Claude Code
   # work_retention_days = 7               # delete launch folders of ended jobs after this many days

   [caps]
   max_price_per_hour = 2.0
   max_expire = "4h"
   daily_spend_per_caller = 20

   # [limits]  # defaults: log_max_bytes = 32768, output_file_max_bytes = 32768,
   #           # inline_file_max_bytes = 65536, tool_wait_seconds = 20
   ```

4. Run it with launchd, as `/Library/LaunchDaemons/dev.gpu-mcp.plist` (`sudo launchctl bootstrap system /Library/LaunchDaemons/dev.gpu-mcp.plist`). Make the plist `root:wheel` and mode 600, since it holds the secret:

   ```xml
   <?xml version="1.0" encoding="UTF-8"?>
   <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
   <plist version="1.0"><dict>
     <key>Label</key><string>dev.gpu-mcp</string>
     <key>UserName</key><string>gpumcp</string>
     <key>ProgramArguments</key><array><string>/Users/gpumcp/gpu-cli/mcp/.venv/bin/gpu-mcp</string></array>
     <key>EnvironmentVariables</key><dict>
       <key>PATH</key><string>/Users/gpumcp/.cargo/bin:/Users/gpumcp/.local/bin:/opt/homebrew/bin:/usr/bin:/bin</string>
       <key>GPU_MCP_GITHUB_CLIENT_ID</key><string>...</string>
       <key>GPU_MCP_GITHUB_CLIENT_SECRET</key><string>...</string>
     </dict>
     <key>RunAtLoad</key><true/><key>KeepAlive</key><true/>
     <key>StandardErrorPath</key><string>/Users/gpumcp/gpu-mcp.log</string>
   </dict></plist>
   ```

5. Publish it: `tailscale funnel --bg 8765` serves `https://MACHINE.TAILNET.ts.net` from `127.0.0.1:8765`. `tailscale funnel status` shows it and `tailscale funnel --https=443 off` stops it.
6. In claude.ai, Settings → Connectors → Add custom connector, URL `https://MACHINE.TAILNET.ts.net/mcp`, no client ID or secret: Claude registers itself (dynamic client registration) with callback `https://claude.ai/api/mcp/auth_callback`, then sends you to GitHub to log in. Claude Code signed in to claude.ai can use that connector. To add it to Claude Code directly (`claude mcp add --transport http gpu https://MACHINE.TAILNET.ts.net/mcp`), set `allow_loopback_redirects = true`, which accepts any `http://localhost:PORT` callback it registers.

Tests use a fake `gpu` binary and a scripted GitHub: `uv run --directory mcp pytest`.

## Configuration

`gpu setup` creates `~/.config/gpu/config.json` (or `$XDG_CONFIG_HOME/gpu/`). Keys override the defaults in `src/config.rs`:

```json
{
  "owner": "YOUR_GITHUB_USER",
  "disk": 20,
  "reliability": 0.95,
  "default_expire": "2h",
  "max_session_spend": 5,
  "max_daily_spend": 20
}
```

`max_session_spend` refuses a launch whose estimated cost up to its deadline exceeds that many USD. `max_daily_spend` bounds the total: a launch is refused (exit 15) when the estimated cost of every launch started in the last 24 hours plus this launch's estimate to its deadline exceeds that many USD, and the message states the three amounts. Each launch reserves its estimate in `~/.local/state/gpu/spend.json` (`$XDG_STATE_HOME/gpu/`) before its create request, under the same lock as the check, only while the cap is set; a launch the provider definitely rejected gives its reservation back, and one whose create is unverified (a timeout) keeps it; when the instance is destroyed (`gpu down`, a `gpu run` that ends, `gpu job outputs`, `gpu job cancel`, or a job found gone) its launch counts what it billed: Vast's billed estimate for `gpu down`, the rented price times the time it ran otherwise, but never more than the estimate it was approved at, so a settled bill cannot refuse later launches. Entries older than 24 hours are pruned. A launch whose cost cannot be estimated (no deadline, unknown price, manual AMD workspaces) is refused when either cap is set. A ledger that cannot be read, parsed or written also refuses launches (exit 15) until it is fixed or removed; it is never treated as empty. `--dry-run` prints the window total and the remaining budget and records nothing. The cap counts estimates, not your bill. Keep secrets out of this file. SSH aliases go in `~/.ssh/vst_config`, `~/.ssh/gpu_gcp_config` and `~/.ssh/gpu_amd/`.

## Development

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

CI also runs `cargo deny`, gitleaks, shellcheck, ruff and actionlint at versions pinned in `.github/workflows/ci.yml` and `scripts/ci-tool.sh`. Tests never touch real cloud accounts; test paid behavior by hand on throwaway instances with a 5-minute deadline.
