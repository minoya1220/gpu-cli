# Configuration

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

Other keys: `container_image` and `vm_image` (the images `--mode container` and `--mode vm` boot; `vm_image` defaults to `docker.io/vastai/kvm:cuda-12.8.1-auto` and needs an explicit tag), `vm_disk` (GB, default 130), `known_good_margin` (default `0.25`: a launch that picks its own offer takes a known-good machine priced up to 25% above the cheapest; see [Known-good machines](usage.md#known-good-machines)), and `ssh_key` (the private key the Vast, Runpod and DigitalOcean SSH aliases use, default `~/.ssh/id_ed25519`; see [usage.md](usage.md#ssh-key-ssh_key)).

`max_session_spend` refuses a launch whose estimated cost up to its deadline exceeds that many USD. `max_daily_spend` bounds the total: a launch is refused (exit 15) when the estimated cost of every launch started in the last 24 hours plus this launch's estimate to its deadline exceeds that many USD, and the message states the three amounts. Each launch reserves its estimate in `~/.local/state/gpu/spend.json` (`$XDG_STATE_HOME/gpu/`) before its create request, under the same lock as the check, only while the cap is set; a launch the provider definitely rejected gives its reservation back, and one whose create is unverified (a timeout) keeps it; when the instance is destroyed (`gpu down`, a `gpu run` that ends, `gpu job outputs`, `gpu job cancel`, or a job found gone) its launch counts what it billed: Vast's billed estimate for `gpu down`, the rented price times the time it ran otherwise, but never more than the estimate it was approved at, so a settled bill cannot refuse later launches. Entries older than 24 hours are pruned. A launch whose cost cannot be estimated (no deadline, unknown price, manual AMD workspaces) is refused when either cap is set. A ledger that cannot be read, parsed or written also refuses launches (exit 15) until it is fixed or removed; it is never treated as empty. `--dry-run` prints the window total and the remaining budget and records nothing. The cap counts estimates, not your bill. Keep secrets out of this file. SSH aliases go in `~/.ssh/vst_config`, `~/.ssh/gpu_gcp_config` and `~/.ssh/gpu_amd/`. Rented Vast hosts reuse addresses and ports, so each `vast-ID` alias (container or VM) and `gpu ssh ID --exec` record that instance's host key in its own file, `~/.local/state/gpu/known_hosts/vast-ID` (`$XDG_STATE_HOME/gpu/`), deleted with the instance; `~/.ssh/known_hosts` is never read or written for them, so a key left by an earlier rental on the same host and port cannot block a new instance. While a new instance boots (`gpu run`, `gpu job start`, `gpu up`), before readiness passes and before anything is uploaded or run, a changed key replaces the recorded one: a Vast VM can answer with one host key early in boot and another once its own sshd starts. Readiness (SSH, and for a VM its GPU check) pins the key; after that, and for every command on an existing instance, a changed key is fatal (`Host key verification failed` ends the SSH wait at once).
