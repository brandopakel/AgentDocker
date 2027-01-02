#!/usr/bin/env bash
set -euo pipefail
exec </dev/null
export GIT_TERMINAL_PROMPT=0
cd "$(dirname "$0")/.."
python3 scripts/build_storage.py </dev/null

# One local build campaign at a time. The agents on a shared machine hold
# the exclusive lease `task:local-cargo-campaign` while their cargo runs;
# this script takes it for the caller so a run never starts on top of
# another's. It asks only the machine's own daemon: with AGENTDOCKER_HOME
# pointing elsewhere (a private or test daemon), on CI, or with no daemon
# answering at all, it runs without the lease. AGENTDOCKER_CAMPAIGN_LEASE=off
# skips it too, for a caller that already holds the lease through its own
# tools, and AGENTDOCKER_CAMPAIGN_LEASE=<lease id> names a lease the caller
# took on purpose for this run to work inside (see below). Where a daemon
# answers, the run holds the lease or does not run:
# a lease somebody else holds past the wait, or a run the daemon will not
# let hold one, stops before any cargo process exists, and says why.
#
# The lease needs an agent to hold it. A session's own identity is used
# when the daemon knows it (AGENTDOCKER_AGENT_ID, or the process the CLI
# can tell it is); otherwise this run registers itself as an agent for its
# duration — `verify-<pid>`, external, ended when the run ends.
#
# The lease this run takes is a fresh one (`claim --fresh`): the slot is
# for one build at a time, whoever the builders claim as, so a lease the
# same agent already holds is another of its workers building, and this
# run waits behind it like behind anybody else's. A plain claim would be
# answered with that worker's lease, both would build at once, and the
# first to finish would end the other's hold. A caller that holds the slot
# on purpose and wants this run inside that hold names its lease in
# AGENTDOCKER_CAMPAIGN_LEASE: the run checks that the lease of that id is
# an exclusive one on the build slot and renews it, which only its holder
# can (nothing is claimed, so no other worker's lease can be taken for
# it), keeps renewing it while it lasts, never releases it, and does not
# start when either is refused. With a CLI too old
# to know `--fresh`, or one newer than the running daemon (the CLI asks
# the daemon and refuses the fresh claim, with nothing claimed), the claim
# is plain and a lease the agent held before this run is taken for the
# caller's own, as it always was.
# Whichever it is,
# the lease is renewed while the run lasts, since a cold gate outlives a
# TTL; a renewal that fails means the slot is no longer this run's, and
# the run stops rather than build on top of whoever has it now.
#
# The session variables a managed launch exports (identity, home, socket,
# channel) are taken here and then dropped from the environment: the
# suites run in the environment CI has, where none of them is set.
campaign_dir="$(mktemp -d "${TMPDIR:-/tmp}/verify-campaign.XXXXXX")"
campaign_lease=""
campaign_agent="${AGENTDOCKER_AGENT_ID:-}"
# Who the run is for, captured before the session's variables go and
# before a temporary agent may stand in to hold the slot: that one is the
# runner, never this.
record_by="$campaign_agent"
record_eligible=""
record_mode=""
record_step=0
nextest_config=()
check_touched_filter=""
campaign_socket="${AGENTDOCKER_SOCKET:-}"
campaign_home="${AGENTDOCKER_HOME:-}"
campaign_transient=""
campaign_renew_pid=""
campaign_ran=""
unset AGENTDOCKER_AGENT_ID AGENTDOCKER_AGENT_NAME AGENTDOCKER_SOCKET AGENTDOCKER_CLAUDE_CHANNEL_INPUT AGENTDOCKER_HOME
campaign_cli() {
  if [ -n "$campaign_socket" ]; then
    AGENTDOCKER_NO_AUTOSTART=1 agentdocker "$@" --socket "$campaign_socket" </dev/null
  else
    AGENTDOCKER_NO_AUTOSTART=1 agentdocker "$@" </dev/null
  fi
}
campaign_holders() {
  campaign_cli leases --resource task:local-cargo-campaign 2>/dev/null | tail -n +2 || true
}
# Claim the slot as `campaign_as`, fresh when `campaign_fresh` says so,
# leaving the claim's output in `campaign_claimed`. A CLI that knows a
# fresh claim refuses one, with nothing claimed, when the running daemon
# is older and would renew instead: the claim is then made plain, as it
# was before the word existed.
campaign_as=()
campaign_fresh=()
campaign_claimed=""
campaign_claim() {
  local ttl="$1" mode="$2" status=0
  campaign_claimed="$(campaign_cli claim task:local-cargo-campaign ${campaign_as[@]+"${campaign_as[@]}"} \
      ${campaign_fresh[@]+"${campaign_fresh[@]}"} --ttl "$ttl" --wait "${AGENTDOCKER_CAMPAIGN_WAIT:-600}" \
      --note "scripts/verify.sh $mode in $PWD" 2>&1)" || status=$?
  if [ "$status" -ne 0 ] && [ ${#campaign_fresh[@]} -gt 0 ]; then
    case "$campaign_claimed" in
      *"does not know a fresh claim"*)
        campaign_fresh=()
        status=0
        campaign_claimed="$(campaign_cli claim task:local-cargo-campaign ${campaign_as[@]+"${campaign_as[@]}"} \
            --ttl "$ttl" --wait "${AGENTDOCKER_CAMPAIGN_WAIT:-600}" \
            --note "scripts/verify.sh $mode in $PWD" 2>&1)" || status=$? ;;
    esac
  fi
  return "$status"
}
campaign_start() {
  local mode="$1"
  # `on` (take the slot), `off` (do not), or the id of a lease the caller
  # holds on purpose for this run.
  local named="${AGENTDOCKER_CAMPAIGN_LEASE:-on}"
  [ "$named" = "off" ] && return 0
  # Whatever this run decides covers the scripts it runs in turn (the
  # Python suite drives fixture campaigns through this file); a nested
  # run must not negotiate the slot against its own parent.
  export AGENTDOCKER_CAMPAIGN_LEASE=off
  if [ -n "$campaign_home" ] && [ "${campaign_home%/}" != "${HOME%/}/.agentdocker" ]; then
    return 0
  fi
  [ -n "${CI:-}" ] && return 0
  command -v agentdocker >/dev/null 2>&1 || return 0
  campaign_cli ping >/dev/null 2>&1 || return 0
  local ttl=1800
  case "$mode" in bench|coverage|fuzz) ttl=3600 ;; esac
  # `as` is `--as <agent>` when an identity is known, empty otherwise;
  # the expansion below is the form macOS's bash 3.2 accepts under set -u.
  local output
  campaign_as=()
  [ -n "$campaign_agent" ] && campaign_as=(--as "$campaign_agent")
  local renewing
  if [ "$named" != "on" ]; then
    # The caller holds the slot on purpose and names its lease. Two things
    # make that true, and neither is a claim. The lease of that id is the
    # build slot's own, held exclusively: an id never changes what it is a
    # lease on, so reading it is no race, and any other lease of the
    # agent's (a path, a shared hold) would renew just as well and say
    # nothing about the slot. And renewing it succeeds: a renewal fails
    # for a lease that lapsed, was released, or is somebody else's.
    if ! campaign_holders | awk -v id="$named" \
        '$1 == id && $2 == "task:local-cargo-campaign" && $4 == "exclusive" { found = 1 } END { exit !found }'; then
      echo "verify.sh: AGENTDOCKER_CAMPAIGN_LEASE names $named, which is not an exclusive lease on task:local-cargo-campaign (it lapsed, was released, or is a lease on something else); not starting cargo. Unset it to have this run take the slot itself." >&2
      campaign_holders >&2
      exit 75
    fi
    if ! output="$(campaign_cli renew "$named" ${campaign_as[@]+"${campaign_as[@]}"} --ttl "$ttl" 2>&1)"; then
      echo "verify.sh: AGENTDOCKER_CAMPAIGN_LEASE names $named, which this agent does not hold (it lapsed, was released, or is another agent's); not starting cargo. Unset it to have this run take the slot itself." >&2
      echo "$output" >&2
      campaign_holders >&2
      exit 75
    fi
    renewing="$named"
    echo "verify.sh: running inside the caller's own hold of task:local-cargo-campaign ($named); renewed, not released here" >&2
  else
    # The ids on the resource before asking. They matter only for a plain
    # claim, which an agent that already holds the slot has answered with
    # the lease it holds: one that was there before is not this run's to
    # release.
    local before
    before="$(campaign_holders | awk '{print $1}')"
    # A fresh lease where the installed CLI knows the word; the daemon is
    # asked by the claim itself, which refuses, with nothing claimed, when
    # the running daemon is older than the CLI.
    campaign_fresh=()
    if campaign_cli claim --help 2>/dev/null | grep -q -e '--fresh'; then
      campaign_fresh=(--fresh)
    fi
    if ! campaign_claim "$ttl" "$mode"; then
      output="$campaign_claimed"
      case "$output" in
        *"give --as"*|*"specify the sender"*|*"--as <AGENT>"*|*"no agent matches"*)
          # Nobody to claim as: this run becomes an agent of its own for as
          # long as it lasts, and holds the lease itself. A daemon that will
          # not have it is a daemon that will not have this run.
          local registered
          if ! registered="$(campaign_cli register --name "verify-$$" --runtime custom \
              --pid "$$" --workdir "$PWD" --label campaign=verify.sh 2>&1)"; then
            echo "verify.sh: cannot tell which agent this is and could not register as one (${registered%%$'\n'*}); not starting cargo unheld (if the lease is yours through other means, run with AGENTDOCKER_CAMPAIGN_LEASE=off)." >&2
            campaign_holders >&2
            exit 75
          fi
          campaign_agent="$registered"
          campaign_transient="$campaign_agent"
          echo "verify.sh: registered as verify-$$ ($campaign_agent) for this run" >&2
          campaign_as=(--as "$campaign_agent")
          if ! campaign_claim "$ttl" "$mode"; then
            echo "verify.sh: task:local-cargo-campaign is held by another campaign; not starting cargo on top of it." >&2
            echo "$campaign_claimed" >&2
            campaign_holders >&2
            exit 75
          fi ;;
        *"already held by this agent"*)
          echo "verify.sh: task:local-cargo-campaign is held by another run of this same agent; not starting cargo beside it. If that hold is this run's own, name it: AGENTDOCKER_CAMPAIGN_LEASE=<its lease id>." >&2
          echo "$output" >&2
          campaign_holders >&2
          exit 75 ;;
        *)
          echo "verify.sh: task:local-cargo-campaign is held by another campaign; not starting cargo on top of it." >&2
          echo "$output" >&2
          campaign_holders >&2
          exit 75 ;;
      esac
    fi
    output="$campaign_claimed"
    renewing="$output"
    if [ ${#campaign_fresh[@]} -eq 0 ] && grep -qx "$output" <<<"$before"; then
      # A plain claim, answered with a lease that was already there: the
      # caller's own, as far as an older CLI or daemon can say.
      echo "verify.sh: task:local-cargo-campaign was already yours ($output); renewed, not released here" >&2
    else
      campaign_lease="$output"
      echo "verify.sh: holding task:local-cargo-campaign ($campaign_lease) for this $mode run" >&2
    fi
  fi
  # Renewed at a third of the TTL, so a long run never lets it lapse under
  # a running cargo. A renewal that fails means the slot is somebody
  # else's now: the helper records the loss and ends the step in flight
  # with everything it started, and the run stops at that step, or
  # before its next, through `step`. The helper holds none of this
  # shell's descriptors and takes its sleep down with it, so nothing
  # waits on it.
  local every="${AGENTDOCKER_CAMPAIGN_RENEW_SECS:-$((ttl / 3))}"
  (
    trap 'kill "$nap" 2>/dev/null; exit 0' TERM
    while :; do
      sleep "$every" & nap=$!
      wait "$nap" || exit 0
      if ! campaign_cli renew "$renewing" ${campaign_as[@]+"${campaign_as[@]}"} --ttl "$ttl" >/dev/null 2>&1; then
        # The loss is written down, so the run sees it before its next
        # step whatever is running now; the step in flight, if any, is
        # ended with everything it started.
        touch "$campaign_dir/lost"
        if child="$(cat "$campaign_dir/step" 2>/dev/null)" && [ -n "$child" ]; then
          campaign_kill_tree "$child"
        fi
        exit 0
      fi
    done
  ) >/dev/null 2>&1 </dev/null &
  campaign_renew_pid=$!
}
# What the caches weigh after a run, and which inactive worktrees' caches
# could go (`build_storage.py --prune` removes them; this never does).
storage_report() {
  python3 scripts/build_storage.py --prune --dry-run </dev/null >&2 \
    || echo "verify.sh: the cache report is unavailable; python3 scripts/build_storage.py --prune --dry-run says why" >&2
}
campaign_end() {
  record_run "$1"
  [ -n "$campaign_ran" ] && storage_report
  campaign_ran=""
  if [ -n "$campaign_renew_pid" ]; then
    # After a loss the helper is ending the step's tree: let it finish
    # (bounded) before the lease goes, so nothing of this run outlives
    # the slot; otherwise it is just asleep, and goes now.
    local tries=0
    while [ -e "$campaign_dir/lost" ] && [ "$tries" -lt 80 ] && kill -0 "$campaign_renew_pid" 2>/dev/null; do
      tries=$((tries + 1))
      sleep 0.1
    done
    kill "$campaign_renew_pid" 2>/dev/null || true
  fi
  local as=()
  [ -n "$campaign_agent" ] && as=(--as "$campaign_agent")
  if [ -n "$campaign_lease" ]; then
    campaign_cli release "$campaign_lease" ${as[@]+"${as[@]}"} \
      --summary "scripts/verify.sh finished (exit $1)" >/dev/null 2>&1 || true
  fi
  if [ -n "$campaign_transient" ]; then
    campaign_cli deregister --as "$campaign_transient" >/dev/null 2>&1 || true
  fi
  rm -rf "$campaign_dir"
  # Done once: a mode's own finisher calls this before it exits, and the
  # EXIT trap must not release or deregister a second time.
  campaign_lease="" campaign_transient="" campaign_renew_pid=""
}
# This campaign's own process tree — the step child and whatever it
# started (cargo's rustc, a linker, a test binary), never a process this
# run did not start — listed from the leaves.
campaign_tree() {
  local pid="$1" child
  for child in $(pgrep -P "$pid" 2>/dev/null); do
    campaign_tree "$child"
  done
  echo "$pid"
}
# End that tree: TERM to every member, a few seconds for them to go, then
# KILL for whatever ignored it.
campaign_kill_tree() {
  local pids pid alive tries=0
  pids="$(campaign_tree "$1")"
  for pid in $pids; do kill -TERM "$pid" 2>/dev/null || true; done
  while [ "$tries" -lt 50 ]; do
    alive=""
    for pid in $pids; do kill -0 "$pid" 2>/dev/null && alive="$alive $pid"; done
    [ -z "$alive" ] && return 0
    tries=$((tries + 1))
    sleep 0.1
  done
  for pid in $alive; do kill -KILL "$pid" 2>/dev/null || true; done
}
# One step of the run. Standard input is closed (`</dev/null`) so any
# unexpected prompt fails at once with its text in the log rather than
# waiting on a terminal nobody watches. A lost slot is a failure here —
# before the step, so nothing starts on another's campaign, and after it,
# so a step the helper ended reads as the loss it was — with the step's
# pid on record meanwhile for the helper to end.
step() {
  if [ -e "$campaign_dir/lost" ]; then
    echo "verify.sh: the build slot was lost; not starting: $*" >&2
    return 75
  fi
  campaign_ran=1
  # Keep the real home for the lease and gate record only. A test that
  # forgets its own AGENTDOCKER_HOME must never fall back to personal state.
  # Seed the empty directory so even a writer that expects it to exist
  # (the reconnect log, for example) is caught by rmdir below.
  local -x CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
  local -x HOME="$campaign_dir/home"
  mkdir -p "$HOME/.agentdocker" || return 1
  record_step_start "$@"
  "$@" </dev/null &
  local child=$! status=0
  echo "$child" > "$campaign_dir/step"
  # A loss that landed between the check above and the pid going on
  # record is caught here, with the pid known: the child is ended now.
  if [ -e "$campaign_dir/lost" ]; then
    campaign_kill_tree "$child"
    wait "$child" 2>/dev/null || true
    rm -f "$campaign_dir/step"
    record_step_end 75
    echo "verify.sh: the build slot was lost; stopped: $*" >&2
    return 75
  fi
  wait "$child" || status=$?
  rm -f "$campaign_dir/step"
  if [ -e "$campaign_dir/lost" ]; then
    # The helper ended the child; what the child started goes too.
    campaign_kill_tree "$child"
    record_step_end 75
    echo "verify.sh: the build slot was lost during: $*" >&2
    return 75
  fi
  if ! rmdir "$HOME/.agentdocker"; then
    echo "verify.sh: a step changed the default daemon home. Give the test a private AGENTDOCKER_HOME." >&2
    # Show escaped relative names, never file contents or symlink targets.
    local entry
    while IFS= read -r -d '' entry; do
      printf 'verify.sh: unexpected entry %q\n' "${entry#"$HOME/"}" >&2
    done < <(find "$HOME/.agentdocker" -mindepth 1 -print0)
    if [ "$status" -eq 0 ]; then status=1; fi
  fi
  record_step_end "$status"
  return "$status"
}
# Each step of a recorded run, as it ran: its place, its start and end,
# its command and its status. Writing it never changes the step.
record_step_start() {
  [ -n "$record_eligible" ] || return 0
  record_step=$((record_step + 1))
  { printf 'start\t%s\t%s' "$record_step" "$(date +%s)"; printf '\t%s' "$@"; printf '\n'; } \
    >> "$campaign_dir/steps.tsv" 2>/dev/null || true
}
record_step_end() {
  [ -n "$record_eligible" ] || return 0
  printf 'end\t%s\t%s\t%s\n' "$record_step" "$(date +%s)" "$1" \
    >> "$campaign_dir/steps.tsv" 2>/dev/null || true
}
# Run a command with its standard error also copied to a file: the copy
# never changes what reaches the terminal, and the status is the
# command's own. Run as a step, so in a subshell of its own.
record_stderr() {
  local copy="$1"
  shift
  set +e +o pipefail
  exec 3>&1
  "$@" 2>&1 1>&3 3>&- | tee "$copy" >&2 2>/dev/null
  local statuses=("${PIPESTATUS[@]}")
  exec 3>&-
  return "${statuses[0]}"
}
# The Python suite, its summary kept for a recorded run's counts.
installer_suite() {
  if [ -n "$record_eligible" ]; then
    step record_stderr "$campaign_dir/installer.err" python3 -m unittest discover -s tests
  else
    step python3 -m unittest discover -s tests
  fi
}
# The run, recorded with the daemon the slot was negotiated with: once
# (a second end records nothing), bounded, before the slot goes, and never
# changing the run's status.
record_run() {
  [ -n "$record_eligible" ] || return 0
  record_eligible=""
  local args=(finish --dir "$campaign_dir" --mode "$record_mode" --exit "$1")
  if [ -n "$record_by" ]; then
    args+=(--by "$record_by")
  elif [ -z "$campaign_transient" ]; then
    # The slot was taken as a caller inferred from this process's
    # ancestry: the record asks the same way, and stays unstated if that
    # finds nobody. A temporary agent means nobody was found.
    args+=(--infer-caller)
  fi
  [ -z "$campaign_transient" ] || args+=(--runner "$campaign_transient")
  [ -z "$campaign_socket" ] || args+=(--socket "$campaign_socket")
  python3 scripts/gate_record.py "${args[@]}" </dev/null || true
}
# The tools a mode needs beyond cargo itself, looked for before the build
# slot is taken and before anything compiles: a machine without one would
# otherwise hold the slot through a whole Clippy build and stop at the
# first `cargo nextest`. A subcommand on PATH or in Cargo's own bin
# directory is found without starting Cargo; anything else is Cargo's to
# say, since it also dispatches through aliases in its configuration, so
# the subcommand is asked for its version, which builds nothing. The
# version each is pinned at is in scripts/tool_pins.txt, the one place the
# workflows and the testing standard are checked against
# (tests/test_tool_pins.py).
tool_pin() {
  [ -f scripts/tool_pins.txt ] || return 0
  awk -v tool="$1" '$1 == tool { print $2 }' scripts/tool_pins.txt
}
have_tool() {
  command -v "$1" >/dev/null 2>&1 && return 0
  [ -x "${CARGO_HOME:-$HOME/.cargo}/bin/$1" ] && return 0
  cargo "${1#cargo-}" --version >/dev/null 2>&1
}
require_tools() {
  local mode="$1" missing="" tool pin
  shift
  for tool in "$@"; do
    if [ "$tool" = nightly ]; then
      # A toolchain, not a crate: rustup's to provide, and asked of Cargo
      # by its version, which builds nothing.
      cargo +nightly --version >/dev/null 2>&1 && continue
      echo "verify.sh $mode: the nightly toolchain is not installed; install it with: rustup toolchain install nightly --profile minimal" >&2
      missing=1
      continue
    fi
    have_tool "$tool" && continue
    pin="$(tool_pin "$tool")"
    echo "verify.sh $mode: $tool is not installed; install it with: cargo install --locked $tool${pin:+ --version $pin}" >&2
    missing=1
  done
  if [ -n "$missing" ]; then
    echo "verify.sh $mode: nothing was built and the build slot was not taken; docs/TESTING-AND-BENCHMARKS.md lists what a machine needs" >&2
    exit 69
  fi
}
trap 'campaign_end $?' EXIT
case "${1:-check}" in
  check|quick|test) require_tools "${1:-check}" cargo-nextest ;;
  coverage) require_tools coverage cargo-nextest cargo-llvm-cov ;;
  fuzz) require_tools fuzz cargo-fuzz nightly ;;
