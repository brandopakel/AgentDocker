# Testing and benchmarking

Tool installation and configuration do not constitute test coverage: each addition must exercise a concrete product invariant.

## Selected stack

| Tool/service | Purpose in AgentDocker |
|---|---|
| cargo-nextest + GitHub Actions | Isolated Rust test execution, timeouts, resource groups and JUnit artifacts. Keep doctests separately. Report flaky outcomes; retries must not hide correctness failures. |
| Criterion + Bencher | Measure lease operations, content fingerprints, retained accounting-prefix verification, SQLite writes and recovery queries; retain benchmark trends and compare PRs against their actual base. Criterion measures; Bencher stores and evaluates results. |
| Proptest | Generate claim/renew/release/expire/finish sequences and aliases; compare with a simple reference model. Persist minimized failing seeds. |
| cargo-llvm-cov | Find untested cancellation, authorization, migration and recovery branches. Publish coverage artifacts; use coverage to guide meaningful tests rather than target a vanity percentage. |
| Native Rust Unix-socket load harness | Exercise the real JSON-line protocol under concurrent clients, disconnects, slow readers, lease contention and daemon restart. Export Bencher Metric Format results. |
| cargo-fuzz | Fuzz protocol decoding, resource/path normalization, bounded metadata parsers and token request filtering. Use a separate nightly fuzz job and retain crashing inputs as regressions. |
| Loom | Selective: model extracted in-memory synchronization algorithms if finer-grained concurrency is introduced. It does not model SQLite or filesystem/OS behavior and is not a drop-in replacement for daemon integration tests. |
| k6 | Transport-dependent: use for supported network endpoints when present. Evaluate a maintained extension before using the native Unix-socket protocol; a bridge benchmark measures the bridge too. Do not add a production HTTP API solely to accommodate k6. |
| Real Docker and Podman jobs | Shared engine contract scenarios and separate real-engine results for builds, lifecycle, mount translation and scoped authentication. Linux CI first, explicit macOS VM checks. |

The host `fingerprint` benchmark includes `usage_prefix/verify_16_mib`: it prepares a complete retained cursor outside the timed loop, then verifies its entire 16 MiB prefix through the collector's bounded `Session` API. Both fixture scanning and prefix verification abort after ten consecutive attempts without progress, instead of retrying indefinitely under sustained host load. ARM uses the runtime-detected SHA-256 backend; `--features sha2/force-soft` provides an explicit software control for a local comparison. Keep those feature sets labeled and preserve each run's samples before a subsequent Criterion baseline replaces them. `usage_unchanged/prove_16_mib_prefix` proves the same retained cursor while the file still reports the generation it was proven under, capture included: the session rehashes only the last 64 KiB record, which is what a collector pass pays for an unchanged file between its scheduled whole proofs. These are prefix-verification benchmarks, not a multi-project daemon or installed idle-CPU measurement.

Bencher credentials and configuration stay outside the repository and GitHub. Local runs and downloadable CI artifacts work without credentials. k6 is optional for network transports; it is not a reason to introduce a production HTTP endpoint.

## Behavioral gates

The OpenCode 2 cases replay synthetic events from a local server session. They require root attribution, a model report for the assistant step, refusal of a leased edit, and resume under the same record. The queue must survive a prompt and turn end without an acknowledgement. Repeat the real trial on a newer OpenCode before moving the tested version. Check local listener authentication separately on each server. A loopback address or an HTML response alone does not establish that access requires authentication.

Every PR runs formatting, strict Clippy, unit/integration tests and installer/package checks. New tests target: no overlapping exclusive physical leases; no post-cancellation/exit acquisition; stopping writers retain protection; durable effects have correct event ordering; checksum failure preserves installation; observed stale input requires reread; accepted recovery survives restart; source or image changes invalidate matching validation evidence. Exercise crash points before/after SQLite commits, full/slow output pipes, lost watchers, expired/revoked credentials and engine unavailability using test-owned processes and fixtures. The runtime conformance gate in `crates/cli/tests/runtime_conformance.rs` (`cargo test -p agentdocker --test runtime_conformance`) checks every declared `(runtime, Capability)` pair in `agentdocker_core::runtime::RUNTIMES`, running the OpenCode plugin's JavaScript cases under Node.js (`node` on `PATH`, required rather than skipped). The Codex input loops run end to end in `crates/cli/tests/codex_bridge.rs` (`cargo test -p agentdocker --test codex_bridge`), which is its own harness so the test binary can also be the mock app-server the bridge and the receiver spawn: a fixture daemon, a managed bridge whose message becomes a turn with a receipt proved from the user item, a refused turn, an app-server older than the floor, and an existing session the receiver feeds through the native queue. It is a contract test against the protocol subset the loops use, not a trial on Codex. The guide's hand-kept name lists are checked against the code by `crates/cli/src/guide_lists.rs` (`cargo test -p agentdocker --bin agentdocker guide_lists`): the MCP tools in `docs/GUIDE.md` against the server's tool definitions, the tools every agent keeps against `ALWAYS_TOOLS`, the connector's tools in `docs/REMOTE-CONNECTOR.md` against `REMOTE_TOOLS`, and the command reference rows and the hidden-command bullet against the clap command tree at its first level; a name missing from a document, or named there without existing, fails by name.

