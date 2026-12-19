# Security review: MCP server, CLI and the boot-start kit endpoint (2026-12)

Scope: the MCP server in `mcp/` (OAuth, tokens, client registration, the spend
ledger, the job tools, output listing and reading), the CLI's handling of
credentials and remote commands, and the single-use kit endpoint added in draft
PR 46 (`boot-start-jobs`). Findings already fixed in earlier rounds (the `nan`
caps, settle clamping, failed-launch reservations, `sweep_work`, the job ID
allowlist, Basic and quoted-value redaction, local offer checks, PR 36 to 38)
are not repeated.

Threat model: anyone on the internet can reach the server's public URL (the
OAuth endpoints, `/github/callback` and, with PR 46, `/job-kit/`). Allowed
callers are trusted to spend within their caps but not to reach beyond them.
Vast hosts are third parties with root on the instance. Nothing here was run
against Vast, GitHub or a live server: every finding is shown by a local test.

| ID | Severity | Where | Finding | Status |
|----|----------|-------|---------|--------|
| SEC-1 | Medium | `auth.py` | A login can be finished by a browser that did not start it | Partly fixed |
| SEC-2 | Medium | `auth.py` | Unbounded pending logins; logins nobody finishes can lock out registration | Fixed |
| SEC-3 | Low | `auth.py` | A replayed refresh token is not detected | Fixed |
| SEC-4 | Medium, Low with the documented setup | `tools.py` | Any allowed caller can run any repository the server's git credentials reach | Fixed (opt-in list) |
| SEC-5 | Low | `config.py` | Jobs and spend follow the GitHub login, not the ID | Not fixed |
| SEC-6 | Low | `src/run.rs` | Output downloads have no size limit | Not fixed |
| KIT-1 | Medium | PR 46 `kits.py` | Any request's sweep deletes a kit another request is still sending | Fixed in #48 |
| KIT-2 | Low | PR 46 `server.py` | HEAD and Range requests use up a single-use kit | Fixed in #48 |
| KIT-3 | Low | PR 46 `kits.py` | A kit whose record was never written is never removed | Fixed in #48 |
| KIT-4 | Info | PR 46 `boot.rs` | `curl --retry` cannot recover a broken transfer of a single-use kit | Not fixed (design) |

## SEC-1: a login can be finished by a browser that did not start it (Medium)

`authorize` stored the GitHub `state` with the client and its redirect, but
nothing tied it to the browser that asked. So anyone can register a client
whose redirect is claude.ai's callback (registration is open; the redirect
allowlist only limits where the code goes), call `/authorize`, and send the
resulting GitHub link to an allowed user. GitHub approves an app the user has
approved before without a prompt, the callback issues a code for the
attacker's client, and the user's browser carries it to claude.ai's callback
with the attacker's `state`. Whether the attacker then gets tokens depends on
whether claude.ai's callback checks that the browser delivering the code is the
one that started that flow. That was not checked here; the server should not
rely on it.

Fix: `LoginBinding`, a small ASGI middleware, adds a cookie to the `/authorize`
redirect to GitHub, one per login (`gpu_mcp_login_<hash of state>`, scoped to
`/github/callback`, `HttpOnly`, `SameSite=Lax`, `Secure` on https). The
callback refuses a state whose cookie is missing or wrong, before asking
GitHub anything, and audits it. The cookie is set on the response to the
browser that asked `/authorize`, so a link sent to someone else carries no
cookie. Tests: `test_sec1_*` in `mcp/tests/test_security.py`. The callback
drops the cookie however the login ends.

Not closed: the attacker can send the `/authorize` link instead of the GitHub
link. Every value the login is bound to (client, redirect, `state`, PKCE
challenge) is in that link's query string, so the user's browser follows it,
sets the cookie itself, and the login finishes as before. The cookie stops the
GitHub-link variant only. What remains rests on the redirect allowlist, which
sends codes only to claude.ai, and on claude.ai checking its own `state`. A
consent page at `/authorize` (naming the client and redirect, with a
CSRF-protected POST before the GitHub redirect) is what the MCP specification
asks of a proxy with a static upstream client, but here it would show the same
redirect as a real login, so it would help only a user who reads the client's
name. Left as the owner's call.

## SEC-2: pending logins are unbounded and can lock out registration (Medium)

Each `/authorize` call added an in-memory pending login for 10 minutes, with no
limit, so unauthenticated requests could grow the server's memory. And
`_prune_clients` kept every client with a pending login, so registering 100
clients and starting a login for each held every slot: the next registration,
such as claude.ai reconnecting, got "Too many registered clients".

Fix: at most 8 pending logins per client and 256 in all, oldest dropped first.
When the store is full after dropping idle clients, clients that are only
mid-login (no live token) go too, oldest first, with their logins. A client
with a live token is never dropped. Tests: `test_sec2_*`.

This bounds memory and keeps registration open; it does not stop a flood of
registrations and logins from pushing out a login in progress (the user then
starts again). Closing that needs rate limiting, or refusing new logins instead
of dropping young ones, which trades one denial of service for another. Not
done.

## SEC-3: a replayed refresh token is not detected (Low)

Refresh rotated the token but gave the new pair a new family and forgot the
used token. If a refresh token leaks and the thief refreshes first, the
rightful client's next refresh fails with `invalid_grant` and the thief keeps a
working login for 30 days. Refresh token reuse detection (OAuth 2.0 Security
BCP, RFC 9700 section 4.14.2) revokes the login in that case.