esac
campaign_start "${1:-check}"
# A gate run is recorded only when it negotiated the slot with the
# person's daemon (`on`, or a named lease): a nested, CI, private-home or
# daemon-less run is not, and neither is any other mode.
record_mode="${1:-check}"
case "$record_mode" in
  check|quick|test)
    if [ -n "$campaign_renew_pid" ] && [ -f scripts/gate_record.py ] \
        && python3 scripts/gate_record.py start --dir "$campaign_dir" </dev/null; then
      record_eligible=1
      # The run's own nextest store, so its report is its own. Without it
      # the checked-in policy runs as it is and no counts are recorded.
      if python3 scripts/gate_record.py nextest-config --dir "$campaign_dir" </dev/null; then
        nextest_config=(--config-file "$campaign_dir/nextest.toml")
      fi
    fi ;;
esac
# The fuzz workspace has a lockfile of its own, outside the workspace the
# other steps resolve, so a dependency added to a crate it builds leaves
# it stale with nothing here to notice. Resolving it locked takes a moment
# and compiles nothing; it runs whatever the change touched, since the
# package selection knows nothing of fuzz/.
fuzz_lock_current() {
  # Its answer is the fuzz workspace's dependency graph: a quick run's
  # selection reads it to tell whether a change reaches the fuzz targets.
  step cargo metadata --locked --manifest-path fuzz/Cargo.toml --format-version 1 > "$campaign_dir/fuzz-metadata.json"
}
# The fuzz targets are outside the workspace, so nothing else compiles them
# before a merge. A check on the stable toolchain needs neither nightly nor
# cargo-fuzz; the scheduled campaign still builds them with both.
fuzz_build() {
  step cargo check --locked --manifest-path fuzz/Cargo.toml --bins
}
# Run the touched packages' nextest filterset before the rest of the
# workspace, inside one `step` so a lost build slot ends whichever half is
# in flight and the recorded run keeps one `nextest` step. Both halves pass
# `--workspace` so Cargo resolver 3 unifies features identically to CI's
# single pass, and `--no-tests=pass` prevents a package subset with zero
# nextest tests from failing with nextest's default exit 4.
check_nextest_split() {
  local touched_cfg=()
  if [ -n "$record_eligible" ] && [ -f "$campaign_dir/nextest-touched.toml" ]; then
    touched_cfg=(--config-file "$campaign_dir/nextest-touched.toml")
  fi
  cargo nextest run --locked --workspace --profile ci --no-tests=pass \
    -E "$check_touched_filter" ${touched_cfg[@]+"${touched_cfg[@]}"} || return $?
  if [ -e "$campaign_dir/lost" ]; then
    return 75
  fi
  cargo nextest run --locked --workspace --profile ci --no-tests=pass \
    -E "not ($check_touched_filter)" ${nextest_config[@]+"${nextest_config[@]}"}
}
check_nextest() {
  local base="$1" touched_err=""
  check_touched_filter=""
  if [ -n "$base" ] && [ ! -e "$campaign_dir/lost" ] && [ -f scripts/touched_crates.py ]; then
    if ! touched_err="$(python3 scripts/touched_crates.py --base "$base" \
        --output "$campaign_dir/check-packages" \
        --filterset-output "$campaign_dir/check-filterset" 2>&1)"; then
      echo "verify.sh check: could not partition touched packages (${touched_err%%$'\n'*}); running workspace nextest as one pass" >&2
    else
      check_touched_filter="$(cat "$campaign_dir/check-filterset" 2>/dev/null || true)"
    fi
  fi
  if [ -n "$check_touched_filter" ]; then
    if [ -n "$record_eligible" ]; then
      : > "$campaign_dir/nextest-split"
      if [ "${#nextest_config[@]}" -gt 0 ]; then
        python3 scripts/gate_record.py nextest-config --dir "$campaign_dir" --name nextest-touched </dev/null || true
      fi
    fi
    step check_nextest_split
  else
    step cargo nextest run --locked --workspace --profile ci ${nextest_config[@]+"${nextest_config[@]}"}
  fi
}

