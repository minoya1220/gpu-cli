# Implicit state machines and invariants

This report covers the Rust CLI (`src/`) and the MCP server (`mcp/`). It has
two parts. The first part finds state that lives across flags, optional
fields, files, status strings or call order instead of one type. The second
part lists rules the code relies on without checking them. It tries to prove
each rule or to find a counterexample.

The first round (PR 36) fixed no code. It left the tests that showed a
broken rule in the tree, marked `#[ignore]` (Rust), `xfail(strict=True)`
(Python) or `#[kani::should_panic]` (Kani) so CI stayed green.

The second round fixed every finding marked **Fixed** below, one commit per
part, and named in each section. Every test that was ignored or xfail, and
the `should_panic` harness, now runs as a normal passing test, and a Kani
proof covers the new per-field `merge`. INV-E, INV-SEC, INV-SUM and the
launch typestate are left as they were, to do when that code next changes.

The third round (automatic retries before the job starts) made the launch
typestate explicit; see [Launch lifecycle](#launch-lifecycle-srcrunstagers-srcrunrs-srcvastrunrs).

The fourth round checked the launch, retry and expiry state machines and the
job record with Kani and model-based property tests. It found that a job
could be billed past its deadline in two ways and that `gpu job ls` never
looked at a lingering instance again; one commit fixes each, with a test
([INV-B](#inv-b-billed-time-never-passes-the-deadline),
[INV-LS](#inv-ls-gpu-job-ls-notices-a-lingering-instance-is-gone)). The new
proofs and properties are listed under
[Fourth round](#fourth-round-launch-retry-record-and-expiry).

Where a section describes the code before its fix, its line numbers are as
of PR 36.

## Contents

1. [Findings ranked by consequence](#findings-ranked-by-consequence)
2. [Invariant tally](#invariant-tally)
3. [State machines](#state-machines)
4. [Invariants, one by one](#invariants-one-by-one)
5. [Fourth round: launch, retry, record and expiry](#fourth-round-launch-retry-record-and-expiry)
6. [Other observations](#other-observations)
7. [One coherent implementation PR](#one-coherent-implementation-pr)
8. [How to run everything](#how-to-run-everything)

## Findings ranked by consequence

Ranked by what goes wrong for the person paying: money spent and instances
left running first, then lost results and wrong refusals, then stuck or
misleading state, then the rest.

| # | Finding | Consequence | Status |
|---|---------|-------------|--------|
| 1 | [INV-2](#inv-2-collected-outputs-never-leave-a-billing-instance) `gpu job outputs` downloads, fails to destroy, saves `collected`. Every later `outputs` returns success and `job ls` stops looking. | The instance bills until its deadline and nothing says so after the first error. | Fixed in `67d1d0e` |
| 2 | [INV-C](#inv-c-a-cancelled-job-has-no-billing-instance) `gpu job cancel` saves `cancelled` even when the destroy fails. The MCP server counts `cancelled` as ended. | Same: billing until the deadline while every view says the job ended. | Fixed in `67d1d0e` |
| 3 | [INV-O1](#inv-o1-a-launched-offer-meets-every-requested-constraint) Offers are checked locally for price only. GPU name, count, GPU RAM, reliability and disk are trusted to Vast's server-side filter, on both the cheapest-pick and `--offer` paths. | Money spent on a card that does not meet the request, whenever Vast's answer is wider than the query. | Fixed in `cddbe81` |
| 4 | [INV-M4](#inv-m4-an-mcp-caller-can-ask-for-a-gpu-ram-minimum) The MCP `run_job` tool has no GPU RAM parameter. For a model sold in 8 GB and 16 GB variants, `--yes` picks the cheaper 8 GB card. | Wrong hardware. This is the most likely cause of the reported 8 GB launch if it went through the MCP server; I could not confirm which path the rental agent used. | Fixed in `a019ba2` |
| 5 | [INV-M2](#inv-m2-the-mcp-daily-cap-is-a-real-number) A config value `daily_spend_per_caller = nan` passes validation and disables the cap. | No daily spend limit, with no warning. Needs a config mistake. | Fixed in `a019ba2` |
| 6 | [INV-M3](#inv-m3-an-ended-mcp-launch-holds-at-most-what-it-could-have-cost) An MCP launch that created an instance and then failed keeps its worst-case reservation (price cap × lifetime) for 24 hours. | Wrong refusals: later launches are refused against money never spent. | Fixed in `a019ba2` |
| 7 | [Rust ledger estimates](#inv-l1-and-inv-l2-the-rust-spend-ledger) The CLI reserves rate × time to deadline and only `gpu down` replaces it with the bill. `gpu run`, `gpu job` and early destroys keep the full estimate for 24 hours. When `gpu down` does settle, the bill can push the total over the cap (INV-L2). | Wrong refusals (estimate kept) on one side; a total over `max_daily_spend` on the other, which then refuses launches, so no extra money is spent. | Fixed in `d7179a7` |
| 8 | [INV-1](#inv-1-a-destroyed-job-never-reads-running) Two commands working from the same old copy of a job record can save `destroyed` together with `running`. `refresh` never looks at a destroyed record again. | The job reads `running` forever. MCP callers poll a job that will never end; `job outputs` says "Job … is running: its instance is gone". The instance is gone, so no money. | Fixed in `67d1d0e` |
| 9 | [Expiry before boot](#inv-e-every-rented-instance-has-an-armed-expiry-or-is-destroyed) From the create request until the container's onstart script runs, only the CLI process stands between an instance and an unbounded rental. | If the CLI dies while Vast is still pulling the image, nothing arms or enforces the deadline until the container starts. | Not well defined (gap argued from code) |
| 10 | [INV-S1](#inv-s1-a-secret-assignment-is-always-redacted) `redact_text` leaves the credential after `Authorization: Basic`, and the rest of a quoted value with a space in it. | A secret in an error message or echoed Vast output can reach the terminal or the JSON envelope. | Fixed in `aa1195d` |
| 11 | [INV-M5](#inv-m5-an-oauth-client-mid-login-is-never-pruned) When the OAuth client store is full, a new registration evicts the oldest client without tokens, including one in the middle of its login. | Open registration lets anyone make a real user's login fail. | Fixed in `a019ba2` |
| 12 | [INV-B](#inv-b-billed-time-never-passes-the-deadline) A destroy that is retried after the deadline (a destroy owed) recorded the instance gone at the retry's time, so the settled spend counted time past the deadline. `status` and `ls` also counted a live record's time up to now. | The ledger's billed figure and `status` show spend past the deadline. The daily cap was not affected: a settle already counts at most the reservation, which ends at the deadline. The cap assumes the instance's own expiry destroyed it on time; a stopped instance, or one whose expiry failed, can bill longer than these figures show. | Fixed in `5ec9dbd`, `f4cd46d` |
| 13 | [INV-LS](#inv-ls-gpu-job-ls-notices-a-lingering-instance-is-gone) After `gpu job outputs --linger`, `gpu job ls` skips the record for good, so it never records the instance gone and never settles its spend. | The job's reservation is held for 24 hours and the record never reads ended. | Fixed in `29f5154` |
| 14 | [INV-9](#inv-9-elapsed-time-never-overflows) `Record::elapsed` subtracts without overflow checks; `apply` does the same with `expires_at - 60`. | A hand-edited or damaged record with extreme times panics `status` in debug builds and wraps in release. | Fixed in `67d1d0e` |

What the rental agent reported, checked against the code:

- **8 GB card when 16 GB was wanted.** The CLI puts `--min-gpu-ram` into the
  Vast query and does not check it again (finding 3). If the launch went
  through the MCP server, the minimum could not be passed at all (finding 4),
  and `gpu job start --yes` picks the cheapest matching offer, which for an
  RTX 5060 Ti or RTX 4060 Ti is the 8 GB variant. `src/tests/gpu_ram.rs`
  already shows that without `--min-gpu-ram` the 8 GB offer is chosen. I could
  not see the agent's command, so I can't say which of the two happened.
- **Offers refused after they dropped off the list.** This is how
  `named_offer` (`src/vast/offers.rs:185`) is meant to work, with two narrow
  ways to refuse an offer that is still for sale. Vast shows one offer per
  machine per search and varies which, so a listed ID is often missing from
  the next search. The code then searches the offer's machine, but only if
  the machine record (`vast_offer_machines.json`, `src/vast/offers.rs:408-471`)
  holds it. That record lives in the gpu cache directory of whoever ran the
  listing and expires after 6 hours. A listing made under another state
  directory (another user, another `HOME`, or the MCP server's environment),
  or more than 6 hours earlier, has no machine to fall back to, and the launch
  is refused with "no recent gpu offers listing names it". If the machine
  search finds no offer that meets the same flags, the refusal is "its
  machine has no offer matching these flags". Neither is a bug in the code's
  own terms; the first is a wrong refusal when the listing came from
  elsewhere.

## Invariant tally

| Result | Count | Invariants |
|--------|-------|------------|
| Proved | 4 | INV-ID (Kani), INV-G (Kani), INV-DC (from the code), INV-ENV (from the code) |
| Held under random cases | 10 | INV-J1 (500), INV-J2 (500), INV-L1 (500), INV-P1 (1,000), INV-S1 one-token (2,000), INV-S2 (2,000), INV-M1 (1,000), INV-M6 read (1,000), INV-M6 inline (2,000), INV-M7 (64 gpu, 40 server) |
| Proved in the fourth round | 5 | INV-T (Kani), INV-R (Kani), INV-F (Kani), INV-LB (Kani), INV-B after its fix (Kani) |
| Held under random cases, fourth round | 5 | INV-J3 (256), INV-J4 (2,000), INV-X1 (32 × 150 replies), INV-X2 (64), INV-X3 (64) |
| Fixed in the fourth round | 2 | INV-B (`5ec9dbd`, `f4cd46d`); INV-LS (`29f5154`) |
| Fixed in the second round | 11 | INV-1, INV-2, INV-C, INV-9 (`67d1d0e`); INV-L2 (`d7179a7`); INV-O1 (`cddbe81`); INV-S1 (`aa1195d`); INV-M2, INV-M3, INV-M4, INV-M5 (`a019ba2`) |
| Broken | 0 | |
| Not well defined | 3 | INV-E (expiry), INV-SEC (printed output), INV-SUM (ledger total) |

Before the second round, the ten now fixed apart from INV-M4 were broken and
INV-M4 was not well defined. INV-1 and INV-9 are now proved by Kani
(`every_record_is_settled`, `merge_is_monotonic`, `elapsed_never_overflows`
in `src/job/proofs.rs`).

The case counts are what the committed tests run on every `cargo test` and
`pytest`. I also ran the Rust properties once at ten times those counts
(5,000 to 20,000 cases each) with no failure.

## State machines

Each section lists the states and transitions the code implements, any
reachable illegal or stuck state, and a recommendation.

### Job record (`src/job.rs`)

**Fixed in `67d1d0e`:** the record is now typed as recommended below
(`src/job/record.rs`). The rest of this section describes the record before
the fix.

The record keeps a state string and five more fields that carry state of
their own:

| Field | Where | Values |
|-------|-------|--------|
| `state` | `src/job.rs:49-55`, a `String` | `booting`, `running`, `succeeded`, `failed`, `cancelled`, `expired`, `lost` |
| `exit_code`, `timed_out` | `src/job.rs:58-84` | `None`, or the supervisor's exit |
| `ended_at` | same | `None`, or when billing stopped |
| `collected` | same | outputs downloaded |
| `destroyed` | same | instance known gone; `done()` is just this flag (`src/job.rs:244`) |

Transitions, all in `apply` (`src/job.rs:530`) unless noted:

| Observation or command | Effect |
|------------------------|--------|
| supervisor phase `setup` / job running, no exit | `state` = `booting` / `running` unless `cancelled`, even if the record already has an exit (see below) |
| supervisor exit `n` | `exit_code` = `n`; `state` = `succeeded` or `failed` unless `cancelled` |
| supervisor `lost` | `state` = `lost` unless the job has an exit |
| instance `stopped` or `exited` | `state` = `lost` unless finished or `cancelled`; still bills |
| instance gone | `destroyed`; `ended_at` set once; `state` = `expired` (within 60 s of the deadline) or `lost`, unless `collected` or `cancelled` |
| `gpu job outputs` (`src/job.rs:833`) | after a download, `collected`; with linger 0, destroy, and on success `destroyed` and `ended_at` |
| `gpu job cancel` (`src/job.rs:993`) | `state` = `cancelled` unless finished; destroy; on success `destroyed` and `ended_at`; saved either way |
| `save` (`src/job.rs:310`) | `merge` (`src/job.rs:220`) with the stored copy: keeps stored `collected` (and its state), `cancelled`, `destroyed`, exit code and the earlier `ended_at` |

`refresh` (`src/job.rs:577`) stops at a destroyed record. `gpu job ls`
(`src/job.rs:1042`) refreshes only records that are neither destroyed nor
collected.

Reachable illegal or stuck states:

- **`destroyed` with `running` or `booting` (INV-1).** `merge` ORs in the
  stored `destroyed` flag but keeps the caller's state. Path: command A loads
  the record and sees the job running; command B loads the same old record,
  finds the instance gone and saves `expired, destroyed`; A then saves. The
  file now says `running, destroyed`, and no later refresh ever runs `apply`
  on it. Kani finds this in `merging_a_stale_copy_keeps_destroyed_records_settled`
  and `a_destroyed_job_never_reads_running_after_two_saves` reproduces it.
- **`collected` without `destroyed`, linger 0 (INV-2).** Stuck: every way out
  checks `collected` first.
- **`cancelled` without `destroyed` (INV-C).** Reads as ended everywhere but
  bills.
- **An exit followed by "running".** `apply` lets an observation without an
  exit overwrite `succeeded` or `failed` with `running`
  (`src/job.rs:544-550`). The supervisor's status file keeps the exit once
  written, so this needs the supervisor to step back; the code relies on that
  without checking it. The property test `one_process_never_leaves_a_destroyed_job_running`
  had to model it as an assumption before it passed: without the assumption,
  proptest finds `exit 0 → collect → "setup" → gone`, which leaves
  `booting, collected, destroyed`.

Recommendation: **make it explicit.** The flags are three independent
dimensions plus a derived label. Store the dimensions and compute the label:

```rust
enum Job {
    Booting,
    Running,
    Exited { code: i32, timed_out: bool },
    SupervisorLost,
    Cancelled,
}

enum Instance {
    Up,
    /// A destroy was asked for and not confirmed.
    Destroying,
    Gone { at: i64 },
}

enum Outputs {
    Pending,
    Collected,
}

struct Record {
    job: Job,
    instance: Instance,
    outputs: Outputs,
    // ids, paths, rate, created_at, expires_at, linger ...
}

impl Record {
    /// What `status` and `ls` print; never stored.
    fn state(&self) -> &'static str { /* from job, instance, outputs, expires_at */ }

    /// Each field only moves forward: Up < Destroying < Gone,
    /// Booting < Running < {Exited, SupervisorLost, Cancelled},
    /// Pending < Collected. Merging two copies takes the later of each.
    fn merge(&mut self, stored: &Record) { /* per-field max */ }
}
```

With this, "destroyed and running" cannot be printed, because the label
comes from `Instance::Gone`. `Destroying` is the missing state behind INV-2
and INV-C: `outputs`, `cancel`, `ls` and the MCP server can all see that a
destroy is owed and retry it. Each field being monotonic is what makes
`merge` safe, and it is small enough for a Kani proof over all pairs.

### Launch lifecycle (`src/run/stage.rs`, `src/run.rs`, `src/vast/run.rs`)

**Made explicit in the third round.** Before it, the launch state was spread
over the JSON `created` result, a `created_id: Option<String>` and a
`launched: bool` on `Session`, an `Option<Reservation>` and call order. It is
now one type, `Stage` (`src/run/stage.rs`), held by `Session`:

| Stage | What is true | Set by |
|-------|--------------|--------|
| `Searching` | Nothing rented, no create request sent | `Session` starts here |
| `Requested` | The create request went out; the answer is not known | `request()`, right before `backend.launch` |
| `Created(id)` | The provider created `id`; the reservation is claimed under it | `created(id)`, first thing in the `created` callback |
| `Booting(id)` | The run owns `id` locally (run ID, results folder) and waits for SSH, then arms expiry | `booting()`, last thing in the callback |
| `Uploading(id)` | `id` answers SSH and its expiry is armed; the files go up | `uploading()`, after `launch` returns |
| `Started(id)` | The start request went out: the user's command may be running | `start()`, immediately before the start request |

Each transition checks its predecessor and refuses anything else, and the
stages after `Created` take the ID from the stage before, so the ID never
changes once known. The JSON `created` field keeps its meaning for the MCP
server (`false` before `Requested`, `null` at `Requested`, `true` from
`Created`).

`Stage::started()` is the one question the retry logic asks: only a
`Started` launch can have run the user's command. `gpu job outputs` resumes a
saved job as `Started`. Anything before `Started` is a launch failure; the
job record's states (`src/job/record.rs`) take over after it.

A launch whose boot and upload used up the job's time (its lifetime minus the
10 minutes kept for results) now fails before `Started` with exit 14 and
"the command was not started". Before, the start request still went out and
the supervisor killed the job at once, which a caller saw as a started job
with exit 17, `timed_out` and an empty log.

Illegal or stuck states: a create reply with no instance ID ends in
`CleanupUnverified` at `Requested`; the reservation is kept and nothing can
destroy the instance, by design, with a message to check `gpu ls`.
Destroyed implies created is [INV-DC](#inv-dc-destroyed-implies-created).
Tested in `src/run/stage.rs` (a property test over any sequence of
transition calls) and `src/run/tests/launch_stages.rs`.

**Retries** (`src/run/retry.rs`, the loop in `run_inner`). A launch is a
sequence of attempts, each with its own `Stage`. An attempt is retried on
another machine only when all of these hold:

- gpu picked the offer (`--yes`, Vast, no `--offer`);
- the attempt ended at `Booting` or `Uploading`, so the start request never
  went out;
- the failure came from the host (SSH never answered, the instance stayed
  loading or vanished, SSH dropped while arming expiry or uploading), not a
  refusal, a provider rejection, a provider API error or Ctrl-C;
- the failed instance's destroy was confirmed, which gives its billed
  seconds.

The next attempt searches again with the same flags, drops every offer on a
machine that already failed in this launch, and is priced against
`max_session_spend` with the earlier attempts' bills added, and against
`max_daily_spend`, whose ledger already holds them. A refused cap ends the
launch with exit 15. Every attempt keeps the original deadline, so attempts
never overlap and the launch never runs past the lifetime it was approved
for. Invariants: every created instance ends destroyed or destroy-owed
(exit 19 stops the retries), and the user's command starts at most once.
Tested in `src/run/tests/retry.rs`.

Every attempt also appends a line to the launch log (`src/launches.rs`,
`launches.jsonl`), and a new launch skips machines with a `host_failed` line
in the last 24 hours. The log is advisory: a failure to read or write it is
reported once and never changes the launch's outcome. Tested in
`src/run/tests/launch_log.rs`.

The log is also the only memory of each machine (`launches::Hosts`), folded
in file order: a `host_failed` line marks the machine bad for 24 hours and
ends its known-good starts in every mode; a start that ended `ok` makes it
known-good in its mode for 7 days; a `forget` line (`gpu launches --forget`)
resets it, so only later lines count. Pruning drops lines by age, so a
`forget` line always outlives the older lines it cancels. A launch that
picks its own offer (`launches::Preference`) applies every filter, the price
cap and the bad-host skip first, then takes the cheapest known-good offer
priced at most `known_good_margin` above the cheapest left, else the
cheapest; an `--offer` is never replaced. The pick is never dearer than the
cheapest offer times one plus the margin (held under 1,000 random cases in
`src/launches.rs`); the launch flows are tested in
`src/run/tests/known_good.rs` and `src/tests/known_good.rs`.

### Expiry (`src/vast/expiry.rs`, `remote/expiry_remote.sh`, `remote/expiry_guard.sh`)

The deadline lives in three places: the record's `expires_at`, the remote
state file (`deadline`, `token`, `pid`, `status`) and the onstart line that
starts the boot guard. `manage_expiry` returns status strings `armed`,
`retrying`, `inactive`, `none`, `cancelled` and `destroy-request-accepted`;
the worker treats the last as terminal. The local record never stores
whether the deadline is armed. After `gpu job outputs` with `--linger`, a
failed `restore_expiry` (`src/job.rs:946-960`) is reported once and not
written down. The instance then keeps the deadline the download set
(`src/run.rs:1110`), which can be hours later than the linger asked for, and
nothing in `status` or `ls` says so.

Recommendation: **make it explicit** at the boundary. Parse the status string
into an enum where it is read, and store the last known state in the record:

```rust
enum Expiry {
    Armed { at: i64 },
    /// Set when arming or restoring failed; `status` and `ls` say so.
    Unknown { wanted: i64 },
    Cancelled,
}
```

### Vast offer resolution (`src/vast/offers.rs`)

**Fixed in `cddbe81`**, without a new type: `offers()` and `named_offer` run
every offer through `failed_filters` before it can be picked. The rest of
this section describes the code before the fix.

States of one `--offer` request: listed in a fresh search → picked; missing
→ machine known from `vast_offer_machines.json` → same offer on the machine,
or a substitute offer on the machine, or a refusal; machine unknown →
refusal. The machine record is a file keyed by offer ID with a 6-hour TTL and
a cap of 20,000 entries.

The illegal state is an offer that reaches `launch` without meeting the
flags (INV-O1). `failed_filters` (`src/vast/offers.rs:312`) already checks
every flag locally, but it runs only on refusal paths.

Recommendation: **make it explicit with a checked type.** Only a value that
passed `failed_filters` can be launched:

```rust
/// An offer that meets every flag of the search that found it.
pub struct Checked(Dict);

impl OfferSearch {
    fn check(&self, offer: Dict, mode: &str, gpu: Option<&str>) -> Result<Checked, Vec<Failed>> {
        let failed = self.failed_filters(&offer, mode, gpu)?;
        if failed.is_empty() { Ok(Checked(offer)) } else { Err(failed) }
    }
}
```

`offers()` then drops offers that fail (and says how many), and the launch
functions take `Checked`.

### Spend ledgers (`src/spend.rs`, `mcp/src/gpu_mcp/ledger.py`)

**Fixed in `d7179a7` (Rust) and `a019ba2` (Python):** Rust entries carry a kind
(`reserved`, `launched`, `billed`) and every destroy settles; the MCP ledger
settles a created-then-failed launch. The rest of this section describes the
code before the fix.

Rust: an entry's state is in its key and in what its `usd` means. A key
`pending:<time>:<n>` is a reservation; `vast:<id>` is a claimed launch holding
its estimate, or, after `gpu down`, the billed amount. Nothing records which.

Python: an entry `{id, at, usd}` is a reservation; once settled it also has
`job_id` and `usd` becomes rate × lifetime. `settle(key, None)` removes it.
Whether to give a reservation back is decided from the envelope's `created`
field (`mcp/src/gpu_mcp/tools.py:328`).

Stuck states: Rust claimed entries that are never settled (every launch not
ended by `gpu down`), and Python entries left at the worst case after a
created-then-failed launch (INV-M3). Both resolve only by ageing out after 24
hours.

Recommendation: **make it explicit** with a kind on each entry, in both
ledgers:

```rust
enum Entry {
    Reserved { key: String, at: i64, estimate: f64 },
    Launched { key: String, at: i64, estimate: f64 },
    Billed { key: String, at: i64, usd: f64 },
}
```

and settle a launch from every place that destroys it (`settle` in
`src/run.rs`, `gpu job outputs`, `gpu job cancel`, `destroy_created`), at
rate × billed time when Vast's bill is not available.

### OAuth clients and tokens (`mcp/src/gpu_mcp/auth.py`)

**Fixed in `a019ba2`** as recommended: a client with a pending login or an
unexchanged code is live. The rest of this section describes the code before
the fix.

A client is registered, then in a login (pending GitHub state and an
authorization code, held in memory), then holds access and refresh tokens,
then idle once they expire. Only the last two are visible to
`_prune_clients` (`mcp/src/gpu_mcp/auth.py:119`), which treats every client
without a live token as idle. That makes "in a login" indistinguishable from
"abandoned" (INV-M5).

Recommendation: **eliminate** the gap rather than add a state: treat a client
as live while it has a pending login or an unexchanged code, which the
provider already holds in memory, or give a client a `pending_until` set at
`authorize` time.

## Invariants, one by one

### INV-2: collected outputs never leave a billing instance

**Fixed in `67d1d0e`.** A failed destroy saves the instance as `Destroying` and
the record reads `destroying`. `gpu job outputs`, `gpu job cancel` and `gpu
job ls` retry the destroy, and the error says the instance may still bill
and what will retry it. `collected_outputs_never_leave_a_billing_instance_unnoticed`
now passes: it fails the destroy, checks that `outputs` and `ls` retry it,
then lets it succeed.

Before the fix: **broken.** `gpu job outputs` sets `collected = true` after the download
(`src/job.rs:934`). With linger 0 it then destroys the instance
(`src/job.rs:939`); if that fails, `destroyed` stays false and the record is
saved anyway (`src/job.rs:963`). The command returns the error once. After
that:

- a second `gpu job outputs` returns success at once, because "collecting
  twice is harmless" (`src/job.rs:835-848`), without retrying the destroy;
- `gpu job ls` skips collected records (`src/job.rs:1042`);
- the MCP server treats `outputs_collected: true` as ended
  (`mcp/src/gpu_mcp/tools.py:540`).

Counterexample, `collected_outputs_never_leave_a_billing_instance_unnoticed`
in `src/job/tests/invariants.rs`: save a record with `succeeded`,
`collected`, not destroyed, linger 0; run `outputs` and `ls` with a runner
that fails every command. Observed: `outputs` returns `Ok`, and neither
command runs anything.

Only `gpu job cancel` still destroys such a record, and nothing points the
user to it. The instance bills until its armed deadline.

### INV-C: a cancelled job has no billing instance

**Fixed in `67d1d0e`.** The label comes from the instance first: a cancel whose
destroy failed reads `destroying`, not `cancelled`, until a retry destroys
it. `a_cancelled_job_has_no_billing_instance` now passes.

Before the fix: **broken.** `gpu job cancel` sets `cancelled` before the destroy and saves it
whether or not the destroy worked (`src/job.rs:1003-1016`; the comment says
this keeps a retry safe). After a failed destroy, `gpu job outputs` refuses
the job as cancelled, and the MCP server lists it as ended.

Counterexample, `a_cancelled_job_has_no_billing_instance`: a running record,
a runner that fails every command, `cancel`. Observed: `cancel` returns an
error, and the saved record is `cancelled` with `destroyed: false`.

A retry of `gpu job cancel` does destroy it, since the record is not done.
The fault is that the state label hides the bill; `Instance::Destroying` in
the sketch above fixes both this and INV-2.

### INV-O1: a launched offer meets every requested constraint

**Fixed in `cddbe81`.** Every offer Vast returns goes through `failed_filters`
(GPU name and count, GPU RAM, reliability, disk, VM support, verification)
on both paths. The cheapest pick skips offers that fail; when none passes, a
non-interactive launch is refused with what the cheapest one fails and what
to do next. A listed `--offer` that fails is refused by name. The two tests
below now pass, with two more for the refusal messages.

Before the fix: **broken, conditional on Vast.** `OfferSearch::offers`
(`src/vast/offers.rs:130`) rechecks price (`src/vast/offers.rs:150`) and the
`deverified` flag, nothing else. `named_offer` and `pick`
(`src/vast/offers.rs:185-237`) check the offer ID and price. GPU name, GPU
count, GPU RAM, reliability, disk, verification and VM support are all left
to Vast's server-side query.

Counterexamples in `src/tests/invariants.rs`, with a fake Vast API that
answers every search with an 8 GB offer (ID 8, $0.05/hr) and a 16 GB offer
(ID 16, $0.09/hr), as a stale cache, a changed query syntax or a Vast bug
would:

- `gpu up --no-repo --mode container --gpu "RTX 5060 Ti" --expire 2h --dry-run --min-gpu-ram 15 --yes`
  launches offer 8 (`the_cheapest_pick_meets_min_gpu_ram_even_if_vast_does_not_filter`).
- the same with `--offer 8` instead of `--yes` exits 0 and launches offer 8
  (`a_named_offer_meets_min_gpu_ram_even_if_vast_does_not_filter`).

With a fake that filters as Vast does, `src/tests/gpu_ram.rs` shows both
paths behave. The invariant holds exactly as far as Vast's filter does.

### INV-M4: an MCP caller can ask for a GPU RAM minimum

**Fixed in `a019ba2`.** `run_job` and `search_offers` take `min_gpu_ram` (GB per
GPU) and pass it as `--min-gpu-ram`; anything but a finite positive number
up to 1024 is refused. `test_run_job_passes_a_gpu_ram_minimum` passes.

Before the fix: **not well defined:** the MCP tool has no way to state the constraint, so a
launch cannot violate it. `run_job` (`mcp/src/gpu_mcp/tools.py:220`) passes
`--gpu`, `--num-gpus`, `--max-price`, `--expire`, `--disk` and source flags,
and runs `gpu job start --yes`, which picks the cheapest match. For a model
sold with two memory sizes the caller gets the smaller one.
`test_run_job_passes_a_gpu_ram_minimum` (xfail) records the gap: the call
fails with an unexpected keyword argument.

### INV-M2: the MCP daily cap is a real number

**Fixed in `a019ba2`.** `_number` refuses a non-finite value, and
`Ledger.reserve` refuses a cap or estimate that is not a finite number.
`test_a_nan_cap_lets_any_reservation_through` became
`test_a_cap_or_estimate_that_is_not_a_number_refuses_the_reservation`.

Before the fix: **broken.** `_number` (`mcp/src/gpu_mcp/config.py:118`) rejects
`value <= 0`, and `nan <= 0` is false, so `daily_spend_per_caller = nan` (valid
TOML) loads. `Ledger.reserve` then compares `used + usd > nan + 1e-9`, which
is always false (`mcp/src/gpu_mcp/ledger.py:64`). `inf` also loads; whether
that should mean "no cap" is a choice the code does not make on purpose.
The per-job cap, now `max_job_spend`, goes through the same check.

Counterexample: `test_a_daily_cap_that_is_not_a_number_is_refused` (xfail:
config loads), and `test_a_nan_cap_lets_any_reservation_through` (passes:
three reservations of $1,000,000 each go through).

The Rust caps do not have this hole: `cap_setting` in `src/guardrails.rs`
requires a finite positive number.

### INV-M3: an ended MCP launch holds at most what it could have cost

**Fixed in `a019ba2`.** A failed launch whose envelope has `created: true` and a
`price_per_hour` settles at that price times the lifetime.

Before the fix: **broken.** `run_job` reserves `price × seconds / 3600` with the price cap
(`mcp/src/gpu_mcp/tools.py:259`). `_launch` (`mcp/src/gpu_mcp/tools.py:318`)
gives it back only when gpu's envelope shows `created: false`, and settles it
to the rented rate only on success. A launch that created an instance and
then failed (setup error, readiness timeout after create, upload failure)
keeps the worst case, although gpu destroyed the instance and its envelope
carries `price_per_hour`.

Counterexample, `test_a_failed_launch_that_created_an_instance_holds_its_rented_price`
(xfail): cap $1.00/hr, `expire` 2h, fake gpu fails with `created: true` and
`price_per_hour: 0.5`. Observed: $2.00 held for 24 hours. At most $1.00
could have been spent. With the test config's $5 daily cap, two such
failures refuse the third launch.

The case with no envelope at all (the gpu process died) correctly keeps the
reservation; `test_launch_that_dies_without_an_envelope_keeps_its_reservation`
covers it.

### INV-L1 and INV-L2: the Rust spend ledger

**Fixed in `d7179a7`.** A settled entry is `billed`: it keeps the estimate
`reserve` approved beside the bill and counts the smaller, so settling never
raises the total (INV-L2; `the_total_never_exceeds_the_cap_after_settling`
passes). `gpu run`, `gpu job outputs`, `gpu job cancel` and a refresh that
finds a job's instance gone now settle at the rented rate times the time it
billed; `gpu down` keeps Vast's bill.

Before the fix:

- **INV-L1, held under 500 cases** (5,000 in a one-off run): any sequence of
  `reserve`, `claim_best_effort` and `release_best_effort` keeps the 24-hour
  total at or under the cap, a refused reserve writes nothing and exits 15,
  claiming never changes the total and releasing never raises it
  (`reserve_claim_and_release_keep_the_total_under_the_cap`,
  `src/spend/tests/invariants.rs`). This rests on `reserve` checking
  `spent + estimate > cap` and writing in one locked update
  (`src/spend.rs:135-170`).
- **INV-L2, broken:** `settle` (`src/spend.rs:219`) replaces an estimate with
  the bill without looking at the cap. Counterexample,
  `the_total_never_exceeds_the_cap_after_settling`: cap $1.00, reserve
  $0.90, claim, settle at $1.20. Observed: total $1.20. Vast bills storage and
  bandwidth on top of the hourly rate, so a bill above the estimate is
  possible. The next reserve is refused, so this costs refusals, not money.
- Only `gpu down` settles (`src/vast/instance.rs:310`). `gpu run`, `gpu job`
  and `destroy_created` (`src/vast/instance.rs:227`) leave the estimate,
  which is the full rate × time to deadline (`src/guardrails.rs:140-145`). A
  2-hour `gpu run` that finishes in 5 minutes counts as 2 hours for a day.

### INV-1: a destroyed job never reads running

**Fixed in `67d1d0e`.** The state label is derived and never stored, and a gone
or going instance is never labelled booting or running. Each field merges to
the later of two copies. Kani proves both for every record and pair
(`every_record_is_settled`, `merge_is_monotonic`), replacing the
`should_panic` harness, and `a_destroyed_job_never_reads_running_after_two_saves`
passes.

Before the fix: **broken.** See the job record state machine. Two pieces of evidence:

- Kani: `merging_a_stale_copy_keeps_destroyed_records_settled`
  (`src/job/proofs.rs`) assumes both copies are settled (destroyed implies
  not booting or running), merges, and reaches a failed assertion. It is
  marked `should_panic`.
- Test: `a_destroyed_job_never_reads_running_after_two_saves`
  (`src/job/tests/invariants.rs`). A record is saved; copy A applies "job
  running" at t=8100; copy B applies "instance gone" at t=8200 (deadline 8200)
  and saves `expired, destroyed`; A saves. Observed: the file holds
  `running, destroyed`, and `gpu job status` prints it without running any
  command.

In one process it holds: `one_process_never_leaves_a_destroyed_job_running`
(INV-J1, 500 cases, 5,000 one-off) runs random sequences of observations and
`outputs` collections through `save`, and checks that a destroyed record is
never booting or running and that `destroyed`, `collected` and the exit code
are never lost. It assumes the supervisor does not report a job as running
after reporting its exit or being lost.

INV-J2, `merging_never_forgets_what_either_copy_recorded` (500, 5,000
one-off): after `merge`, `destroyed`, `collected`, the exit code and
`cancelled` are each set when either copy had them. This is the property
`merge` was written for, and it holds; it is the state label it does not
merge.

### INV-G: observing a gone instance settles the record

**Proved (Kani).** `a_gone_instance_always_settles_the_record`: for every
state, exit code, flags and time (bounded away from `i64::MIN`), with outputs
not collected, `apply(Seen::Gone)` sets `destroyed` and leaves a state other
than booting or running.

### INV-ID: a valid job ID is one file name

**Proved (Kani)** for IDs up to 8 bytes: `valid_ids_stay_one_file_name`. Any
string `valid_id` (`src/job.rs:110`) accepts is non-empty and has no `/`, `.`
or NUL, so `record_path` cannot leave the state directory. The function
checks each character independently, so the 8-byte bound covers every
pattern that matters; a longer proof only costs time.

### INV-9: elapsed time never overflows

**Fixed in `67d1d0e`.** `elapsed` and the expiry check in `apply` use saturating
arithmetic; `elapsed_never_overflows` verifies without `should_panic`.

Before the fix: **broken, low.** `Record::elapsed` (`src/job.rs:253`) computes
`ended_at.unwrap_or(now) - created_at`. `Record::from_value` accepts any
integer, so a damaged or hand-edited record with `created_at` near
`i64::MIN` overflows: Kani's `elapsed_never_overflows` finds "attempt to
subtract with overflow" (`should_panic`). `apply`'s `expires_at - 60` has the
same shape. Debug builds panic, release builds wrap and print a wrong
duration or state. A real record cannot get there.

### INV-DC: destroyed implies created

**Proved from the code.** The only Vast destroys during a launch are in
`settle` (`src/run.rs:953`) and `destroy_created`, and both take
`session.created_id`. That is set only in the `created` callback
(`src/run.rs:843`), which `VastBackend::launch` calls after it has the
instance ID and has set `created: true` (`src/vast/run.rs:110-122`).
`gpu job outputs` and `gpu job cancel` destroy the instance of a saved
record, and records are saved only after a launch (`save_started`,
`src/job.rs:394`).

### INV-ENV: JSON envelopes agree about `ok` and `error`

**Proved from the code.** `envelope` (`src/output.rs:23-39`) sets
`ok = outcome.is_ok()` and inserts `error` only for `Err`, so `ok` is false
exactly when `error` is present, and the error message passes through
`redact_text`. The process exit status agrees: `main_with` returns
`error.exit_code()` (`src/lib.rs:113`), which is non-zero for every error
built from a non-zero remote exit (`src/remote.rs:130-134`,
`src/modal/transport.rs:74-78`, `src/run.rs:1284-1288`). The MCP side
requires both, `code == 0 and envelope.ok` (`mcp/src/gpu_mcp/gpu.py`).

### INV-P1: output paths never escape the work folder

**Held under 1,000 random archives** (10,000 one-off).
`unpacking_never_writes_or_links_outside_the_outputs`
(`src/run_files/tests/invariants.rs`) writes tar archives byte for byte from
files, directories and symlinks with names that include `.`, `..` and paths
outside `outputs/`, and link targets such as `..`, `../..`, `a/../..`,
absolute paths and `../outside`. After `unpack` (`src/run_files.rs:346`),
whether it succeeds or refuses, nothing new exists outside `outputs/` and
every link under the destination that resolves, resolves inside it. About
half the archives unpack fully and about a quarter keep at least one link,
so the link checks in `link_inside` and `resolve`
(`src/run_files.rs:384-426`) are exercised. Dangling links are not followed
by the check; the code rejects them lexically.

### INV-M6: the MCP server serves only files inside the job's results

**Held.** `test_read_output_never_serves_a_file_outside_the_results` (1,000
examples) asks `_read_output` (`mcp/src/gpu_mcp/tools.py:457`) for random
paths built from file names, `..`, `.`, a symlink to an outside file and a
symlink to an outside directory, absolute or not. Every answer is a refusal
or a file inside the results. `test_listing_never_shows_a_file_outside_the_results`
checks the listing with the same tree. `test_inline_files_land_inside_the_launch_folder`
(2,000 examples) gives `_inline_files` (`mcp/src/gpu_mcp/tools.py:576`) random
paths over `a b . / \ NUL - _`; every accepted path stays inside the launch
folder and outside `gpu-runs/` and `.git/`.

### INV-M1: the MCP ledger never passes the daily cap

**Held under 1,000 examples.** `test_ledger_never_passes_the_cap`: random
reserve, release and settle sequences. After each step the 24-hour total is
at most the cap (plus the code's own 1e-9 slack), and a refused reserve
changes nothing. It assumes a launch settles at or below its reservation,
which holds because gpu keeps the rented price at or under `--max-price`
(`src/vast/offers.rs:150`, `src/vast/offers.rs:226`).

### INV-M7: one MCP launch's attempts bill at most its reservation

**Held.** `run_job` reserves the most it may rent at per hour (the price of
the third cheapest offer matching its filters, or of the dearest when fewer
match, so each of gpu's two retries has another machine under it; or the
named offer's price) times the lifetime, and starts gpu with that price as
`--max-price` and `--retries 2`. gpu's retries run one after another, each
after the previous instance's destroy is confirmed, under the deadline set when
the launch began, and every retry searches under the same `--max-price`. So the
attempts' billed times add up to at most the lifetime, each at most the
reserved price. `every_instance_ends_destroyed_or_owed_and_the_command_runs_at_most_once`
(`src/run/tests/retry_property.rs`) checks over random hosts, retry counts and
price caps that every created instance rented at most `--max-price` and that
together they billed at most `--max-price` × lifetime, counting an instance
still live as billing until the deadline. On the server,
`test_a_retried_launch_never_counts_more_than_its_reservation` checks over
random offer lists that the reserved price is the third cheapest (or dearest)
listed and that the ledger never counts more than the reservation for such a
launch, and
`_check_reservation` (`mcp/src/gpu_mcp/tools.py`) checks every launch's
reported attempts: if gpu reports a price above the reservation's, the most
the launch can bill is counted in full and the result carries a warning.

### INV-S1: a secret assignment is always redacted

**Fixed in `aa1195d`.** A quoted value is redacted to its closing quote, and an
HTTP auth scheme word (IANA's registry plus `Token` and `Bot`) is kept with
the credential after it redacted. `a_basic_auth_or_quoted_secret_is_redacted`
passes and checks more shapes.

Before the fix:

- **Held under 2,000 cases** for one-token values:
  `a_one_token_secret_assignment_is_always_redacted` puts a key matching
  `SECRET_ASSIGNMENT` (`src/redact.rs:15`) in front of a 6-24 character value
  as `k=v`, `k: v`, `"k": "v"` or `k: Bearer v`, inside random text. The
  value never survives `redact_text`.
- **Broken** for two shapes (`a_basic_auth_or_quoted_secret_is_redacted`):
  - `Authorization: Basic dXNlcjpodW50ZXIy` becomes
    `Authorization: REDACTED dXNlcjpodW50ZXIy`. The pattern skips only
    `Bearer`, so it redacts the word `Basic`.
  - `password="correct horse battery"` becomes
    `password="REDACTED horse battery"`. The value ends at the first space.

### INV-S2: a protected secret never survives a diagnostic

**Held under 2,000 cases.** `a_protected_secret_never_survives_a_diagnostic`
registers 1-3 random lowercase secrets with `protect_secret` and embeds them
in random text; `safe_diagnostic` (`src/ctx.rs:415`) removes every one. It
also follows from the code: replacements go longest first and insert
`REDACTED`, which is upper case, so a replacement cannot create a new
lowercase match.

### INV-SEC: secrets never reach printed output

**Not well defined.** There is no single place output passes through.
Errors are redacted (`src/lib.rs:94`, `src/lib.rs:110`, `src/output.rs:33`), Vast output that
is echoed goes through `redact` (`src/vast.rs:260`), and protected values
through `safe_diagnostic`. `ctx.println` itself does not redact, and job logs
print the remote program's output as it is, by design. What can be stated
and tested is INV-S1 and INV-S2. A stronger rule would need one output
writer that applies both.

### INV-E: every rented instance has an armed expiry or is destroyed

**Not well defined as a local invariant; argued from the code.** The
deadline is enforced in three ways:

1. the onstart script starts `remote/expiry_guard.sh` with the deadline, so
   it holds from the container's first boot even if the CLI never reaches
   SSH, and resumes after a reboot;
2. the CLI arms `remote/expiry_remote.sh` once SSH works
   (`src/vast/run.rs:140`) and fails the launch, destroying the instance, if
   that fails;
3. `settle` destroys on any launch failure the CLI lives to see.

The gap is between the create request (`src/vast/run.rs:101`) and the first
container start. If the CLI process dies there (closed laptop, kill, lost
terminal) while Vast is still pulling the image or the host never starts the
container, nothing is armed. The interrupt notice tells the user to check
`gpu ls`. Whether Vast bills the GPU while an instance is loading I could
not check. Two further conditions are assumed, not checked: the boot guard
needs `curl` and `flock` in the image, which a custom `--image` may lack (the
CLI's own arming would then fail and destroy the instance, but only if the
CLI is alive), and `destroy-request-accepted` is terminal, so a destroy that
Vast accepted and did not carry out is not retried.

### INV-SUM: ledger totals equal the sum of entries

**Not well defined.** Neither ledger stores a total. Rust's `window_total`
(`src/spend.rs:96`) and Python's `Ledger.spent` sum the entries in the
window each time, so the rule is true by definition. The meaningful version
is INV-L1/INV-L2 and INV-M1.

### INV-M5: an OAuth client mid-login is never pruned

**Fixed in `a019ba2`.** `_prune_clients` counts a client with a pending login or
an unexchanged code as live. `test_a_client_mid_login_survives_other_registrations`
passes.

Before the fix: **broken.** `_prune_clients` (`mcp/src/gpu_mcp/auth.py:119-136`) counts a
client as live only if it holds an unexpired access or refresh token. When
the store holds `MAX_CLIENTS` (100) clients, each registration deletes the
oldest idle one, even inside the one-hour grace period
(`mcp/src/gpu_mcp/auth.py:135`). Registration is open.

Counterexample, `test_a_client_mid_login_survives_other_registrations`
(xfail): a client registers, authorizes and returns from GitHub with a code;
100 more clients register; the code exchange then fails with
`401 invalid_client`.

## Fourth round: launch, retry, record and expiry

Kani harnesses run with `cargo kani --lib -Z stubbing`; all 11 verify. The
stage harnesses stub `Stage::illegal`, whose `format!` makes CBMC run out of
memory; the stub changes only the error's text. Times are from one run in a
cloud sandbox.

| Harness | Property | Time |
|---------|----------|------|
| `run::proofs::a_transition_moves_one_stage_forward_or_changes_nothing` | INV-T: from any stage, any transition call either moves exactly one stage forward, keeps the instance ID once known and agrees with `started()`, `id()` and `name()`, or fails and leaves the stage as it was | 13 s |
| `run::proofs::started_needs_every_stage_in_order` | INV-T: over any five transition calls from `Searching`, the stage's rank equals the number that succeeded, so `Started` needs all five, in order | 42 s |
| `run::proofs::only_host_failures_between_create_and_start_are_retried` | INV-R: over every stage and every error kind (all 12 exit codes, provider, timeout, usage, remote, Ctrl-C, cancel), a retry happens only at `Booting` or `Uploading`, never for a rejection, provider error, Ctrl-C or usage error | 5 s |
| `job::proofs::an_observation_only_moves_fields_forward` | INV-F: any observation (job state, stopped, gone, nothing) applied to any record moves the job and instance fields forward or leaves them, leaves the collection alone, reports a change exactly when there was one, and never ends an unended record after its deadline | 5 s |
| `job::proofs::the_label_agrees_with_the_fields` | INV-LB: the printed label is `destroying` exactly when a destroy is owed, `cancelled` only for a cancelled job, `succeeded` or `failed` only with an exit, and `booting` or `running` only while the instance is up and the job has not ended | 1 s |
| `job::proofs::billed_time_stops_at_the_deadline` | INV-B: for any record, elapsed time is between 0 and the time from creation to deadline | under 1 s |

The five earlier harnesses (`every_record_is_settled`, `merge_is_monotonic`,
`elapsed_never_overflows`, `a_gone_instance_always_settles_the_record`,
`valid_ids_stay_one_file_name`) still verify.

Property tests, run with the rest of `cargo test`:

- **INV-J3** (`src/job/tests/lifecycle.rs`, 256 cases): two copies of a job
  command interleave loads, observations, cancels, collects, destroys and
  saves through the real `save()` on one record file. The file always reads
  back; job, instance and collection never move backwards; an exit is never
  lost; `ended_at` is never after the deadline; elapsed never passes the
  deadline; the label follows the fields.
- **INV-J4** (same file, 2,000 cases): every record, with arbitrary text in
  its string fields (quotes, control characters, any Unicode), reads back
  equal from the text the CLI writes.
- **INV-X1** (`src/tests/expiry_reply.rs`, Linux): over random Vast replies,
  including duplicate keys and either spacing, `expiry_remote.sh` accepts a
  destroy exactly when the JSON's last `success` is true, and
  `expiry_guard.sh` accepts one only then.
- **INV-X2** (`src/tests/expiry_tick.rs`, Linux): random sequences of
  `tick`, `control cancel` and re-arming with another token against
  `expiry_remote.sh` match a small model: the answer, the stored deadline and
  token, and when a destroy is sent.
- **INV-X3** (`src/tests/guard_worker.rs`, Linux): the boot guard's worker
  loop, with time, sleep and destroy stubbed, matches a model over random
  waits, cancels and replacement by a newer guard.

### INV-B: billed time never passes the deadline

**Fixed in `5ec9dbd` and `f4cd46d`.** The instance's own expiry destroys it at
the deadline, so time past it is never billed. `destroy` now records the
instance gone at the earlier of now and the deadline, and `Record::elapsed`
stops at the deadline for a record that has not ended. Kani's
`billed_time_stops_at_the_deadline` proves the bound for any record.

Before the fix: **broken.** A destroy that failed and was retried later (a
destroy owed) saved `Gone { at: now }`, and `settle` billed from creation to
that time. A live, stopped or destroying record reported elapsed time and
cost up to now. Tests `a_destroy_confirmed_after_the_deadline_bills_until_the_deadline`
and `a_live_record_reports_billing_only_until_its_deadline` in
`src/job/tests/invariants.rs` failed before the fix.

### INV-LS: `gpu job ls` notices a lingering instance is gone

**Fixed in `29f5154`.** For a record whose outputs are collected but whose
instance was kept (`--linger`), `gpu job ls` now checks the instance list
without connecting, records the instance gone at the earlier of now and the
deadline once it is missing or destroyed, and settles the spend.

Before the fix: **broken.** `ls` refreshed only records that were not
collected, so a lingering record stayed `collected` with a live instance
forever and its reservation stayed in the ledger for 24 hours. Tests
`a_lingering_instance_found_gone_by_ls_is_recorded_and_settled` and
`ls_does_not_connect_to_a_lingering_instance_that_is_still_up`.

## Other observations

Low-consequence notes without a test:

- `sweep_work` (`mcp/src/gpu_mcp/tools.py:290`) treats a job missing from
  `gpu job ls` as ended (`_unended(None)` is false). `gpu job ls` lists a
  damaged record under `damaged_records`, not `jobs`, so the launch folder of
  a damaged record is removed after the retention period whatever the job's
  state. With the default retention (7 days) and a `max_expire` shorter than
  that, the job has ended by then, so this only loses the server's copy of
  its downloaded outputs.
- `exchange_refresh_token` revokes the family of a token it rotates, but a
  replayed old refresh token is only refused; the new family keeps working.
  OAuth 2.1 recommends revoking on reuse. This is a policy choice, not an
  invariant the code relies on.
- The MCP ledger lock is a `threading.Lock`; two server processes sharing a
  data directory would race. The server is run as one process.
- `accepted()` in `remote/expiry_remote.sh` also accepts text that is not
  JSON, such as `{"success":true]`. Vast does not send that, and the guard's
  stricter check would refuse it, so it was left as it is.
- If a cancel of the deadline runs before the onstart line reaches the boot
  guard, the guard's first boot arms the deadline again. The instance is
  then destroyed at the deadline the user cancelled. It errs toward less
  spend, so it was left as it is.
- `merge` is not commutative when both copies hold different exits. One
  instance runs one command, so two different exits cannot occur.
- Owner-identifying text already committed: the git history's commit author
  name and email. `.DS_Store` at the repository root holds only the entry
  name `target`. docs/mcp.md's macOS example paths use a placeholder account
  name. Nothing was changed.

## One coherent implementation PR

Done in the second round, both parts and the guard rails in one PR. The
plan as written:

These recommendations fit together in one PR, because they touch the same
types and the same four commands (`status`, `outputs`, `cancel`, `ls`):

1. **Typed job record** (job record state machine): `Job`, `Instance` with
   `Destroying`, `Outputs`, a derived label and a per-field monotonic
   `merge`. Read the old JSON shape and write a new one with a version
   field. This fixes INV-1, INV-2 and INV-C: `outputs`, `cancel` and `ls`
   retry a destroy that is owed, and nothing prints `cancelled` or `running`
   for an instance in the wrong state. Turn the three ignored tests and the
   `should_panic` Kani harness into normal ones, and add a Kani proof that
   the new `merge` is monotonic.
2. **Settle the ledger wherever an instance is destroyed** (spend ledgers):
   add the entry kind, and settle from `settle` in `src/run.rs`, `outputs`
   and `cancel`, at rate × billed time. It shares the destroy paths with
   step 1, and fixes the wrong refusals of finding 7.

A second, smaller PR can take the independent guard rails, each a few lines
with its test already written:

- `Checked` offers through `failed_filters` (INV-O1);
- MCP: refuse non-finite caps (INV-M2), settle a created-then-failed launch
  at its envelope's `price_per_hour` (INV-M3), add `min_gpu_ram` to
  `run_job` (INV-M4), and keep clients with a pending login (INV-M5);
- `redact_text`: any auth scheme word, and quoted values to the closing quote
  (INV-S1);
- checked subtraction in `elapsed` and `apply` (INV-9).

The stored expiry state is worth doing when that code is next changed, not
on its own. The launch typestate was done in the third round.

## How to run everything

```sh
# Rust: property and invariant tests run with the rest.
cargo test --locked
# Kani (needs cargo-kani); 11 harnesses.
cargo kani --lib -Z stubbing
# MCP: property and invariant tests run with the rest.
uv run --locked --directory mcp pytest
```

Dev dependencies: `hypothesis` (MCP dev group) for the Python property tests.
Rust uses the `proptest` dev dependency the crate already had. `Cargo.toml`
gains a `check-cfg` entry for `cfg(kani)` so normal builds don't warn about
the Kani module; Kani itself is not a dependency.
