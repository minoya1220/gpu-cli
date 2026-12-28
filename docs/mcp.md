# MCP server for Claude

`mcp/` is a small MCP server that lets Claude sessions, including claude.ai and cloud sessions, run `gpu job`s. It runs on your Mac, listens only on localhost, and is reached through Tailscale Funnel. Callers log in with GitHub; only the accounts in its config get in.

Tools: `search_offers` (the matching Vast offers from `gpu offers --provider vast`, cheapest first, at most `limit` of them (default 10, up to 25), each with its estimated cost for `expire` and `known_good`, which is true when a job started on that machine in the same mode in the last 7 days on the server's gpu (see [Known-good machines](usage.md#known-good-machines)); `run_job` without `offer` prefers such a machine within gpu's `known_good_margin`, still under the price it reserved), `run_job` (code from `source_repo` at `ref`, plus optional small inline `files`, and optionally an `offer` ID from `search_offers`, which gpu checks against the same filters and the price cap; both take `min_gpu_ram` in GB per GPU, `min_gpu_power` and `max_gpu_power` in whole watts per GPU (Vast's `gpu_max_power`, passed straight through to gpu's `--min-gpu-power` and `--max-gpu-power`, which refuse a minimum above the maximum; an offer that lists no power limit never matches a power bound, and `search_offers` shows each offer's limit as `gpu_max_power_w`), and `mode`: `"container"` (default) or `"vm"` for a Vast VM, which exposes the GPU performance counters Nsight Compute needs and boots slower; search with the same `mode` you run with, see [Profile on a Vast VM](usage.md#profile-on-a-vast-vm---mode-vm)), `job_status`, `job_logs` (tail or from an offset, size-capped; for a finished job whose machine does not answer in time it returns `retryable: true` instead of an error, and after `job_outputs` it reads the collected log), `job_outputs` (downloads results, destroys the instance, returns small text files inline and the rest as a list with sizes, readable in chunks), `cancel_job` and `list_jobs`. There is no `up`, `exec`, `ssh`, `cp`, `--env` or `--allow-secrets`, and results go only back to the caller.

- A VM job (`mode: "vm"`) keeps every cap and refusal below; an `image` override is refused for it, since a VM boots the server's `vm_image`. `job_status` and `list_jobs` report each job's `mode`.
- Each job's `--owner` is the caller's lowercased GitHub login (or `[owner_labels]`); a job owned by anyone else is "not found".
- Slow calls return quickly: `run_job` gives a `launch_id` to poll with `job_status` while the machine boots, and `job_outputs`/`cancel_job` say `collecting`/`cancelling` until done. Claude documents a 300-second tool timeout for custom connectors, but some clients drop calls at 60 seconds, so no call waits longer than `tool_wait_seconds` (default 20). A server restart forgets pending `launch_id`s; the gpu processes carry on and `list_jobs` shows the job once it runs.
- Server caps: `max_price_per_hour` and `max_expire` per job, and `daily_spend_per_caller` over the last 24 hours. A launch reserves the most it may rent at per hour times its lifetime: `run_job` first runs the same search as `search_offers` (`gpu offers --provider vast` with the launch's filters and price cap) and takes the price of the third cheapest match (the dearest when fewer match), then starts gpu with that price as `--max-price` and `--retries 2`. gpu still rents the cheapest match first, and when a host fails before the job starts each retry has another machine under the price; neither the first attempt nor a retry rents dearer, and the price is never above the caller's or the server's cap. With a named `offer` the reservation is that offer's price, since gpu does not retry a named offer. No matching offer refuses the launch and reserves nothing; an offer that is gone or got dearer before the create makes gpu find nothing under that price, which gives the reservation back. gpu's attempts run one after another under the launch's one deadline, so together they bill at most the reservation; if gpu ever reports renting above it, the result carries a `warning` and the daily cap counts the most the launch can bill. The reservation becomes the rented price times the lifetime once the job runs. Once its instance is destroyed (seen by `job_outputs`, `cancel_job`, `job_status`, `list_jobs` or another call on the job), it settles at the rented price times the time the instance billed, from gpu's job record; a launch that rented an instance, failed, and was destroyed settles the same way from gpu's `billed_seconds`. A launch whose gpu output shows it never reached the create request gives its reservation back, one whose destroy gpu could not confirm settles at the rented price times the lifetime, and one that died without output keeps it. A launch's result (and a failed launch's `start_failed` poll) carries gpu's `attempts` list, with `instance_id` in place of `id`, and each failed attempt's bill moves out of the launch's reservation into its own ledger entry. A settled launch, failed attempts included, counts at most its reservation, so a late destroy never pushes a caller over the cap. A cap that is not a finite positive number is refused at startup. gpu's own `max_session_spend`/`max_daily_spend` still apply as a total cap for the server's account.
- `audit.jsonl` in `data_dir` has one JSON line per tool call and login: time, caller, tool, arguments (inline files as names and sizes), job ID and status. Calls the SDK rejects for a wrong argument type never reach the server code and are not logged.
- Tokens are the server's own (1 hour access, 30-day rotating refresh), stored as SHA-256 hashes in `oauth.json`. A refresh token works once; presenting a used one again revokes every token of that login, since two parties then hold it. The one exception is a retry: within 60 seconds of the refresh, and while the token it returned is unused, the old token just gets `invalid_grant`. Registered clients without a live token are forgotten after an hour (oldest first when 100 are stored), so open registration cannot fill the store; when the store is full, clients still in the middle of a login go too, oldest first, so logins nobody finishes cannot hold every slot. At most 256 logins wait on GitHub at once, 8 per client, the oldest dropped first. This bounds memory and keeps registration open, but someone sending many registrations and logins can still push out a login in progress, which then has to start again; there is no rate limit. A login must finish in the browser that started it: the `/authorize` redirect sets a cookie for `/github/callback`, and a callback without it is refused, so a GitHub link from someone else's login cannot hand them a code. This does not cover someone sending an allowed user their `/authorize` link instead: that browser sets the cookie itself, and if GitHub approves without a prompt, the code goes to the client's redirect with the sender's `state`. With the redirect allowlist limited to claude.ai, the remaining defence is claude.ai's own `state` check. The allowlist is checked at login and on every call, so removing an account from the config cuts it off on its next call.
- List callers by numeric GitHub user ID in `allowed_github_ids`. A GitHub login can be renamed and then taken by another account; the ID stays with the account. `gh api users/USERNAME --jq .id` prints it. `allowed_github_users` still works, matched case-insensitively against the login, and the server warns at startup while it is in use. Tokens issued before the server knew IDs carry none, so an ID-only config asks those callers to log in again. Owner labels and spend ledger keys still follow the login, so a renamed caller gets a fresh label and ledger.
- `run_job` clones `source_repo` on the server with the server user's git credentials, so every allowed caller can run, and so read, any repository those credentials reach. Set `allowed_source_repos` to a list of patterns to limit that: shell globs where `*` matches any characters, `/` included, compared case-insensitively with `source_repo` exactly as the caller wrote it, so list each form callers use (`"acme/*"`, `"https://github.com/acme/*"`). An empty list allows none. Unset, any repository is allowed, and the server warns at startup when more than one GitHub user is allowed.

Setup:

1. Create a macOS user for the server, e.g. `gpumcp`, as a Standard user. Install `gpu` for it, save the Vast key as that user (`VAST_API_KEY` in the server's environment, or `~/.config/vastai/vast_api_key`), and give it a gpu config with `max_daily_spend`. It holds only the Vast key: public repos need nothing more; for private repos give it a fine-grained read-only GitHub token limited to those repos (for example with `gh auth login` as that user), never your own credentials.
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
   # allowed_source_repos = ["acme/*", "https://github.com/acme/*"]  # default: any repository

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
