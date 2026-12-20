# gpu

`gpu` rents GPU workspaces on Vast.ai, Runpod and DigitalOcean, TPU VMs on Google Cloud, and runs one-shot jobs on Vast or Modal. It runs on macOS and Linux.

Every launch rents a paid machine. Use `--expire` where supported, and check `gpu ls` for anything still running. `gpu <command> --help` lists every flag; the docs below cover the rest.

## Install

1. Install [Rust](https://rustup.rs/), [GitHub CLI](https://cli.github.com/) and `curl`.
2. Give `gpu` your Vast API key: set `VAST_API_KEY`, or save the key in `~/.config/vastai/vast_api_key` (where `vastai set api-key` saves it; `gpu` looks there second and needs no `vastai`). Run `gh auth login` so `gpu` can list your repos.
3. From this checkout:

   ```sh
   cargo install --path . --locked
   gpu up --no-repo --mode container --gpu 'RTX 4090' --yes --dry-run   # preview, rents nothing
   ```

## Use

```sh
gpu up                                        # pick repo, mode, GPU and offer
gpu run --gpu 'RTX 4090' --expire 30m --yes -- python train.py   # one-shot job
gpu offers --provider vast --gpu 'RTX 3090' --min-gpu-power 300  # compare offers; filters below
gpu ssh 12345678                              # connect
gpu down 12345678                             # destroy instance and disk
```

Vast searches and launches (`gpu offers`, `gpu up`, `gpu run`, `gpu job start`) share the offer filters `--gpu`, `--num-gpus`, `--min-gpu-ram` (GB per GPU), `--min-gpu-power` and `--max-gpu-power` (the GPU's power limit, whole watts per GPU), `--max-price`, `--disk`, `--reliability`, `--unverified` and `--mode`; see [Usage](docs/usage.md#compare-vast-offers-gpu-offers---provider-vast).

`gpu setup` writes the config to `~/.config/gpu/config.json`.

## Docs

- [Usage](docs/usage.md): workspaces, offers, jobs, owners, connect and edit, sync, stop, auto-destroy, scripts and JSON
- [Providers](docs/providers.md): Modal, AMD Instinct, Google Cloud TPUs
- [Configuration](docs/configuration.md): config keys and spend caps
- [MCP server](docs/mcp.md): run `gpu job`s from Claude
- [Development](docs/development.md): checks and CI