The terminal writer-failure regression prints test-only phase markers around
socket setup, injected write failure, reader completion and cleanup/join.
These diagnostics do not change terminal behavior or weaken the three-second
completion assertion. The writer-failure test and its two socket-reader
siblings also arm a test-only watchdog: after 20 seconds it prints thread
diagnostics and aborts, so a failure names the blocked call instead of ending
at nextest's 90-second kill. On macOS that is every thread's stack from
`sample`, run in a private temporary directory and ended after 30 seconds with
any partial output kept; Linux `/proc/self/task` gives task wait states, not
stacks.

The Windows daemon smoke's cleanup rescue starts one private daemon and retains
all readiness probes within its ten-second budget, each capped at three
seconds or the remaining allowance. A timed-out probe does not discard the rest
of that budget; a successful probe returning after the deadline is retained as
an observation but still fails readiness. Failure to obtain readiness within the
budget fails cleanup. The report keeps probe errors/timings, the rescue PID/exit
and up to 16 KiB of its startup log. Functional assertion failures remain failed
even when cleanup succeeds; no trial is replayed.

The scheduled workflow runs bounded protocol, resource-key, engine-metadata and token-filter fuzz campaigns. Docker/Podman protocol jobs run on PRs and main pushes. Failed seeds, logs, JUnit, coverage and benchmark outputs are retained with the exact commit and platform. The reviewer agent reviews implementation and test changes; its approval at the head, zero open review threads, a green local `quick` gate before pushing and green Linux and macOS CI runs at that same head (`agentdocker gate <PR>`) are what a merge needs.

## Measurements and thresholds