Fix: rotation keeps the family, and the used token's hash, client, subject and
family stay in `used_refresh` until the token would have expired. Presenting
it again by the same client revokes the whole family and audits
`refresh refused`. A retry is the exception, as RFC 9700 allows: within 60
seconds of the refresh, and while the token it returned is unused, the old
token gets `invalid_grant` and nothing is revoked, so a client that resends
after a lost reply keeps its login. The cost: if a thief refreshes first and
the rightful client's replay comes within that window, before the thief uses
the new token, nothing is revoked. `/revoke` with a rotated
token also revokes the family. Tests: `test_sec3_*`.

## SEC-4: any allowed caller can run any repository the server can clone (Medium; Low with the documented setup)

`run_job` clones `source_repo` on the server with the server user's git
credentials. Any allowed caller can name any repository those credentials can
read and run `cat` on it, so with more than one allowed GitHub account, each
one can read every private repository the server can. The REPO pattern also
accepts any https host and any `git@host:` path, so the server will fetch from
hosts on its own network. docs/mcp.md already says to give the server user a
read-only token limited to the repos it needs, which bounds this.

Fix: `allowed_source_repos`, an optional list of glob patterns matched
case-insensitively against `source_repo` as written; a repo outside it is
refused before any clone. Unset keeps today's behavior, and the server warns at
startup when more than one GitHub user is allowed and no list is set. Tests:
`mcp/tests/test_source_repos.py`.

Default chosen: unset means any repository, so the owner's current setup keeps
working.

## SEC-5: jobs and spend follow the GitHub login, not the ID (Low, not fixed)

Owner labels and the spend ledger are keyed by the login at login time
(docs/mcp.md says so). With two allowed accounts, if one renames and the other
takes the freed login, the second inherits the first's jobs (status, logs,
outputs, cancel) and spend history. Fixing it changes every owner label, so it
is the owner's call: key labels by `github_id` when there is one, with an
`[owner_labels]` entry per ID to keep existing labels. Test:
`test_sec5_*`, marked `xfail(strict=True)` until then.

## SEC-6: output downloads have no size limit (Low, not fixed)

`download` in `src/run.rs` streams the remote `tar` into a temporary file and
`run_files::unpack` writes every entry, with no limit on either. A job (or the
host running it) that writes a very large output folder fills the disk of the
machine that collects it, which for the MCP server is the server's machine.
Unpacking is otherwise careful: only regular files, directories and symlinks
that stay inside the outputs are written. Suggested fix: a `--max-download`
like `--max-upload`, checked while streaming, with the MCP server passing a
limit from its config. No test, since the change needs a choice of default.

## KIT-1: a sweep deletes a kit another request is still sending (Medium)

`job_kit` runs `kits.sweep` on every request, and `sweep` deletes every
`*.tgz.taken` file. `claim` renames a kit to `.tgz.taken` and returns its path;
`FileResponse` opens it only when the response starts. Any request that
arrives in between (another instance booting at the same time, or anyone on
the internet asking for `/job-kit/x`) deletes the file, the response fails and
that instance's job fails with "the job kit download failed". Fix in the
follow-up PR based on `boot-start-jobs`: `claim` opens the kit and unlinks it
at once, the response streams the open file, and `sweep` removes only
`.tgz.taken` files left by a crash, after a minute.

## KIT-2: HEAD and Range requests use up a single-use kit (Low)

Starlette answers HEAD for every GET route, and `FileResponse` honors `Range`.
Either claims the kit and deletes it without sending it whole. Only someone
holding the token can do it, but a link checker or proxy in the path would.
Fix: the route refuses HEAD before claiming, and the streamed response ignores
`Range`.

## KIT-3: a kit without a record is never removed (Low)

`Kit::publish` writes `<sha>.tgz`, then `<sha>.json`. If the CLI dies between
the two, `sweep` never removes the `.tgz` (it acts on records), so a copy of
private code stays in the kit directory. Fix: `sweep` removes a `.tgz` with no
record, and a stale `.json.tmp`, after an hour.

## KIT-4: `curl --retry` cannot recover a broken transfer (Info, not fixed)

The starter downloads with `--retry 5`, but the first request claims the kit,
so a retry after a broken transfer gets 404 and the job fails. This is the cost
of single use; the SHA-256 check means a partial kit never runs. Noted, not
changed.

## Checked and found sound

- Token storage: hashes only, `0600` files, expiry and allowlist rechecked on every call; revocation checks the client.
- PKCE and redirect checks come from the SDK; registration refuses unlisted redirects and the identity-assertion grant.
- The gpu child gets an argument list, never a shell, without the OAuth secrets or `GPU_OWNER`.
- Output listing and reading stay inside the results folder; symlinks are skipped, and the CLI never writes hard links or special files from a results archive.
- Inline files cannot reach `gpu-runs/` or `.git` and cannot escape the launch folder; gpu reads no config from its working directory.
- The VM boot script checks uv's SHA-256; SSH to instances uses a per-instance `known_hosts` with `accept-new`.
- The kit's name is the SHA-256 of 256 random bits plus the job, checked again on the instance; kits are written `0600` in a `0700` directory.
