# Providers

Modal jobs, experimental AMD workspaces and Google Cloud TPUs. Vast usage is in [usage.md](usage.md).

## Modal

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

Install `runpodctl >= 3.1.1` or `doctl >= 2.4.0`; authenticate with that CLI, never gpu config. Register your SSH public key with the provider: `~/.ssh/id_ed25519.pub`, or the `.pub` of the key the `ssh_key` setting names ([usage.md](usage.md#ssh-key-ssh_key)), for example `runpodctl ssh add-key --key-file ~/.ssh/id_rsa_gpu.pub` or `doctl compute ssh-key import gpu-rsa --public-key-file ~/.ssh/id_rsa_gpu.pub`. `gpu setup --provider runpod|do` checks that the provider lists that exact key; `do.ssh_keys` must name its ID or fingerprint. Add provider settings to `~/.config/gpu/config.json` (no secrets):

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