For an actual Codex lifecycle delivery trial, run
`python3 scripts/codex_delivery_smoke.py --binary-dir <package>/bin --codex <complete-provider-bundle>/bin/codex --provider-home <private-authenticated-profile> --output <new-private-directory>`.
Authenticate the dedicated mode-0700 profile through normal Codex login first;
the driver never copies credentials. It refuses existing user config and hook
sources before invoking the provider. Account-synced plugin caches can exist in a
fresh profile, so both plugin loaders are disabled for this invocation with
`--disable plugins --disable remote_plugin`; cached files and saved preferences
are left unchanged. One-invocation hook trust is for the fixture's reviewed inline
hooks. A rejected profile records a failure before any child launches. The fixture does not pass
`--ignore-user-config`: it keeps the hook configuration layer
active, only in the checked profile. This follows the [official hook-source and
trust contract](https://learn.chatgpt.com/docs/hooks). Managed policy remains in
force; the preflight checks the dedicated profile and fresh trial project, not
system configuration or provider-managed settings. Those host layers can affect
a trial and remain in force; a private profile is not proof that they are absent.
Existing provider configuration/authentication files are checked unchanged.
The test requires correlated replies and automatic receipts at all three lifecycle
boundaries; it does not infer idle wake from hooks or MCP contact.

Record p50/p95/p99 request and hook latency, throughput, stale-warning delay, missed stale detections and false alerts, restart/handoff recovery time, watcher queue gaps, fingerprint throughput, SQLite write latency and process memory. Use workloads with 1/10/100 concurrent agents and small/medium/large fixture checkouts, with cold and warm runs separated.

Every result includes commit SHA, dirty-content identity if applicable, Rust/tool versions, OS/architecture, CPU, workload parameters and container engine/image identity when used. Different machines and engines are different Bencher testbeds. Establish repeated baselines before selecting regression thresholds; shared-runner timing is advisory. Correctness invariants are immediate hard failures. Promote performance checks to blocking only once measured variance supports the threshold; the hook's coordination/output phase retains its one-second deadline. Input and activity have separate budgets; do not label the complete invocation a one-second operation.

References: [nextest configuration](https://nexte.st/docs/configuring-nextest/), [Criterion](https://bheisler.github.io/criterion.rs/book/), [Bencher GitHub Actions](https://bencher.dev/docs/how-to/github-actions/), [Proptest](https://proptest-rs.github.io/proptest/), [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov), [cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html), [Loom](https://github.com/tokio-rs/loom), [k6 protocols](https://grafana.com/docs/k6/latest/using-k6/protocols/).

## Repository commands and installation

`bash scripts/verify.sh check` runs the full local gate, cheapest steps first so any failure in a non-compiling step ends the run before any Cargo build: the documentation checks (`scripts/docs_check.py`), formatting (`cargo fmt --all --check`), the fuzz workspace's lockfile resolution (`cargo metadata --locked --manifest-path fuzz/Cargo.toml`), and the Python suite under `tests/`, followed by the compiling Cargo steps — the fuzz targets compile check, strict Clippy, nextest (zero retries), and doctests. When `origin/main` has a merge base and `scripts/touched_crates.py` names a non-empty proper subset of workspace packages, `check` runs `nextest` as two `--workspace` filterset passes inside one recorded `nextest` step — first `-E '<touched>'` (`package(=a) | package(=b)…`), then `-E 'not (<touched>)'`, both with `--no-tests=pass` so Cargo resolver 3 unifies features identically to CI's single `--workspace` build and a failure in the touched packages stops the run before the remaining workspace and doctests start; when there is no merge base, nothing or everything or a workspace-wide file changed, or selection cannot run, `check` runs one `--workspace` nextest pass. Both gates resolve the fuzz workspace's own lockfile (`cargo metadata --locked --manifest-path fuzz/Cargo.toml`), which compiles nothing and runs whatever the change touched, so a dependency added to a crate the fuzz targets build cannot leave `fuzz/Cargo.lock` stale until the scheduled campaign finds it; it resolves dependencies and proves nothing about the fuzz targets building. `quick` runs the non-compiling steps first in the same cheapest-first order — documentation checks, formatting, fuzz lockfile resolution, package selection (`scripts/touched_crates.py`), and the Python suite under `tests/` — before any in-scope Cargo compile (fuzz targets when reached, then Clippy, nextest, and doctests on the selected packages): `scripts/touched_crates.py` reads the files that differ from the merge base with `origin/main` (the previous commit without a remote; a clone too shallow to hold that merge base is refused until its history is fetched), committed or not, plus untracked files that are not ignored, and names each changed workspace package and every package that depends on it, from `cargo metadata`; a moved file counts at both its old and its new place; when Git or Cargo cannot answer, the run stops rather than test nothing; a file every package depends on (the root manifest, the lockfile, the toolchain file, Cargo and nextest configuration) selects the whole workspace; the doctest step takes only the selected packages that have a library target, since only a library has doctests and Cargo refuses `--doc` for a selection with none, and is skipped, saying so, when none has (a change to the CLI or the desktop app alone); and a change outside every package runs no workspace Cargo build, Clippy or test step (formatting, the two metadata reads, and the Python suite still run, and so does the fuzz targets' compile when the change is under `fuzz/`). `quick` is the local gate for every push to a pull request (first push and later rounds alike; a change to `scripts/verify.sh` still runs each mode it changes), while CI runs `check` across the whole workspace on Linux and macOS for every pushed head and must be green before merge. `package` runs crate packaging and the release build, which CI runs on every pull request and which a local `check` no longer includes. `test` runs nextest and doctests; `coverage` writes `artifacts/coverage.lcov`; `bench` runs Criterion and the native socket workload at 1/10/100 clients; `fuzz` runs four bounded nightly campaigns (`FUZZ_SECONDS`, default 60 per target). The native load workload runs shared-path contention and disjoint per-client paths separately. The `socket_v2` series separates successful claim/release cycles (two requests) from claim conflicts (one request), including connection setup. Each outcome records sample count and throughput over the same campaign duration; empty outcomes omit latency percentiles. Attempts, elapsed seconds and conflict ratio accompany each workload. Retained `socket_claim_release` results are not comparable with `socket_v2`: the older series mixed successes and conflicts, which `socket_v2` splits into different request counts. Stale detection/restart scenarios are correctness integration tests, not latency workloads. Custom counts use [Bencher Metric Format measures](https://bencher.dev/docs/reference/bencher-metric-format/). The fuzz targets live in their own workspace (`fuzz/`), outside every package the other steps build, so both gates also compile them with the checkout's stable toolchain (`cargo check --locked --manifest-path fuzz/Cargo.toml --bins`, needing neither nightly nor cargo-fuzz): `check` always, as the first compiling step after the Python suite, and `quick` when its change reaches them, through a file under `fuzz/` or a selected package the fuzz crate depends on directly or through another (read from that workspace's own `cargo metadata`; when that cannot be read, `quick` compiles them). A change that stops a fuzz target compiling then fails a gate before it merges, not the next scheduled campaign.

A scheduled run of the fuzzing workflow that fails keeps one issue open, titled for the workflow: the first failing scheduled run opens it, each later one adds itself, and the next scheduled run that passes closes it, so a red schedule is seen without anybody asking for it by name. Only the automation's own issue is touched (its body carries the workflow's marker and its author is `github-actions[bot]`); each effect names its run and attempt, so a repeated attempt changes nothing; and a result counts only while no later scheduled run has completed, so a rerun of an older run neither closes a newer failure nor reopens what a newer pass closed. The job that does this holds the workflow's only `issues: write`, runs on the schedule alone, and cannot make the fuzz result red or green.

A `check`, `quick` or `test` run that took the build slot from the person's daemon is recorded with it when it ends (`agentdocker gate-runs` lists them; [the contract](ARCHITECTURE.md#channels) says what a record does and does not prove). Such a run gives nextest a copy of `.config/nextest.toml` whose store is the run's own folder (and a second store under the same folder for the touched-packages half when `check` splits nextest by filterset, summing both JUnit reports on pass and keeping only the touched report when it fails first), so the counts recorded are that run's; a run that records nothing (CI, `AGENTDOCKER_CAMPAIGN_LEASE=off`, another home, no daemon, the other modes) runs the checked-in config as it is, and CI's `target/nextest/ci/junit.xml` stays where its upload expects it. Recording never changes a run's exit, and a run killed outright or stopped before the slot (a missing tool) is not recorded.

`scripts/verify.sh` runs every step with standard input closed (`</dev/null`), so an unexpected prompt fails at once with its text in the log rather than waiting on a terminal nobody watches. The gate never uses the person's git identity or signing: every test and fixture script in the tree that commits, tags or merges in a scratch repository points `GIT_CONFIG_GLOBAL` and `GIT_CONFIG_SYSTEM` at the null device (`GIT_CONFIG_NOSYSTEM=1`), sets its own fixture author/committer identity, and disables commit and tag signing (`commit.gpgsign=false`, `tag.gpgsign=false`) with standard input closed (`tests/test_git_isolation.py` lists every site across Python, shell and Rust tests and fails on any new unisolated site). Commits an agent makes in a real checkout are untouched and continue to follow the person's git configuration.

Install tools with `cargo install --locked cargo-nextest --version 0.9.143`, `cargo install --locked cargo-llvm-cov --version 0.9.0`, and `cargo install --locked cargo-fuzz --version 0.13.2`. `scripts/tool_pins.txt` is the one place these versions are set: the workflows' install steps and this paragraph must agree with it (`tests/test_tool_pins.py`). The Rust they run on is pinned the same way: `rust-toolchain.toml` at the root names one version, with `rustfmt` and `clippy`, and every Cargo run in a checkout uses it, the local gates and CI alike (rustup installs it when Cargo first runs there, or at once with `rustup toolchain install` run in the checkout). Each workflow installs that version by name with those components, and the same test fails when one names another version or leaves a component out. A new Rust release therefore changes nothing here, and cannot fail main by itself: the version is raised on purpose, in that file and in the workflows, by a pull request that is green under the new one. Fuzzing alone builds with nightly; its workflow says so for the whole job, since the toolchain file would otherwise decide its plain `cargo` calls. The same test reads that from the `env` of the job that installs nightly (the workflow's own `env` counts when the job has none; words in a comment do not) and fails when a step of that job names another toolchain in its own `env`, or when an `env` or a step of that job is written in a way it does not read (inline, or by an alias), since an override it cannot see is not the same as none. `scripts/verify.sh` looks for the tools its mode needs before it takes the build slot or compiles anything (`cargo-nextest` for `check`, `quick` and `test`; `cargo-llvm-cov` too for `coverage`; `cargo-fuzz` and the nightly toolchain for `fuzz`): a subcommand on `PATH`, in Cargo's own `bin` directory, and otherwise by asking Cargo for its version, so one reached through a Cargo alias counts, and the nightly toolchain by asking it for Cargo's version; when one is missing it names the install command, at the pinned version for a subcommand, and exits 69 with nothing built. Only the disk-budget preflight, which reads Cargo's metadata, runs before it. Add `rustup component add llvm-tools-preview` and `rustup toolchain install nightly --profile minimal`. Criterion and Proptest are workspace development dependencies, pinned transitively by Cargo.lock. Benchmarks use a stable MSRV-compatible Criterion 0.5 harness. Keep workspace and fuzz lockfiles checked in. Fuzz campaigns first require locked dependency resolution and retain before/after source, lockfile, nightly compiler and cargo-fuzz manifests, including when a target fails. A campaign fails if these change during execution. Tools are development-only and do not ship in the release binaries.