case "${1:-check}" in
  check)
    # The documentation is part of what is verified: the index is complete,
    # links resolve, the verification index is current, and a code change
    # against main came with a documentation change or a commit saying why.
    # Cheapest steps run first: every step that needs no Cargo build runs
    # before the first compile, so a failure stops before anything builds.
    base=""
    if base="$(git merge-base HEAD origin/main 2>/dev/null)"; then
      step python3 scripts/docs_check.py --base "$base"
    else
      base=""
      step python3 scripts/docs_check.py
    fi
    step cargo fmt --all --check
    fuzz_lock_current
    installer_suite
    fuzz_build
    step cargo clippy --locked --workspace --all-targets -- -D warnings
    check_nextest "$base"
    step cargo test --locked --workspace --doc
    ;;
  quick)
    # The short gate for a change on a branch that has already passed
    # `check` once: documentation checks, formatting, fuzz lockfile,
    # selection and the Python suite before any Cargo compile, then strict
    # Clippy, nextest and doctests on the packages the change touches and
    # every package that depends on them (the whole workspace when a file
    # every package depends on changed, nothing when no package did). CI
    # remains the full check for the pushed head.
    if base="$(git merge-base HEAD origin/main 2>/dev/null)"; then
      step python3 scripts/docs_check.py --base "$base"
    elif git rev-parse --verify --quiet origin/main >/dev/null; then
      # A shallow clone has the ref but not the history behind it; measured
      # against one commit, the gate would miss the branch's earlier changes.
      echo "verify.sh quick: HEAD has no merge base with origin/main (a shallow clone?); fetch the history (git fetch --unshallow origin main) and run again" >&2
      exit 1
    else
      base=HEAD~1
      step python3 scripts/docs_check.py
    fi
    step cargo fmt --all --check
    fuzz_lock_current
    # What this quick run measures against, as a full commit.
    if [ -n "$record_eligible" ]; then
      git rev-parse --verify --quiet "$base^{commit}" > "$campaign_dir/base" 2>/dev/null || true
    fi
    # The selection is a checked step of its own: a Git or Cargo failure
    # stops the run, and only a successful empty answer means nothing to test.
    step python3 scripts/touched_crates.py --base "$base" --output "$campaign_dir/packages" \
      --doc-output "$campaign_dir/doc-packages" \
      --fuzz-metadata "$campaign_dir/fuzz-metadata.json" --fuzz-output "$campaign_dir/fuzz"
    installer_suite
    # The fuzz targets, when the change reaches them; a missing answer
    # compiles them rather than skip them.
    if [ "$(cat "$campaign_dir/fuzz" 2>/dev/null)" != false ]; then
      fuzz_build
    fi
    selectors=()
    while IFS= read -r line; do [ -n "$line" ] && selectors+=("$line"); done < "$campaign_dir/packages"
    # Only a library has doctests, and Cargo refuses `--doc` for a selection
    # with none, so the doctest step takes the selected packages that have
    # one: none at all for a change to the CLI alone.
    doc_selectors=()
    while IFS= read -r line; do [ -n "$line" ] && doc_selectors+=("$line"); done < "$campaign_dir/doc-packages"
    if [ "${#selectors[@]}" -eq 0 ]; then
      echo "verify.sh quick: no workspace package changed since ${base:0:12}; no workspace Cargo build, Clippy or tests run" >&2
    else
      step cargo clippy --locked "${selectors[@]}" --all-targets -- -D warnings
      step cargo nextest run --locked "${selectors[@]}" --profile ci ${nextest_config[@]+"${nextest_config[@]}"}
      if [ "${#doc_selectors[@]}" -eq 0 ]; then
        echo "verify.sh quick: no selected package has a library target, so there are no doctests to run" >&2
      else
        step cargo test --locked "${doc_selectors[@]}" --doc
      fi
    fi
    ;;
  package)
    # What a release needs beyond `check`: every crate packages, and the
    # workspace builds in the release profile. CI runs it on every pull
    # request; locally it is for a packaging or release change.
    step cargo package --locked --workspace --no-verify --allow-dirty
    step cargo build --locked --workspace --release
    ;;
  test)
    step cargo nextest run --locked --workspace --profile ci ${nextest_config[@]+"${nextest_config[@]}"}
    step cargo test --locked --workspace --doc
    ;;
  coverage)
    mkdir -p artifacts
    step cargo llvm-cov nextest --locked --workspace --profile ci --lcov --output-path artifacts/coverage.lcov
    ;;
  bench)
    mkdir -p artifacts
    # Criterion cache metadata alone is not a valid comparison baseline. Keep
    # each campaign's complete samples with its source manifest and artifacts.
    export CRITERION_HOME="$(mktemp -d "$PWD/artifacts/criterion.XXXXXX")"
    python3 scripts/benchmark_manifest.py > artifacts/benchmark-manifest.json
    # A failed workload still needs a matching final manifest. Remove stale
    # outcomes so an interrupted campaign cannot appear to have run them.
    rm -f artifacts/benchmark-manifest-after.json artifacts/benchmark-binaries{,-after}.json artifacts/socket-{shared,disjoint}-{1,10,100}.{json,log}
    : > artifacts/benchmark-status.tsv
    benchmark_executable() {
      python3 - "$1" "$2" <<'PY'
import json, pathlib, sys
messages = [json.loads(line) for line in pathlib.Path(sys.argv[1]).read_text().splitlines()]
paths = {m['executable'] for m in messages if m.get('reason') == 'compiler-artifact'
         and m.get('target', {}).get('name') == sys.argv[2] and m.get('executable')}
if len(paths) != 1:
    raise SystemExit('expected one Cargo executable for ' + sys.argv[2])
path = pathlib.Path(paths.pop()).resolve(strict=True)
if not path.is_file():
    raise SystemExit('Cargo executable is not a file')
print(path)
PY
    }
    benchmark_binaries() {
      python3 - "$bench_daemon" "$bench_workload" <<'PY'
import hashlib, json, pathlib, sys
print(json.dumps([{ 'path': name, 'sha256': hashlib.sha256(pathlib.Path(name).read_bytes()).hexdigest() }
                  for name in sys.argv[1:]], indent=2))
PY
    }
    finish_bench() {
      bench_exit=$?
      trap - EXIT
      python3 scripts/benchmark_manifest.py > artifacts/benchmark-manifest-after.json || bench_exit=1
      python3 -c 'import json; a=json.load(open("artifacts/benchmark-manifest.json")); b=json.load(open("artifacts/benchmark-manifest-after.json")); assert a == b, "source or environment changed during benchmarks"' || bench_exit=1
      if [[ -f artifacts/benchmark-binaries.json ]]; then
        benchmark_binaries > artifacts/benchmark-binaries-after.json || bench_exit=1
        cmp -s artifacts/benchmark-binaries.json artifacts/benchmark-binaries-after.json || { echo 'benchmark binaries changed during workloads' >&2; bench_exit=1; }
      fi
      # This finisher took over the EXIT trap: the campaign ends here too.
      campaign_end "$bench_exit"
      exit "$bench_exit"
    }
    trap finish_bench EXIT
    step cargo bench --locked -p agentdocker-core --bench leases -- --noplot 2>&1 | tee artifacts/criterion-leases.txt
    step cargo bench --locked -p agentdocker-host --bench fingerprint -- --noplot 2>&1 | tee artifacts/criterion-fingerprint.txt
    step cargo build --locked --release -p agentdocker --bin agentdocker --message-format=json-render-diagnostics > artifacts/benchmark-agentd-build.jsonl
    step cargo build --locked --release -p agentd --example socket_load --message-format=json-render-diagnostics > artifacts/benchmark-socket-build.jsonl
    # Cargo may use a custom target directory or a configured target triple.
    # Run the artifacts Cargo actually emitted, never a stale ./target binary.
    bench_cli="$(benchmark_executable artifacts/benchmark-agentd-build.jsonl agentdocker)"
    # The daemon is agentdocker invoked as agentd: run it under that name, a
    # hard link beside the build that replaces any agentd an older build left.
    bench_daemon="$(dirname "$bench_cli")/agentd"
    ln -f "$bench_cli" "$bench_daemon"
    bench_workload="$(benchmark_executable artifacts/benchmark-socket-build.jsonl socket_load)"
    benchmark_binaries > artifacts/benchmark-binaries.json
    bench_status=0
    for clients in 1 10 100; do
      for workload in shared disjoint; do
        workload_status=0
        # A workload is a step too: a lost slot ends the one in flight and
        # refuses the rest, each recorded as the 75 it was.
        step "$bench_workload" "$bench_daemon" "$clients" 100 "$workload" > "artifacts/socket-${workload}-${clients}.json" 2> "artifacts/socket-${workload}-${clients}.log" || workload_status=$?
        printf '%s\t%s\t%s\n' "$workload" "$clients" "$workload_status" >> artifacts/benchmark-status.tsv
        if (( workload_status != 0 )); then
          bench_status=1
          cat "artifacts/socket-${workload}-${clients}.log" >&2
        fi
        # A lost slot ends the campaign, not just this workload: the
        # finisher still records what ran, and nothing more starts.
        if (( workload_status == 75 )) && [ -e "$campaign_dir/lost" ]; then
          echo "verify.sh: the build slot was lost; the remaining workloads do not run" >&2
          break 2
        fi
      done
    done
    exit "$bench_status"
    ;;
  fuzz)
    seconds="${FUZZ_SECONDS:-60}"
    [[ "$seconds" =~ ^[0-9]+$ ]] && (( seconds > 0 && seconds <= 3600 )) || { echo 'FUZZ_SECONDS must be 1–3600' >&2; exit 2; }
    mkdir -p artifacts
    # cargo-fuzz does not expose --locked. Refuse a stale lock before the
    # campaign and verify every tracked source byte again even on failure.
    step cargo +nightly metadata --locked --manifest-path fuzz/Cargo.toml --format-version 1 > /dev/null
    python3 scripts/benchmark_manifest.py fuzz "$seconds" > artifacts/fuzz-manifest.json
    # A single disposable root belongs to this campaign, including the
    # token-filter database. Abort/crash inputs remain in fuzz/artifacts/.
    fuzz_fixture_root="$(mktemp -d /tmp/ad-fuzz.XXXXXX)"
    export AGENTDOCKER_FUZZ_ROOT="$fuzz_fixture_root"
    finish_fuzz() {
      fuzz_status=$?
      trap - EXIT
      python3 scripts/benchmark_manifest.py fuzz "$seconds" > artifacts/fuzz-manifest-after.json || fuzz_status=1
      python3 -c 'import json; a=json.load(open("artifacts/fuzz-manifest.json")); b=json.load(open("artifacts/fuzz-manifest-after.json")); assert a == b, "source, lockfile or toolchain changed during fuzzing"' || fuzz_status=1
      rm -rf -- "$fuzz_fixture_root" || fuzz_status=1
      # This finisher took over the EXIT trap: the campaign ends here too.
      campaign_end "$fuzz_status"
      exit "$fuzz_status"
    }
    trap finish_fuzz EXIT
    for target in protocol resource-keys engine-metadata token-filter; do
      mkdir -p "fuzz/corpus/$target"
      if [[ -d "fuzz/seeds/$target" ]]; then
        cp "fuzz/seeds/$target/"* "fuzz/corpus/$target/"
      fi
      max_len=65536
      [[ "$target" != resource-keys ]] || max_len=4096
      step cargo +nightly fuzz run "$target" -- -max_total_time="$seconds" -max_len="$max_len" -timeout=10 -rss_limit_mb=1024 -print_final_stats=1 -verbosity=0 2>&1 | tee "artifacts/fuzz-$target.log"
    done
    ;;
  *) echo 'usage: bash scripts/verify.sh [check|quick|package|test|coverage|bench|fuzz]' >&2; exit 2 ;;
esac
# A recorded mode that reached here ran every step it was to run.
if [ -n "$record_eligible" ]; then
  : > "$campaign_dir/completed" 2>/dev/null || true
fi
