"""verify.sh takes the machine's build-slot lease for the run: as the session
when the daemon knows it, as a transient agent of its own otherwise, never
unheld while somebody else holds it, renewed while the run lasts, and with
the managed session's variables kept out of the suites' environment."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

FAKE_CLI = r'''#!/usr/bin/env python3
"""A stand-in agentdocker: records every call, answers by scenario."""
import os, sys
log = os.environ["FAKE_LOG"]; mode = os.environ["FAKE_MODE"]
args = sys.argv[1:]
with open(log, "a") as f: f.write(" ".join(args) + "\n")
cmd = args[0] if args else ""
def held_rows():
    head = "LEASE ID  RESOURCE  HOLDER  MODE  EXPIRES  NOTE\n"
    if mode in ("held", "held-then-conflict"):
        return head + "other001  task:local-cargo-campaign  somebody  exclusive  in 20m\n"
    if mode in ("preheld", "own-held"):
        return head + "lease-known  task:local-cargo-campaign  abc  exclusive  in 20m\n"
    if mode == "two-slots":
        return (
            head
            + "other001  task:local-cargo-campaign  somebody  exclusive  in 20m\n"
            + "lease-slot-2  task:local-cargo-campaign  abc  exclusive  in 20m\n"
        )
    if mode == "own-shared":
        return head + "lease-known  task:local-cargo-campaign  abc  shared  in 20m\n"
    return head
if cmd == "ping": sys.exit(0)
if cmd == "leases": sys.stdout.write(held_rows()); sys.exit(0)
if cmd == "register":
    if mode == "register-fails": sys.stderr.write("Error: the project is paused (paused)\n"); sys.exit(4)
    print("transient-id"); sys.exit(0)
if cmd == "renew" and os.environ.get("FAKE_RENEW_REFUSED"):
    sys.stderr.write("Error: lease " + args[1] + " belongs to somebody, not abc (forbidden)\n"); sys.exit(5)
if cmd == "renew":
    # In the scenarios that name a lease, only the one held can be renewed.
    if mode == "own-held" and args[1] != "lease-known":
        sys.stderr.write("Error: lease " + args[1] + " not found (not_found)\n"); sys.exit(4)
    marker = os.environ.get("FAKE_RENEW_AFTER")
    if mode == "renew-fails" and (not marker or os.path.exists(marker)):
        sys.stderr.write("Error: no such lease (not_found)\n"); sys.exit(4)
    sys.exit(0)
if cmd in ("release", "deregister"): sys.exit(0)
if cmd == "claim" and "--help" in args:
    # A CLI that knows a fresh claim says so in its help; an older one does not.
    print("Usage: agentdocker claim [OPTIONS] <RESOURCE>" + ("\n      --fresh  Only a new lease will do" if os.environ.get("FAKE_FRESH") else ""))
    sys.exit(0)
if cmd == "claim":
    has_as = "--as" in args
    if "--fresh" in args and os.environ.get("FAKE_OLD_DAEMON"):
        # The CLI asks the daemon before a fresh claim; an older one is refused there.
        sys.stderr.write("Error: the running daemon does not know a fresh claim: it is older than this command and would renew a lease you already hold instead. Nothing was claimed.\n"); sys.exit(1)
    if mode == "own-held":
        if "--fresh" in args:
            sys.stderr.write("Error: task:local-cargo-campaign is already held by this agent (lease lease-known): a fresh claim waits for it to be released (conflict)\n"); sys.exit(3)
        print("lease-known"); sys.exit(0)
    if mode in ("known", "preheld", "renew-fails"): print("lease-known"); sys.exit(0)
    if mode == "two-slots": print("lease-slot-2"); sys.exit(0)
    if mode == "register-fails":
        sys.stderr.write("Error: give --as\n"); sys.exit(2)
    if mode == "anonymous":
        if has_as: print("lease-transient"); sys.exit(0)
        sys.stderr.write("Error: cannot tell which agent this is; give --as\n"); sys.exit(2)
    if mode == "held":
        sys.stderr.write("Error: task:local-cargo-campaign is held by somebody (conflict)\n"); sys.exit(3)
    if mode == "held-then-conflict":
        if has_as:
            sys.stderr.write("Error: held by somebody (conflict)\n"); sys.exit(3)
        sys.stderr.write("Error: give --as\n"); sys.exit(2)
sys.stderr.write("unexpected " + " ".join(args) + "\n"); sys.exit(9)
'''


class VerifyCampaign(unittest.TestCase):
    def run_verify(self, mode, environment, cargo_sleep=0.0):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder).resolve()
            (root / "scripts").mkdir()
            shutil.copy2(Path(__file__).parents[1] / "scripts/verify.sh", root / "scripts/verify.sh")
            (root / "scripts/build_storage.py").write_text("print('{}')\n")
            binary = root / "bin"; binary.mkdir()
            cli = binary / "agentdocker"; cli.write_text(FAKE_CLI); cli.chmod(0o700)
            log = root / "calls.log"; seen = root / "cargo-env.log"
            cargo = binary / "cargo"
            # The stand-in cargo notes its environment, then works for a
            # while with a helper of its own, as cargo does with rustc,
            # so a stopped step must take its helper down too.
            cargo.write_text(
                "#!/bin/sh\n"
                "env | grep '^AGENTDOCKER_' >> \"$CARGO_ENV_LOG\" || true\n"
                "echo step >> \"$CARGO_ENV_LOG.steps\"\n"
                f"[ -n \"$CARGO_FAIL\" ] && exit \"$CARGO_FAIL\"\n"
                f"sleep {cargo_sleep + 30} >/dev/null 2>&1 </dev/null & a=$!\n"
                # One helper that ignores TERM, as a stuck test binary might.
                f"sh -c 'trap \"\" TERM; sleep {cargo_sleep + 30}' >/dev/null 2>&1 </dev/null & b=$!\n"
                "echo $a $b >> \"$CARGO_ENV_LOG.helpers\"\n"
                f"sleep {cargo_sleep}\n"
                "kill -9 $a $b 2>/dev/null; exit 0\n")
            cargo.chmod(0o700)
            # The run looks for the tools its mode needs before anything else.
            nextest = binary / "cargo-nextest"; nextest.write_text("#!/bin/sh\n"); nextest.chmod(0o700)
            (root / "scripts/benchmark_manifest.py").write_text('print(\'{"source":"fixture"}\')\n')
            env = {k: v for k, v in os.environ.items() if not k.startswith("AGENTDOCKER_") and k != "CI"}
            env.update(environment)
            env.update(PATH=str(binary) + os.pathsep + os.environ["PATH"], FAKE_LOG=str(log),
                       FAKE_MODE=mode, CARGO_ENV_LOG=str(seen), HOME=str(root),
                       CARGO_FAIL=environment.pop("CARGO_FAIL", ""))
            result = subprocess.run(["bash", "scripts/verify.sh", environment.pop("VERIFY_MODE", "test")],
                                    cwd=root, env=env, capture_output=True, text=True, timeout=30)
            calls = log.read_text().splitlines() if log.exists() else []
            cargo_env = seen.read_text() if seen.exists() else ""
            steps = Path(str(seen) + ".steps")
            helpers = Path(str(seen) + ".helpers")
            self.steps = len(steps.read_text().splitlines()) if steps.exists() else 0
            self.helpers = [int(pid) for pid in helpers.read_text().split()] if helpers.exists() else []
            return result, calls, cargo_env

    def test_a_known_session_claims_as_itself_and_the_suites_see_none_of_its_variables(self):
        result, calls, cargo_env = self.run_verify("known", {
            "AGENTDOCKER_AGENT_ID": "abc", "AGENTDOCKER_SOCKET": "/tmp/s.sock",
            "AGENTDOCKER_AGENT_NAME": "me", "AGENTDOCKER_CLAUDE_CHANNEL_INPUT": "1"})
        self.assertEqual(result.returncode, 0, result.stderr)
        # The first `claim` call only asks the CLI whether it knows `--fresh`.
        claim = next(c for c in calls if c.startswith("claim task:"))
        self.assertIn("--as abc", claim)
        self.assertIn("--socket /tmp/s.sock", claim)
        self.assertIn("release lease-known --as abc", " ".join(calls))
        self.assertNotIn("register", " ".join(calls))
        self.assertNotIn("AGENTDOCKER_AGENT_ID", cargo_env)
        self.assertNotIn("AGENTDOCKER_SOCKET", cargo_env)
        self.assertNotIn("AGENTDOCKER_CLAUDE_CHANNEL_INPUT", cargo_env)
        self.assertIn("AGENTDOCKER_CAMPAIGN_LEASE=off", cargo_env, "nested runs inherit the decision")

    def test_an_unnamed_run_registers_itself_holds_and_ends_its_agent(self):
        result, calls, _ = self.run_verify("anonymous", {})
        self.assertEqual(result.returncode, 0, result.stderr)
        joined = "\n".join(calls)
        self.assertIn("register --name verify-", joined)
        self.assertIn("claim task:local-cargo-campaign --as transient-id", joined)
        self.assertIn("release lease-transient --as transient-id", joined)
        self.assertIn("deregister --as transient-id", joined)
        self.assertLess(joined.index("release lease-transient"), joined.index("deregister"))

    def test_a_held_slot_stops_the_run_before_cargo(self):
        for mode in ("held", "held-then-conflict"):
            result, calls, cargo_env = self.run_verify(mode, {"AGENTDOCKER_AGENT_ID": "abc"} if mode == "held" else {})
            self.assertEqual(result.returncode, 75, f"{mode}: {result.stderr}")
            self.assertIn("held by another campaign", result.stderr)
            self.assertEqual(cargo_env, "", f"{mode}: cargo ran")
            if mode == "held-then-conflict":
                self.assertIn("deregister --as transient-id", "\n".join(calls), "the transient agent is ended")

    def test_a_run_the_daemon_will_not_have_does_not_run(self):
        result, calls, cargo_env = self.run_verify("register-fails", {})
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertIn("could not register as one", result.stderr)
        self.assertEqual(cargo_env, "", "cargo ran unheld")
        self.assertNotIn("release", "\n".join(calls))

    def test_the_off_switch_still_keeps_the_session_out_of_the_suites(self):
        home = os.path.join(os.environ.get("HOME", "/nonexistent"), ".agentdocker")
        result, calls, cargo_env = self.run_verify("known", {
            "AGENTDOCKER_CAMPAIGN_LEASE": "off", "AGENTDOCKER_HOME": home,
            "AGENTDOCKER_AGENT_ID": "abc", "AGENTDOCKER_SOCKET": "/tmp/s.sock"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, [])
        for name in ("AGENTDOCKER_HOME", "AGENTDOCKER_AGENT_ID", "AGENTDOCKER_SOCKET"):
            self.assertNotIn(name, cargo_env)

    def test_a_lease_the_caller_already_held_is_renewed_and_never_released(self):
        result, calls, _ = self.run_verify("preheld", {
            "AGENTDOCKER_AGENT_ID": "abc", "AGENTDOCKER_CAMPAIGN_RENEW_SECS": "1"}, cargo_sleep=1.5)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("already yours", result.stderr)
        joined = "\n".join(calls)
        self.assertIn("renew lease-known --as abc", joined)
        self.assertNotIn("release", joined)
        self.assertEqual(self.steps, 2)

    def test_the_slot_is_claimed_fresh_where_the_cli_knows_how(self):
        # One build at a time, whoever the builders claim as: the claim
        # says a lease this agent already holds does not count.
        result, calls, _ = self.run_verify("known", {"AGENTDOCKER_AGENT_ID": "abc", "FAKE_FRESH": "1"})
        self.assertEqual(result.returncode, 0, result.stderr)
        claim = next(c for c in calls if c.startswith("claim task:"))
        self.assertIn("--fresh", claim)
        self.assertIn("release lease-known --as abc", "\n".join(calls))
        # An older CLI is asked as before.
        result, calls, _ = self.run_verify("known", {"AGENTDOCKER_AGENT_ID": "abc"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("--fresh", next(c for c in calls if c.startswith("claim task:")))

    def test_another_run_of_the_same_agent_holds_the_slot_and_this_one_does_not_build(self):
        result, calls, cargo_env = self.run_verify("own-held", {"AGENTDOCKER_AGENT_ID": "abc", "FAKE_FRESH": "1"})
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertIn("held by another run of this same agent", result.stderr)
        self.assertIn("AGENTDOCKER_CAMPAIGN_LEASE=<its lease id>", result.stderr)
        self.assertEqual(cargo_env, "", "cargo ran beside the other run")
        self.assertNotIn("release", "\n".join(calls), "the other run's lease is not this one's to release")

    def test_a_lease_the_caller_names_is_worked_inside_and_never_released(self):
        result, calls, cargo_env = self.run_verify("own-held", {
            "AGENTDOCKER_AGENT_ID": "abc", "FAKE_FRESH": "1", "AGENTDOCKER_CAMPAIGN_LEASE": "lease-known"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("inside the caller's own hold", result.stderr)
        joined = "\n".join(calls)
        # Renewing the named lease is the proof that it is this agent's:
        # nothing is claimed, so nothing of another worker's can be taken
        # for it, and nothing is released.
        self.assertIn("renew lease-known --as abc", joined)
        self.assertNotIn("claim", joined)
        self.assertNotIn("release", joined)
        self.assertNotEqual(cargo_env, "", "the run went on to cargo")

    def test_a_named_lease_that_is_not_held_stops_the_run_whoever_holds_the_slot_now(self):
        # The lease the caller names lapsed, and another of the agent's
        # workers has the slot (as lease-known): no claim is made that it
        # could be answered with, no cargo runs, nothing is released.
        result, calls, cargo_env = self.run_verify("own-held", {
            "AGENTDOCKER_AGENT_ID": "abc", "FAKE_FRESH": "1", "AGENTDOCKER_CAMPAIGN_LEASE": "lease-of-mine"})
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertIn("names lease-of-mine, which is not an exclusive lease on task:local-cargo-campaign", result.stderr)
        self.assertEqual(cargo_env, "")
        joined = "\n".join(calls)
        self.assertNotIn("claim", joined)
        self.assertNotIn("release", joined)
        # The slot's own exclusive lease, but another agent's: only its
        # holder can renew it, and the refusal stops the run.
        result, calls, cargo_env = self.run_verify("held", {
            "AGENTDOCKER_AGENT_ID": "abc", "FAKE_FRESH": "1", "FAKE_RENEW_REFUSED": "1",
            "AGENTDOCKER_CAMPAIGN_LEASE": "other001"})
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertIn("names other001, which this agent does not hold", result.stderr)
        self.assertEqual(cargo_env, "")
        joined = "\n".join(calls)
        self.assertIn("renew other001 --as abc", joined)
        self.assertNotIn("claim", joined)
        self.assertNotIn("release", joined)

    def test_a_named_lease_must_be_the_build_slots_own_and_exclusive(self):
        # Any lease this agent holds would renew: one on an unrelated path
        # while somebody else has the slot, or a shared hold of the slot,
        # says nothing about holding it. Neither is renewed, claimed for,
        # or built under.
        for mode, named in (("held", "lease-on-an-unrelated-path"), ("own-shared", "lease-known")):
            result, calls, cargo_env = self.run_verify(mode, {
                "AGENTDOCKER_AGENT_ID": "abc", "FAKE_FRESH": "1", "AGENTDOCKER_CAMPAIGN_LEASE": named})
            self.assertEqual(result.returncode, 75, f"{mode}: {result.stderr}")
            self.assertIn("not an exclusive lease on task:local-cargo-campaign", result.stderr)
            self.assertEqual(cargo_env, "", f"{mode}: cargo ran without the slot")
            joined = "\n".join(calls)
            for never in ("renew", "claim", "release"):
                self.assertNotIn(never, joined, f"{mode}: {never}")

    def test_a_daemon_older_than_the_cli_is_claimed_plainly_and_a_held_lease_is_kept(self):
        # The CLI knows `--fresh` and the running daemon does not: the CLI
        # refuses the fresh claim with nothing claimed, and the run falls
        # back to a plain one. The lease this agent already held is then
        # the caller's own, as before the word existed: never released.
        result, calls, cargo_env = self.run_verify("preheld", {
            "AGENTDOCKER_AGENT_ID": "abc", "FAKE_FRESH": "1", "FAKE_OLD_DAEMON": "1"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("already yours", result.stderr)
        claims = [c for c in calls if c.startswith("claim task:")]
        self.assertEqual(len(claims), 2, claims)
        self.assertIn("--fresh", claims[0])
        self.assertNotIn("--fresh", claims[1])
        self.assertNotIn("release", "\n".join(calls))
        self.assertNotEqual(cargo_env, "")
        # With nothing held before, the plain claim's lease is this run's.
        result, calls, _ = self.run_verify("known", {
            "AGENTDOCKER_AGENT_ID": "abc", "FAKE_FRESH": "1", "FAKE_OLD_DAEMON": "1"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("release lease-known --as abc", "\n".join(calls))

    def test_a_lost_slot_stops_the_run_and_its_whole_tree(self):
        # The first renewal fails at once: the step in flight is ended with
        # the helper it started, no further step starts, the run reads as
        # the loss, and the lease is still released on the way out.
        result, calls, _ = self.run_verify("renew-fails", {
            "AGENTDOCKER_AGENT_ID": "abc", "AGENTDOCKER_CAMPAIGN_RENEW_SECS": "1"}, cargo_sleep=8)
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertIn("the build slot was lost", result.stderr)
        self.assertEqual(self.steps, 1, "the first step was in flight; no second step starts")
        self.assertIn("release lease-known", "\n".join(calls), "released on the way out")
        # Both helpers are gone by the time the run has exited — the one
        # that ignored TERM was killed — and the lease went after them.
        self.assertEqual(len(self.helpers), 2)
        self.assertFalse(any(self.alive(pid) for pid in self.helpers), "a helper of the step outlived the run")

    def test_the_bench_finisher_ends_the_campaign_too(self):
        # bench and fuzz take over the EXIT trap with a finisher of their
        # own: a first-step failure there must still release the lease and
        # stop the renew helper.
        result, calls, _ = self.run_verify("known", {
            "AGENTDOCKER_AGENT_ID": "abc", "VERIFY_MODE": "bench", "CARGO_FAIL": "7",
            "AGENTDOCKER_CAMPAIGN_RENEW_SECS": "1"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("release lease-known --as abc", "\n".join(calls), "the finisher ended the campaign")

    def test_a_lost_slot_during_a_bench_workload_ends_the_campaign(self):
        # The six socket workloads are steps too: the one in flight is
        # ended, no further one starts, the status file says which ran and
        # how it ended, the finisher still runs and the lease is released.
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder).resolve()
            (root / "scripts").mkdir()
            shutil.copy2(Path(__file__).parents[1] / "scripts/verify.sh", root / "scripts/verify.sh")
            (root / "scripts/build_storage.py").write_text("print('{}')\n")
            (root / "scripts/benchmark_manifest.py").write_text('print(\'{"source":"fixture"}\')\n')
            binary = root / "bin"; binary.mkdir()
            cli = binary / "agentdocker"; cli.write_text(FAKE_CLI); cli.chmod(0o700)
            log = root / "calls.log"
            cargo = binary / "cargo"
            cargo.write_text("#!/usr/bin/env python3\nimport json, os, pathlib, sys, time\n"
                # Force setup to outlast the first renewal, reproducing the race.
                "if 'leases' in sys.argv: time.sleep(2)\n"
                "root = pathlib.Path(os.environ['CARGO_TARGET_DIR']) / 'release'\n"
                "for flag, name, path in [('--bin', 'agentdocker', root / 'agentdocker'), "
                "('--example', 'socket_load', root / 'examples/socket_load')]:\n"
                "    if flag in sys.argv:\n"
                "        print(json.dumps({'reason': 'compiler-artifact', 'target': {'name': name}, 'executable': str(path)}))\n")
            cargo.chmod(0o700)
            build = root / "build"
            target = build / "release/examples"; target.mkdir(parents=True)
            (target.parent / "agentdocker").write_text("fixture daemon")
            workload = target / "socket_load"
            workload.write_text("#!/bin/sh\nprintf '%s %s\\n' \"$2\" \"$4\" >> calls\nsleep 8\necho '{}'\n")
            workload.chmod(0o700)
            (root / "artifacts").mkdir()
            env = {k: v for k, v in os.environ.items() if not k.startswith("AGENTDOCKER_") and k != "CI"}
            env.update(PATH=str(binary) + os.pathsep + os.environ["PATH"], FAKE_LOG=str(log),
                       # Fail renewal only after the workload actually enters;
                       # compile/setup may legitimately take longer than one second.
                       FAKE_MODE="renew-fails", FAKE_RENEW_AFTER=str(root / "calls"),
                       CARGO_TARGET_DIR=str(build), HOME=str(root),
                       AGENTDOCKER_AGENT_ID="abc", AGENTDOCKER_CAMPAIGN_RENEW_SECS="1")
            result = subprocess.run(["bash", "scripts/verify.sh", "bench"], cwd=root, env=env,
                                    capture_output=True, text=True, timeout=40)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("the remaining workloads do not run", result.stderr)
            self.assertEqual((root / "calls").read_text().splitlines(), ["1 shared"], "only the first workload started")
            status = (root / "artifacts/benchmark-status.tsv").read_text()
            self.assertIn("shared\t1\t75", status)
            self.assertEqual(len(status.splitlines()), 1)
            self.assertTrue((root / "artifacts/benchmark-manifest-after.json").exists(), "the finisher ran")
            self.assertIn("release lease-known --as abc", log.read_text())

    @staticmethod
    def alive(pid):
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return False
        except PermissionError:
            return True
        return True

    def test_ci_a_private_daemon_or_off_skips_the_slot(self):
        for environment in ({"CI": "1"}, {"AGENTDOCKER_HOME": "/tmp/private-home"}, {"AGENTDOCKER_CAMPAIGN_LEASE": "off"}):
            result, calls, _ = self.run_verify("known", environment)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(calls, [], f"{environment}: the daemon was asked")

    def test_multi_slot_campaign_takes_and_releases_only_its_own_lease_beside_another_holder(self):
        # When [build] slots >= 2, another agent holds slot 1 (other001) while
        # this run takes slot 2 fresh (lease-slot-2) and releases only its own id.
        result, calls, cargo_env = self.run_verify("two-slots", {
            "AGENTDOCKER_AGENT_ID": "abc", "FAKE_FRESH": "1"})
        self.assertEqual(result.returncode, 0, result.stderr)
        joined = "\n".join(calls)
        self.assertIn("claim task:local-cargo-campaign --as abc --fresh", joined)
        self.assertIn("release lease-slot-2 --as abc", joined)
        self.assertNotIn("release other001", joined)
        self.assertNotEqual(cargo_env, "")

        # Naming our own lease id when two exclusive leases stand on
        # task:local-cargo-campaign matches only our lease and renews it without releasing.
        result, calls, cargo_env = self.run_verify("two-slots", {
            "AGENTDOCKER_AGENT_ID": "abc", "FAKE_FRESH": "1",
            "AGENTDOCKER_CAMPAIGN_LEASE": "lease-slot-2"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("inside the caller's own hold", result.stderr)
        joined = "\n".join(calls)
        self.assertIn("renew lease-slot-2 --as abc", joined)
        self.assertNotIn("claim", joined)
        self.assertNotIn("release", joined)
        self.assertNotEqual(cargo_env, "")


class VerifyOrder(unittest.TestCase):
    """Cheap steps run before any Cargo compile in both `check` and `quick`,
    stopping immediately on failure; `check` runs touched packages' nextest
    filterset before the rest over one `--workspace` build and falls back to
    a single `--workspace` pass when no proper subset applies."""

    REPO = Path(__file__).parents[1]
    COMPILING_CARGO = ("check", "clippy", "nextest", "test")

    def run_order_fixture(self, mode, changed=(), extra_env=None, prepare=None):
        import json

        with tempfile.TemporaryDirectory() as folder, tempfile.TemporaryDirectory() as aside:
            root, aside = Path(folder).resolve(), Path(aside).resolve()
            (root / "scripts").mkdir()
            for script in ("verify.sh", "touched_crates.py"):
                shutil.copy2(self.REPO / "scripts" / script, root / "scripts" / script)
            (root / "scripts/build_storage.py").write_text("print('{}')\n")
            timeline = aside / "timeline.log"
            cargo_log = aside / "cargo.log"
            (root / "scripts/docs_check.py").write_text(
                "import os, sys\n"
                "open(os.environ['TIMELINE_LOG'], 'a').write('docs\\n')\n"
                "sys.exit(int(os.environ.get('DOCS_FAIL', '0')))\n"
            )
            (root / "tests").mkdir()
            (root / "tests/test_fixture.py").write_text(
                "import os, unittest\n"
                "class Fixture(unittest.TestCase):\n"
                "    def test_step(self):\n"
                "        open(os.environ['TIMELINE_LOG'], 'a').write('installer\\n')\n"
                "        if os.environ.get('INSTALLER_FAIL'):\n"
                "            self.fail('installer failure fixture')\n"
            )
            for rel in (
                "crates/alpha/src/lib.rs",
                "crates/beta/src/lib.rs",
                "crates/gamma/src/lib.rs",
                "docs/note.md",
                "Cargo.lock",
            ):
                path = root / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("// initial\n", encoding="utf-8")

            git_env = dict(
                os.environ,
                GIT_CONFIG_GLOBAL=os.devnull,
                GIT_CONFIG_SYSTEM=os.devnull,
                GIT_CONFIG_NOSYSTEM="1",
                GIT_AUTHOR_NAME="t",
                GIT_AUTHOR_EMAIL="t@example.invalid",
                GIT_COMMITTER_NAME="t",
                GIT_COMMITTER_EMAIL="t@example.invalid",
            )

            def git(*args):
                subprocess.run(
                    ["git", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", *args],
                    cwd=root, stdin=subprocess.DEVNULL, check=True, capture_output=True, env=git_env,
                )

            git("init", "-q", "-b", "main")
            git("add", "-A")
            git("commit", "-q", "-m", "root")
            git("update-ref", "refs/remotes/origin/main", "HEAD")

            for rel in changed:
                path = root / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("// changed\n", encoding="utf-8")

            if prepare:
                prepare(root, git)

            lib = [{"kind": ["lib"], "name": "lib"}]
            workspace_meta = {
                "workspace_root": str(root),
                "workspace_members": ["alpha 0.1.0", "beta 0.1.0", "gamma 0.1.0"],
                "packages": [
                    {"id": "alpha 0.1.0", "name": "alpha", "manifest_path": str(root / "crates/alpha/Cargo.toml"),
                     "dependencies": [], "targets": lib},
                    {"id": "beta 0.1.0", "name": "beta", "manifest_path": str(root / "crates/beta/Cargo.toml"),
                     "dependencies": [], "targets": lib},
                    {"id": "gamma 0.1.0", "name": "gamma", "manifest_path": str(root / "crates/gamma/Cargo.toml"),
                     "dependencies": [], "targets": lib},
                ],
            }
            fuzz_meta = {
                "packages": [
                    {"id": "fuzz", "name": "agentdocker-fuzz", "source": None},
                    {"id": "alpha 0.1.0", "name": "alpha", "source": None},
                ],
                "resolve": {
                    "root": "fuzz",
                    "nodes": [
                        {"id": "fuzz", "deps": [{"pkg": "alpha 0.1.0"}]},
                        {"id": "alpha 0.1.0", "deps": []},
                    ],
                },
            }
            (aside / "workspace-meta.json").write_text(json.dumps(workspace_meta), encoding="utf-8")
            (aside / "fuzz-meta.json").write_text(json.dumps(fuzz_meta), encoding="utf-8")

            binary = aside / "bin"
            binary.mkdir()
            cargo = binary / "cargo"
            cargo.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, sys\n"
                "args = sys.argv[1:]\n"
                "with open(os.environ['CARGO_LOG'], 'a') as f:\n"
                "    f.write(json.dumps(args) + '\\n')\n"
                "sub = args[0] if args else ''\n"
                "label = sub\n"
                "if sub == 'metadata' and 'fuzz/Cargo.toml' in args:\n"
                "    label = 'fuzz_lock'\n"
                "    sys.stdout.write(open(os.environ['FUZZ_META']).read())\n"
                "elif sub == 'metadata':\n"
                "    label = 'selection'\n"
                "    sys.stdout.write(open(os.environ['WORKSPACE_META']).read())\n"
                "elif sub == 'check' and 'fuzz/Cargo.toml' in args:\n"
                "    label = 'fuzz_build'\n"
                "elif sub == 'nextest' and '-E' in args:\n"
                "    expr = args[args.index('-E') + 1]\n"
                "    label = 'nextest_rest' if expr.startswith('not (') else 'nextest_touched'\n"
                "elif sub == 'test' and '--doc' in args:\n"
                "    label = 'doctests'\n"
                "with open(os.environ['TIMELINE_LOG'], 'a') as f:\n"
                "    f.write(label + '\\n')\n"
                "fail = os.environ.get('CARGO_FAIL_LABEL', '')\n"
                "if fail:\n"
                "    target, code = fail.split(':', 1)\n"
                "    if target in (sub, label):\n"
                "        sys.exit(int(code))\n"
                "sys.exit(0)\n"
            )
            cargo.chmod(0o700)
            nextest = binary / "cargo-nextest"
            nextest.write_text("#!/bin/sh\n")
            nextest.chmod(0o700)

            env = {k: v for k, v in os.environ.items() if not k.startswith("AGENTDOCKER_") and k != "CI"}
            env.update(
                PATH=f"{binary}{os.pathsep}{os.environ['PATH']}",
                HOME=str(root),
                AGENTDOCKER_CAMPAIGN_LEASE="off",
                TIMELINE_LOG=str(timeline),
                CARGO_LOG=str(cargo_log),
                WORKSPACE_META=str(aside / "workspace-meta.json"),
                FUZZ_META=str(aside / "fuzz-meta.json"),
            )
            if extra_env:
                env.update(extra_env)

            result = subprocess.run(
                ["bash", "scripts/verify.sh", mode],
                cwd=root,
                env=env,
                capture_output=True,
                text=True,
                timeout=60,
            )
            events = timeline.read_text().splitlines() if timeline.exists() else []
            cargo_calls = (
                [json.loads(line) for line in cargo_log.read_text().splitlines()]
                if cargo_log.exists()
                else []
            )
            return result, events, cargo_calls

    def test_check_and_quick_run_all_non_compiling_steps_before_first_compile(self):
        result, events, _ = self.run_order_fixture("check", changed=["crates/alpha/src/lib.rs"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            events,
            [
                "docs", "fmt", "fuzz_lock", "installer",
                "fuzz_build", "clippy", "selection", "nextest_touched", "nextest_rest", "doctests",
            ],
        )

        result, events, _ = self.run_order_fixture("quick", changed=["crates/alpha/src/lib.rs"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            events,
            [
                "docs", "fmt", "fuzz_lock", "selection", "installer",
                "fuzz_build", "clippy", "nextest", "doctests",
            ],
        )

    def test_an_installer_failure_stops_check_and_quick_before_any_compile(self):
        for mode in ("check", "quick"):
            with self.subTest(mode=mode):
                result, events, cargo_calls = self.run_order_fixture(
                    mode,
                    changed=["crates/alpha/src/lib.rs"],
                    extra_env={"INSTALLER_FAIL": "1"},
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("installer", events)
                compiling = [c for c in cargo_calls if c and c[0] in self.COMPILING_CARGO]
                self.assertEqual(compiling, [], f"{mode}: compiling cargo ran after installer failure: {compiling}")

    def test_check_runs_touched_filter_before_the_rest_over_workspace_build(self):
        result, events, cargo_calls = self.run_order_fixture("check", changed=["crates/alpha/src/lib.rs"])
        self.assertEqual(result.returncode, 0, result.stderr)
        nextest_calls = [c for c in cargo_calls if c and c[0] == "nextest"]
        self.assertEqual(len(nextest_calls), 2, nextest_calls)
        self.assertEqual(
            nextest_calls[0],
            ["nextest", "run", "--locked", "--workspace", "--profile", "ci", "--no-tests=pass", "-E", "package(=alpha)"],
        )
        self.assertEqual(
            nextest_calls[1],
            ["nextest", "run", "--locked", "--workspace", "--profile", "ci", "--no-tests=pass", "-E", "not (package(=alpha))"],
        )
        self.assertLess(events.index("nextest_touched"), events.index("nextest_rest"))
        self.assertLess(events.index("nextest_rest"), events.index("doctests"))

    def test_a_touched_nextest_failure_stops_check_before_rest_and_doctests(self):
        result, events, cargo_calls = self.run_order_fixture(
            "check",
            changed=["crates/alpha/src/lib.rs"],
            extra_env={"CARGO_FAIL_LABEL": "nextest_touched:100"},
        )
        self.assertEqual(result.returncode, 100, result.stderr)
        nextest_calls = [c for c in cargo_calls if c and c[0] == "nextest"]
        self.assertEqual(len(nextest_calls), 1, nextest_calls)
        self.assertIn("package(=alpha)", nextest_calls[0])
        self.assertNotIn("nextest_rest", events)
        self.assertNotIn("doctests", events)
        self.assertFalse([c for c in cargo_calls if c and c[0] == "test"], cargo_calls)

    def test_check_fallbacks_run_one_workspace_nextest_pass(self):
        def remove_origin_main(root, git):
            git("update-ref", "-d", "refs/remotes/origin/main")

        def break_touched_crates(root, _git):
            (root / "scripts/touched_crates.py").write_text("import sys\nsys.stderr.write('boom\\n')\nsys.exit(1)\n")

        cases = [
            ("no_merge_base", ["crates/alpha/src/lib.rs"], remove_origin_main),
            ("nothing_touched", ["docs/note.md"], None),
            ("everything_touched", ["crates/alpha/src/lib.rs", "crates/beta/src/lib.rs", "crates/gamma/src/lib.rs"], None),
            ("workspace_wide", ["Cargo.lock"], None),
            ("touched_crates_failing", ["crates/alpha/src/lib.rs"], break_touched_crates),
        ]
        for name, changed, prepare in cases:
            with self.subTest(case=name):
                result, _, cargo_calls = self.run_order_fixture("check", changed=changed, prepare=prepare)
                self.assertEqual(result.returncode, 0, f"{name}: {result.stderr}")
                nextest_calls = [c for c in cargo_calls if c and c[0] == "nextest"]
                self.assertEqual(
                    nextest_calls,
                    [["nextest", "run", "--locked", "--workspace", "--profile", "ci"]],
                    f"{name}: expected single workspace nextest pass, got {nextest_calls}",
                )
                if name == "touched_crates_failing":
                    self.assertIn("could not partition touched packages", result.stderr)


if __name__ == "__main__":
    unittest.main()