CI stores JUnit, coverage, benchmark provenance/results, and fuzz reproducers. Socket campaigns select the executable paths from Cargo's JSON build output, including custom build directories and configured target triples. `benchmark-binaries.json` and `benchmark-binaries-after.json` record the daemon and workload paths and hashes; changing either executable fails the campaign. Proptest automatically records minimized failing seeds beside its source tests; commit those regressions. Do not disable or retry away a failing coordination invariant. Fuzzing complements the deterministic suite and requires nightly; nightly results are tracked separately from stable builds.

`python3 scripts/sustained_use.py --binary /path/to/agentd --output /new/private/report --seconds 600 --files 10000` runs separate 1/10/100-agent populations for ten minutes each. It snapshots the daemon executable before launch so a later build cannot change the running campaign. Each population uses real supervised children, concurrent message/peek/ack and claim/release cycles, resource samples, empty final inbox/lease checks and owned-child cleanup. The final result verifies the snapshot and driver hashes. These task-key workloads do not replace shared/disjoint physical-path benchmarks, actual provider sessions, terminal workloads or overnight growth testing.

`python3 scripts/retention_sustained.py --binary-dir target/release --output /new/private/report --seconds 1200 --retention 120s --agents 10` is the storage-maintenance counterpart: a private daemon with `[journal] retention` set, registered agents cycling leases, journal entries, messages, checkpoints and cursor reads, half of them leaving at half time, checkpoints of finished agents pruned every minute. It asserts that retention pruned by itself within its window, that a pre-prune cursor read in order, that only finished agents' checkpoints went, and that database and memory growth stayed bounded once pruning had taken hold; it records build provenance from `--build-info`, samples and daemon log warnings in `result.json`.

`python3 scripts/restart_smoke.py --binary /path/to/new/agentd --previous-binary /path/to/old/agentd --output /new/private/report` snapshots both builds, creates a pre-upgrade state backup, and checks queued messages, original lease expiries, identity and durable question routing across actual daemon crashes. It verifies incompatible downgrade refusal without state changes. The children are externally owned fixtures; this does not prove transfer of supervised child/PTY ownership during live reload. Reports and fixture databases remain private by default.

The performance workflow contains an optional trusted-main reporting job that needs Bencher credentials configured; GitHub holds none. Its report job may be skipped while benchmark generation and artifact checks pass. Download artifacts, verify before/after manifests and exact source identity, then upload with the privately configured helper. Never copy the key into a tracked file, release artifact or GitHub secret. Set thresholds after baseline calibration.

The native Codex queue fixture uses unbuffered app-server pipes for its timed
read-only receipt queries: Python read-ahead must not hide a complete queued
response from the next file-descriptor readiness check. Its model endpoint is a
loopback fixture, so it does not establish real-account acceptance.

## Dependency policy

The `dependency policy` job in `ci.yml` checks the workspace and the separate
fuzz workspace on pull requests and pushes to main or a batch branch.
CI checks the Linux archive against the SHA-256 in `scripts/tool_pins.txt`
before running cargo-deny. To reproduce the checks from source, run

```sh
cargo install --locked cargo-deny --version 0.22.3
for manifest in Cargo.toml fuzz/Cargo.toml; do
  cargo deny --manifest-path "$manifest" --locked --all-features \
    --config "$(dirname "$manifest")/deny.toml" check --warn unmaintained \
    --deny license-not-encountered advisories licenses || exit 1
done
```

Each graph includes development dependencies and all target platforms.
A vulnerability or soundness advisory fails the job. Unmaintained and
yanked crates produce warnings. A missing advisory database or failed
refresh stops the check. A new RustSec advisory can turn a previously
green build red without a lockfile change. If a push check on main fails,
fix it forward and use `agentdocker gate <PR> --repair <run-id>` for the
pull request that fixes that failure.

The dependency's licence expression must be satisfied by the allowlist in
the adjacent `deny.toml`. An unlicensed crate, a required licence outside
that list or an unused allowance fails the job. Only the person maintaining
the project can approve adding a licence. On pull requests, GitHub's
dependency review also checks changes against GitHub's advisory data for
runtime, development and unknown scopes. It has read-only access and
reports in the job summary.

When the bundled SQLite version changes without a schema change, run
`scripts/restart_smoke.py` in both directions with distinct output
directories. Each run copies the two executables to separate directories
under the name `agentd` so both start in daemon mode. The first run checks
that the new build can read the old store. Exchanging the two paths checks
that the old build can read a store written by the new one.

## Retaining failure diagnostics

A managed-workspace launch failure keeps the original daemon response even when no agent record exists. The fixture attempts ownership collection for partially created containers separately; inspection or log-capture errors cannot replace the primary failure. Both workspace and relay runs write a failed result plus at most 2 MiB of daemon log beside the requested result path, where CI retains them. Authentication directories and databases are not copied.

Native graphical failures record connection state, inventory count, whether the expected fixture was discovered, screenshot-request state, update ticks and elapsed time. These fields help distinguish discovery/connection failures from rendering failures without recording discovered command lines. A passing rerun does not diagnose a prior failure.

Native Windows package installation acceptance registers three uniquely named,
disabled Task Scheduler fixtures without triggers and never starts their actions.
Trigger checks distinguish a null trigger property from a one-element array.
An opaque wrapper and an exact retained-version reference must protect the old
payload and invalidate a prior removal plan. A stable-bootstrap reference must
permit inactive-build pruning while still blocking launcher uninstall. Each
fixture is removed only if its description and complete action still match;
the original maintenance plan must return after removal. Reports retain command
outcomes and cleanup state. This runs the extracted CLI on Windows even though
the CLI Rust test suite contains Unix-only fixtures.

The native transport check retains its refused observation in `capture/transport-failure.json`: process index/PID/exit status, `lsof` return code and stdout/stderr capped at 2,048 characters each, including partial timeout output. If that file cannot be written, the observation and capture error remain in the transport exception. The workflow result records the original exception before cleanup; cleanup and reporting failures are retained separately and cannot replace it, including a closed or unencodable diagnostic stream. A cleanup failure also invalidates an otherwise passing result. Any unexpected inspector result still fails acceptance.

**Keep the graphical fixture visible and retain renderer diagnostics.**
The current desktop uses Iced with tiny-skia. Run `scripts/desktop_smoke.py` for
native window/discovery acceptance and `scripts/iced_workflow_smoke.py` for the
rendered action and restoration scenarios. External macOS accessibility inspection needs an unlocked desktop, and in-process smoke does not certify screen-reader support. These explicit fixture modes require
isolated home/socket settings, fresh output directories and a bounded deadline.
The workflow report identifies completed steps, native accessibility checks and
binary hashes. Private progress files help diagnose a stalled step.

```sh
RUST_LOG=warn,iced_winit=debug python3 scripts/desktop_smoke.py \
  --binary-dir <dir> --output <fresh-dir>
```

CI and local compositor conditions differ. Retain each
run's renderer and source provenance, and keep local captures private because
discovery may include other sessions on the computer.

Socket load reports connect/write/read/decode failures by operation and retains a bounded fixture-daemon log tail. All agents register before workers start; failure to create a worker cancels already-created waiting workers. Criterion stores each campaign's samples in a fresh `artifacts/criterion.*` directory, alongside source manifests, so cached baseline metadata without its samples cannot become an implicit comparison.

Managed workspace and relay campaigns use a private `0077` umask, so the relay
image recipe explicitly makes its embedded source readable (`0444`) by the
workspace UID; host fixtures and credentials remain private.

The engine-metadata target mutates real inspection JSON, verifies exit evidence
and requires foreign identity/ownership changes to be refused. Both unmounted
and scoped read-only workspace records are exercised; changing or removing
required mount evidence must fail. The token-filter
target creates an isolated daemon registry and tests the actual restricted
request filter with valid, altered and revoked credentials, another agent,
an outside-project peer and symlink escapes. The oracle covers owner-only role,
delivery-queue, provider/activity-report and emitted-byte operations. Seeds cover
each operation with the owner, another agent and a revoked credential; a
deterministic daemon test additionally checks invalid credentials and owner
name/full-ID/unique-prefix canonicalization without changing payloads. The fuzz
oracle checks the original requested actor as well as the returned canonical ID,
so a filter that silently rewrites a foreign actor cannot pass. It never dispatches
generated requests, starts user commands or contacts a provider. New restricted
operations must update this independent oracle and its credential seeds. Its private database is
removed by the campaign driver on success or failure. Direct token-target runs
must set `AGENTDOCKER_FUZZ_ROOT` to a new private disposable directory and remove
it afterwards. The driver sets an explicit 10-second per-input timeout and
1024 MiB RSS limit, in addition to the campaign duration, and retains per-target
logs and final statistics. Limits follow [libFuzzer's documented options](https://llvm.org/docs/LibFuzzer.html#options).

A pull request's desktop packaging and CLI archives are built on Linux only;
the macOS ones run for main, for a `batch/**` branch (main with several
approved pull requests merged in, which also runs the CI suite) and on demand,
since macOS runners are few. A pull request needs approval at its head,
zero open review threads and the required checks from the base branch's
`.config/agentdocker/gate.toml`. The head must pass `documentation is current`,
`dependency policy`, `fmt + clippy + test (ubuntu-latest)` and
`fmt + clippy + test (macos-latest)`.

For a pull request into the default branch, the gate also checks the latest
push attempts at its tip for CI, containers, desktop, CLI release and
performance, plus the newest scheduled or manually dispatched fuzz run
on that branch. Only a fix for explicitly named failed or cancelled runs
can use `--repair`. Unfinished, missing or unreadable results always hold.
Only `merge=ready` from `agentdocker gate <PR>` exits 0. The
Windows workflow holds no merge, and a red main is still fixed forward before
anything else merges. A batch
branch is for wanting the macOS packages of several changes at once. A new
push to a pull request cancels the runs of its earlier heads; runs on main and
batch branches are never cancelled by another.

Controller-binding fixtures resolve the intended `sleep` executable before
spawning, then wait at most five seconds for the child's kernel executable path
to match it, since immediately after spawn the path can still be the parent's.
A pipe-gated exec regression covers this setup boundary; production executable checks remain
strict, and failed coordination assertions are never retried.


Failed benchmark campaigns retain a final source manifest and `benchmark-status.tsv` with the exit status of each attempted socket scenario. Each 1/10/100-client shared/disjoint scenario runs once even if an earlier socket scenario fails; the campaign remains failed. Previous outcome files are removed before a campaign. A timeout is never converted into a successful latency sample or retried by the campaign.


## Diagnosing slow state operations

For a separately identified diagnostic campaign, set
`AGENTDOCKER_BENCH_DIAGNOSTICS=1 bash scripts/verify.sh bench`, or dispatch the
Performance workflow with `diagnostics=true`. The fixture daemon enables only
the `agentd_state_timing` debug target. It records at most 256 lock-wait/store
samples of 250 ms or more per daemon, with operation names and durations, and
retains at most an 8 KiB log tail for each scenario. The benchmark manifest
records this mode. Normal campaigns leave it disabled. Instrumented results
are diagnostic evidence: logging can affect timings, and the five-second read
timeout and no-retry policy are unchanged.

## Development disk budget

`verify.sh` and `build_native.py` run a read-only storage preflight before
compilation. It checks the Cargo-reported active target directory, registered
worktrees' default targets and fuzz targets. Defaults require 20 GiB free locally
(5 GiB on CI), limit the current target to 12 GiB, and limit their aggregate to
40 GiB. Override the positive GiB limits with `AGENTDOCKER_BUILD_MIN_FREE_GIB`,
`AGENTDOCKER_BUILD_MAX_CURRENT_GIB` and `AGENTDOCKER_BUILD_MAX_TOTAL_GIB` for the
machine's capacity. A preflight is not a filesystem quota or a reservation;
concurrent tools can still consume space. Nonstandard targets belonging to other
worktrees are outside this inventory.

The number of concurrent local build slots (`task:local-cargo-campaign`) is a
per-machine setting in `~/.agentdocker/agentd.toml`, read by `agentd` for both
`scripts/verify.sh` and direct `agentdocker claim task:local-cargo-campaign
--fresh` calls (default `1`, bounds `1..=16`; out-of-range values fall back to
`1` for `[build]` alone; adding `[build]` makes an older `agentd` with
`deny_unknown_fields` treat `agentd.toml` as unreadable and fall back to its
defaults until upgraded):

```toml
[build]
slots = 1
```

Keep `slots = 1` on laptops with limited RAM or disk, or when only one worktree
is active. Raise `slots` to `2` only on a machine with headroom across all three
budgets: spare CPU cores (on macOS `nextest` serializes test processes per run,
so a second gate in its own worktree can use otherwise idle cores), enough RAM
for two concurrent Rust compiles and test runs without swap pressure, and enough
disk budget (`AGENTDOCKER_BUILD_MAX_TOTAL_GIB`) for one debug cache per active
worktree. Always release a direct `--fresh` claim by the lease id `claim`
printed so two runs of the same agent never release each other's hold. Under
`slots > 1`, `build_storage.py --prune` still takes one build slot and relies on
each worktree's live leases, `.cargo-lock`, `lsof`, and folder `flock` to skip
worktrees building in other slots (`--seed-from` guards both source and target
checkouts with `.cargo-lock` and folder `flock`). Retain
JUnit, coverage, benchmark manifests/results and failure logs before clearing
inactive caches with [Cargo clean](https://doc.rust-lang.org/cargo/commands/cargo-clean.html).
`cargo clean --profile dev` removes generated development output; inspect
`--dry-run` first. Do not clean an active build/test directory, running binaries,
or another session's cache. Each worktree keeps its own target directory, inside
the worktree (`target/`, and `fuzz/target/`), so `agentdocker worktree-remove`
takes a worktree's cache away with the worktree: `git worktree remove` deletes
the directory, ignored files included.

`python3 scripts/build_storage.py --prune` removes the caches of the registered
worktrees that are inactive, and only those: no live AgentDocker lease covers
the worktree (a `path:` lease on it, on a file in it or on a folder above it, or
a `branch:` lease on its branch), its branch is merged into `origin/main` or no
longer exists (a detached checkout counts as merged when its commit is in
`origin/main`; a checkout at `origin/main`'s tip, branch or detached, is current
with nothing of its own merged, and stays), no running process names the worktree on its
command line, works in it or runs a file from it (every process's working
directory and executable, from `/proc` on Linux and `lsof` elsewhere, where the
files a process maps count too; a command started as `target/debug/app` or
`python3 server.py` names no worktree, and an absolute interpreter such as
`/usr/bin/python3 server.py` says where the interpreter is, not where its script
runs). Another user's processes and zombies do not build in this user's
worktrees and are left out, and so is a pid that has exited by the time it is
read. `lsof` scans every process one at a time while processes start and end,
so a pid the scan passed without both a working-directory and an executable
record is asked about again on its own. A live process of this user whose
working directory or executable still cannot be read is blind, whatever its
command line names, and one blind process keeps every worktree: the report names
it, and nothing is pruned while it runs. When no process or place can be read at
all, every worktree counts as busy. The last condition is that no Cargo build
holds the cache's `.cargo-lock`. The current worktree (the checkout the script runs from, and
whatever Cargo reports as its target directory), the project's main checkout
and a `target` that is a symbolic link are never touched; only the cache goes,
never the worktree. The leases are the machine's own daemon's, asked without
starting one; when no daemon answers, every worktree may be active and nothing
is pruned. A real prune holds `task:local-cargo-campaign` while it removes,
as `verify.sh` holds it for a run (as the session when the daemon knows it,
otherwise as a transient agent of its own; `AGENTDOCKER_CAMPAIGN_LEASE=off`
when the caller already holds it), so no build starts under a cache on its way
out, and a slot it cannot hold means nothing is pruned; nothing is held between
the plan and the removals, so each worktree is judged again on fresh leases and
processes right before its own caches go, and one that changed since the plan
is skipped and said so. From that last judgement until its caches are gone the
prune holds the worktree itself, by an advisory lock on its folder, which a
seed (below) holds on both of its checkouts: a prune and a seed never work on
one cache together, and a prune skips a worktree a seed is reading or filling.
`--prune --dry-run` lists what would go, with sizes and
the reason, and what stays and why, and holds no slot. `verify.sh`
prints that report at the end of every run that started a step — the cache
totals and the prunable candidates — and never prunes on its own; a report that
cannot be produced is noted and does not fail the run.

`python3 scripts/build_storage.py --seed-from <worktree>`, run in a checkout
that has built nothing, starts its debug cache from that of another checkout of
the repository (a worktree or the main checkout, named by its folder), so that
its first build compiles the workspace and not everything the workspace depends
on. It brings the build folders (`target/debug/build/<package>/`) of the
packages this checkout's `Cargo.lock` takes from a registry or a git
repository, and of those none that either checkout's lock builds from the
checkout's own files (a workspace member, a path dependency). Nothing else
comes: no incremental state, no binary, no folder the lock does not name. The
reason is how Cargo tells that a unit is fresh: by file times alone, in folders
whose names do not depend on where the checkout is. A copy of a whole `target`
carries the other checkout's compiled workspace crates, and whenever that
output is newer than the new checkout's files (a worktree made before the warm
one last built) Cargo takes them as this checkout's own and links another
branch's code without a word. So a `target` is never copied by hand. Times and
modes are kept, which is what lets Cargo take the units brought as fresh; the
copy is copy-on-write where `cp` and the filesystem have it and an ordinary
copy elsewhere, and it is refused when less than the preflight's minimum is
free where it would go. Cargo's own lock (`target/debug/.cargo-lock`) is held
on both checkouts while the copy is made: the seed is refused while a build
runs in either, and a build that starts meanwhile waits for it. Both checkouts
are also held for the whole of the seed, each by an advisory lock on its
folder, as a prune holds a worktree whose caches it removes: the seed is
refused while a prune or another seed is at work on either. Also refused,
with nothing made: a checkout that already holds build output, a `target` or a
folder on the way to its `build` that is a symbolic link, a source that is not
a checkout of this repository, and a `Cargo.lock` that cannot be read. A copy
that fails removes what it had made, folders copied read-only included, and
says so only once it is gone; if some of it cannot be removed, the command
names what is left and says to remove that `target` before a build there or
another seed. A target directory the seed makes gets
the cache tag and, on macOS, the mark that keeps backups off it, as one Cargo
makes has. The command prints what it brought and what is left for the
checkout to build. The release profile and `fuzz/target` are not seeded. It is
for a cache brought from another worktree, or after the checkout was made;
`agentdocker worktree-create --seed-build target` clones the asking agent's own
`target` whole as the checkout is made, when every file of the new checkout is
newer than what is copied.

Workspace development builds disable incremental compilation, while keeping
line-table debug information. Release builds optimize the complete linked
dependency graph for size, use one codegen unit with full LTO and strip symbols.
Panic unwinding remains enabled; release benchmarks guard runtime performance. Direct
Cargo commands do not invoke the storage preflight; run
`python3 scripts/build_storage.py` first. This bounds the campaign workflow,
not all disk use by arbitrary programs.

### Download size gates

The desktop packager refuses payloads above 100 MiB and each compressed download
above 40 MiB per architecture (universal builds allow twice these totals). Its
manifest records logical payload and archive bytes, a hard-linked file counted
once. The release workflow also limits the combined CLI/daemon payload to
30 MiB: `agentd` is a hard link to `agentdocker`, one file, counted once. The same reusable CLI archive
workflow runs all four release targets on PRs and main, so a protected tag is
not the first size check. Failures report each executable and archive size.
CLI tarballs contain just those
two commands, `agentd` stored as a hard link to `agentdocker`; desktop ZIPs
contain one self-contained app with all three executables, `agentd` stored whole
because a ZIP holds no links. Build caches and compiler dependencies are never download inputs.

### Linux graphical transport observation

Linux native-window smoke tests classify the owned process's socket inodes from
its open `/proc/<pid>` directory. This avoids unrelated mount-stat failures from
`lsof`. Both TCP tables
are required and checked; a kernel without a readable TCP6 table cannot pass
this observer. Remaining socket inodes must be present in known non-TCP tables.
Kernel tables bracket each descriptor sample so normal Unix RPC descriptor
churn does not require an idle process. Every sampled inode must be classified
on at least one side; TCP evidence from either side fails. Unknown sockets,
changed network namespaces, unreadable or malformed
tables and budget exhaustion refuse the observation. The helper is bounded to
4,096 descriptors, 1 MiB per table, eight bracketed samples and an outer five-second
subprocess deadline. A process generation is anchored by its open proc directory.
The [kernel proc contract](https://docs.kernel.org/filesystems/proc.html#process-specific-subdirectories)
describes those process-specific descriptors.

macOS retains the strict `lsof` observer. Both methods poll; a socket opened and
closed between samples can be missed. An exited child is checked by its exit
status, not counted as a successful live socket observation. Kernel-table
fixtures and actual owned UNIX and delayed-TCP child checks exercise the Linux
observer.

The Linux observer makes at most eight bracketed samples with a 1 ms yield
between unclassified samples, within the existing 5 s helper deadline. This
bounds, but does not guarantee, detection of transient sockets at arbitrary
load. Persistent unknown sockets refuse, and a successful helper report
includes a bounded socket count.

For local graphical checks while someone is using the desktop,
`python3 scripts/iced_workflow_smoke.py --binary-dir <built-binaries> --output <new-directory> --skip-idle-measurement`
runs the rendered workflows without opening the ordinary foreground window used
for the idle CPU/RSS sample. The report marks `idle_resources` as `not_run`;
this mode supplies no idle performance evidence. The default command and CI
continue to run that measurement. Smoke workflow windows remain behind the
ordinary app window.
