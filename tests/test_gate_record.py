"""verify.sh records a gate run (check, quick or test) with the daemon it
negotiated the build slot with: the steps as they ran, the counts only the
run's own artifacts establish, the head and tree at both ends, who it was
for, once and bounded, and never changing the run's own result."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import tomllib
import unittest

REPO = Path(__file__).parents[1]

FAKE_CLI = r'''#!/usr/bin/env python3
"""A stand-in agentdocker: the slot, and the runs it is asked to record."""
import json, os, sys, time
args = sys.argv[1:]
with open(os.environ["FAKE_LOG"], "a") as f: f.write(json.dumps(args) + "\n")
cmd = args[0] if args else ""
mode = os.environ.get("FAKE_MODE", "known")
if cmd == "ping": sys.exit(0)
if cmd == "leases": print("LEASE ID  RESOURCE  HOLDER  MODE  EXPIRES  NOTE"); sys.exit(0)
if cmd == "claim" and "--help" in args: print("Usage: agentdocker claim"); sys.exit(0)
if cmd == "claim":
    if mode == "anonymous" and "--as" not in args:
        sys.stderr.write("Error: cannot tell which agent this is; give --as\n"); sys.exit(2)
    print("lease-known"); sys.exit(0)
if cmd == "register": print("transient-id"); sys.exit(0)
if cmd == "renew":
    marker = os.environ.get("FAKE_RENEW_AFTER")
    if mode == "renew-fails" and (not marker or os.path.exists(marker)):
        sys.stderr.write("Error: no such lease (not_found)\n"); sys.exit(4)
    sys.exit(0)
if cmd in ("release", "deregister"): sys.exit(0)
if cmd == "gate-runs":
    print(os.environ.get("FAKE_HISTORY", '{"runs": []}'))
    sys.exit(0)
if cmd == "gate-run":
    if os.environ.get("FAKE_RECORD") == "hang": time.sleep(30)
    path = args[args.index("--file") + 1]
    if os.environ.get("FAKE_RECORD") == "refuse":
        sys.stderr.write("Error: run is already recorded with another report or requester (conflict)\n"); sys.exit(4)
    with open(os.environ["FAKE_RECORDS"], "a") as f:
        f.write(json.dumps({"args": args, "run": json.load(open(path))}) + "\n")
    if os.environ.get("FAKE_RECORD") == "lost":
        # Kept, then the connection closed before the answer.
        sys.stderr.write("Error: the daemon closed the connection before answering\n"); sys.exit(1)
    if os.environ.get("FAKE_RECORD") == "kept-then-unavailable":
        # Kept, then another writer's store failure replaced the answer.
        sys.stderr.write("Error: storage failed (disk full); coordination disabled until daemon restart (storage_unavailable)\n"); sys.exit(6)
    print("run-id-1"); sys.exit(0)
sys.stderr.write("unexpected " + " ".join(args) + "\n"); sys.exit(9)
'''

# A stand-in cargo: notes what it ran; nextest writes a JUnit report into
# the store its --config-file names, and somebody else's into the shared
# folder, which a recorded run must never read.
FAKE_CARGO = r'''#!/usr/bin/env python3
import json, os, sys, time, tomllib
args = sys.argv[1:]
with open(os.environ["CARGO_LOG"], "a") as f: f.write(json.dumps(args) + "\n")
sub = args[0] if args else ""
phase = sub
if sub == "nextest":
    shared = os.path.join("target", "nextest", "ci"); os.makedirs(shared, exist_ok=True)
    with open(os.path.join(shared, "junit.xml"), "w") as f:
        f.write('<testsuites>' + '<testcase name="foreign"/>' * 99 + '</testsuites>')
    if "-E" in args:
        expr = args[args.index("-E") + 1]
        phase = "nextest-rest" if expr.startswith("not (") else "nextest-touched"
    junit = os.environ.get("FAKE_JUNIT_" + phase.upper().replace("-", "_"),
                           os.environ.get("FAKE_JUNIT", "3,0"))
    if "--config-file" in args and junit != "none":
        store = tomllib.load(open(args[args.index("--config-file") + 1], "rb"))["store"]["dir"]
        os.makedirs(os.path.join(store, "ci"), exist_ok=True)
        passed, failed = (int(n) for n in junit.split(","))
        cases = '<testcase name="ok"/>' * passed + '<testcase name="bad"><failure/></testcase>' * failed
        with open(os.path.join(store, "ci", "junit.xml"), "w") as f:
            f.write('<testsuites><testsuite>' + cases + '</testsuite></testsuites>')
if os.environ.get("CARGO_TOUCH_ON") in (sub, phase) and os.environ.get("FAKE_RENEW_AFTER"):
    open(os.environ["FAKE_RENEW_AFTER"], "w").close()
sleep_spec = os.environ.get("CARGO_SLEEP", "0")
if ":" in sleep_spec:
    target, secs = sleep_spec.split(":", 1)
    if target in (sub, phase):
        time.sleep(float(secs))
else:
    time.sleep(float(sleep_spec))
fail = os.environ.get("CARGO_FAIL", "")
if fail:
    target, code = fail.split(":", 1)
    if target in (sub, phase):
        sys.exit(int(code))
sys.exit(0)
'''

FIXTURE_TESTS = '''import os, unittest
class Fixture(unittest.TestCase):
    def test_one(self):
        if os.environ.get("FAKE_INSTALLER_FAIL"):
            self.fail("installer failure")
    @unittest.skip("not here")
    def test_two(self): pass
'''


def git(root, *args):
    return subprocess.run(["git", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", *args], cwd=root, check=True, capture_output=True,
                   stdin=subprocess.DEVNULL,
                   env=dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_SYSTEM=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                            GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.invalid",
                            GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.invalid")).stdout.decode().strip()


class GateRecord(unittest.TestCase):
    def run_verify(self, mode="test", environment=None, prepare=None):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder).resolve()
            (root / "scripts").mkdir()
            for script in ("verify.sh", "gate_record.py"):
                shutil.copy2(REPO / "scripts" / script, root / "scripts" / script)
            (root / "scripts/build_storage.py").write_text("print('{}')\n")
            (root / "scripts/docs_check.py").write_text("print('docs ok')\n")
            # The selection writes what FAKE_PACKAGES and FAKE_FILTERSET name.
            (root / "scripts/touched_crates.py").write_text(
                "import os, sys\n"
                "args = sys.argv\n"
                "names = os.environ.get('FAKE_PACKAGES', '').split()\n"
                "open(args[args.index('--output') + 1], 'w').write(''.join(n + '\\n' for n in names))\n"
                "if '--doc-output' in args:\n"
                "    open(args[args.index('--doc-output') + 1], 'w').write('')\n"
                "fuzz = os.environ.get('FAKE_FUZZ', 'false')\n"
                "if fuzz != 'none' and '--fuzz-output' in args:\n"
                "    open(args[args.index('--fuzz-output') + 1], 'w').write(fuzz + '\\n')\n"
                "if '--filterset-output' in args:\n"
                "    expr = os.environ.get('FAKE_FILTERSET', '')\n"
                "    open(args[args.index('--filterset-output') + 1], 'w').write(expr + ('\\n' if expr else ''))\n")
            (root / ".config").mkdir()
            shutil.copy2(REPO / ".config/nextest.toml", root / ".config/nextest.toml")
            (root / "tests").mkdir()
            (root / "tests/test_fixture.py").write_text(FIXTURE_TESTS)
            (root / ".gitignore").write_text("target/\n")
            git(root, "init", "-q")
            git(root, "add", "-A")
            git(root, "commit", "-q", "-m", "root")
            git(root, "update-ref", "refs/remotes/origin/main", "HEAD")
            if prepare:
                prepare(root)
            binary = root.parent / (root.name + "-bin")
            binary.mkdir()
            for name, text in (("agentdocker", FAKE_CLI), ("cargo", FAKE_CARGO), ("cargo-nextest", "#!/bin/sh\n")):
                (binary / name).write_text(text)
                (binary / name).chmod(0o700)
            logs = root.parent / (root.name + "-logs")
            logs.mkdir()
            env = {k: v for k, v in os.environ.items() if not k.startswith("AGENTDOCKER_") and k != "CI"}
            env.update(PATH=str(binary) + os.pathsep + os.environ["PATH"], HOME=str(root),
                       FAKE_LOG=str(logs / "calls"), FAKE_RECORDS=str(logs / "records"),
                       CARGO_LOG=str(logs / "cargo"))
            env.update(environment or {})
            started = time.monotonic()
            result = subprocess.run(["bash", "scripts/verify.sh", mode], cwd=root, env=env,
                                    capture_output=True, text=True, timeout=60)
            self.elapsed = time.monotonic() - started
            read = lambda name: [json.loads(line) for line in (logs / name).read_text().splitlines()] \
                if (logs / name).exists() else []
            self.calls, self.cargo = read("calls"), read("cargo")
            self.records = read("records")
            self.head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=root, capture_output=True,
                                       text=True).stdout.strip()
            self.branch = subprocess.run(["git", "symbolic-ref", "--short", "HEAD"], cwd=root,
                                         capture_output=True, text=True).stdout.strip()
            shutil.rmtree(binary)
            shutil.rmtree(logs)
            return result

    def only_record(self):
        self.assertEqual(len(self.records), 1, self.records)
        return self.records[0]

    def test_a_passing_test_run_is_recorded_with_its_own_counts(self):
        result = self.run_verify("test", {"AGENTDOCKER_AGENT_ID": "abc", "FAKE_JUNIT": "3,0"})
        self.assertEqual(result.returncode, 0, result.stderr)
        record = self.only_record()
        self.assertEqual(record["args"][record["args"].index("--as") + 1], "abc")
        self.assertNotIn("--runner", record["args"])
        run = record["run"]
        self.assertEqual(run["mode"], "test")
        self.assertEqual((run["exit"], run["completed"]), (0, True))
        self.assertEqual([s["name"] for s in run["steps"]], ["nextest", "doctests"])
        self.assertEqual([s["status"] for s in run["steps"]], [0, 0])
        # Its own report's counts, not the 99 in the shared folder; no
        # skipped count, since the report does not list skipped cases.
        self.assertEqual(run["steps"][0]["counts"], {"run": 3, "passed": 3, "failed": 0})
        self.assertNotIn("counts", run["steps"][1])
        self.assertEqual(run["start"], {"head": self.head, "status": "clean"})
        self.assertEqual(run["end"], {"head": self.head, "status": "clean"})
        self.assertEqual(run["branch"], self.branch)
        self.assertIn("recorded this run as gate run run-id-1", result.stderr)
        # The relocated policy is the checked-in one with a store of its own.
        nextest = next(call for call in self.cargo if call[0] == "nextest")
        self.assertIn("--config-file", nextest)
        # The record comes before the slot is released.
        order = [call[0] for call in self.calls]
        self.assertLess(order.index("gate-run"), order.index("release"))

    def test_the_relocated_policy_reads_as_the_checked_in_one(self):
        seen = {}

        def keep(root):
            seen["root"] = root

        self.run_verify("test", {"AGENTDOCKER_AGENT_ID": "abc"}, prepare=keep)
        nextest = next(call for call in self.cargo if call[0] == "nextest")
        config = Path(nextest[nextest.index("--config-file") + 1])
        # The campaign folder is gone by now; rebuild the copy the same way.
        folder = Path(tempfile.mkdtemp())
        try:
            subprocess.run(["python3", str(REPO / "scripts/gate_record.py"), "nextest-config",
                            "--dir", str(folder), "--source", str(REPO / ".config/nextest.toml")], check=True)
            merged = tomllib.loads((folder / "nextest.toml").read_text())
            store = merged.pop("store")
            self.assertEqual(store, {"dir": str(folder / "nextest")})
            self.assertEqual(merged, tomllib.loads((REPO / ".config/nextest.toml").read_text()))
        finally:
            shutil.rmtree(folder)
        self.assertTrue(str(config).endswith("nextest.toml"))

    def test_a_failing_step_is_recorded_with_its_status_and_nothing_after_it(self):
        result = self.run_verify("test", {"AGENTDOCKER_AGENT_ID": "abc", "CARGO_FAIL": "nextest:100",
                                          "FAKE_JUNIT": "2,1"})
        self.assertEqual(result.returncode, 100, result.stderr)
        run = self.only_record()["run"]
        self.assertEqual((run["exit"], run["completed"]), (100, False))
        self.assertEqual([(s["name"], s["status"]) for s in run["steps"]], [("nextest", 100)])
        self.assertEqual(run["steps"][0]["counts"], {"run": 3, "passed": 2, "failed": 1})

    def test_nextest_failing_before_its_report_leaves_counts_missing(self):
        self.run_verify("test", {"AGENTDOCKER_AGENT_ID": "abc", "CARGO_FAIL": "nextest:101",
                                 "FAKE_JUNIT": "none"})
        run = self.only_record()["run"]
        self.assertNotIn("counts", run["steps"][0])

    def test_two_runs_keep_their_own_counts(self):
        self.run_verify("test", {"AGENTDOCKER_AGENT_ID": "abc", "FAKE_JUNIT": "5,0"})
        first = self.only_record()["run"]
        self.run_verify("test", {"AGENTDOCKER_AGENT_ID": "abc", "FAKE_JUNIT": "7,0"})
        second = self.only_record()["run"]
        self.assertEqual(first["steps"][0]["counts"]["run"], 5)
        self.assertEqual(second["steps"][0]["counts"]["run"], 7)
        self.assertNotEqual(first["run_key"], second["run_key"])

    def test_an_empty_quick_records_its_scope_and_the_suite_counts(self):
        result = self.run_verify("quick", {"AGENTDOCKER_AGENT_ID": "abc", "FAKE_PACKAGES": ""})
        self.assertEqual(result.returncode, 0, result.stderr)
        run = self.only_record()["run"]
        self.assertEqual([s["name"] for s in run["steps"]],
                         ["docs", "fmt", "fuzz_lock", "selection", "installer"])
        self.assertEqual(run["scope"], {"base": self.head, "packages": [], "doc_packages": [], "fuzz": False})
        self.assertEqual(run["gate_version"], 3)
        self.assertTrue(run["completed"])
        # unittest said OK with one skipped: no passed count is made up.
        self.assertEqual(run["steps"][-1]["counts"], {"run": 2, "failed": 0, "skipped": 1})
        # The suite's own output still reached the terminal.
        self.assertIn("Ran 2 tests", result.stderr)

    def test_a_quick_that_reaches_the_fuzz_targets_compiles_them(self):
        result = self.run_verify("quick", {"AGENTDOCKER_AGENT_ID": "abc", "FAKE_FUZZ": "true"})
        self.assertEqual(result.returncode, 0, result.stderr)
        run = self.only_record()["run"]
        self.assertEqual([s["name"] for s in run["steps"]],
                         ["docs", "fmt", "fuzz_lock", "selection", "installer", "fuzz_build"])
        self.assertTrue(run["scope"]["fuzz"])
        check = next(call for call in self.cargo if call[0] == "check")
        self.assertIn("fuzz/Cargo.toml", check)

    def test_a_quick_with_no_word_on_the_fuzz_targets_compiles_them_and_says_so(self):
        result = self.run_verify("quick", {"AGENTDOCKER_AGENT_ID": "abc", "FAKE_FUZZ": "none"})
        self.assertEqual(result.returncode, 0, result.stderr)
        run = self.only_record()["run"]
        self.assertIn("fuzz_build", [s["name"] for s in run["steps"]])
        self.assertNotIn("fuzz", run["scope"])

    def test_a_check_run_runs_installer_before_compiling_steps(self):
        result = self.run_verify("check", {"AGENTDOCKER_AGENT_ID": "abc"})
        self.assertEqual(result.returncode, 0, result.stderr)
        run = self.only_record()["run"]
        self.assertEqual(run["gate_version"], 3)
        self.assertEqual(
            [s["name"] for s in run["steps"]],
            ["docs", "fmt", "fuzz_lock", "installer", "fuzz_build", "clippy", "nextest", "doctests"],
        )

    def test_a_split_check_sums_counts_and_requires_both_reports_on_pass(self):
        result = self.run_verify("check", {
            "AGENTDOCKER_AGENT_ID": "abc",
            "FAKE_FILTERSET": "package(=agentd)",
            "FAKE_JUNIT_NEXTEST_TOUCHED": "3,0",
            "FAKE_JUNIT_NEXTEST_REST": "5,0",
        })
        self.assertEqual(result.returncode, 0, result.stderr)
        run = self.only_record()["run"]
        self.assertEqual(run["gate_version"], 3)
        self.assertTrue(run["completed"])
        self.assertEqual(
            [s["name"] for s in run["steps"]],
            ["docs", "fmt", "fuzz_lock", "installer", "fuzz_build", "clippy", "nextest", "doctests"],
        )
        nextest_step = next(s for s in run["steps"] if s["name"] == "nextest")
        self.assertEqual(nextest_step["counts"], {"run": 8, "passed": 8, "failed": 0})
        nextest_calls = [c for c in self.cargo if c[0] == "nextest"]
        self.assertEqual(len(nextest_calls), 2, nextest_calls)
        self.assertIn("nextest-touched.toml", nextest_calls[0][nextest_calls[0].index("--config-file") + 1])
        self.assertIn("nextest.toml", nextest_calls[1][nextest_calls[1].index("--config-file") + 1])
        # Missing either report on pass leaves counts absent rather than reporting half.
        result = self.run_verify("check", {
            "AGENTDOCKER_AGENT_ID": "abc",
            "FAKE_FILTERSET": "package(=agentd)",
            "FAKE_JUNIT_NEXTEST_TOUCHED": "3,0",
            "FAKE_JUNIT_NEXTEST_REST": "none",
        })
        self.assertEqual(result.returncode, 0, result.stderr)
        nextest_step = next(s for s in self.only_record()["run"]["steps"] if s["name"] == "nextest")
        self.assertNotIn("counts", nextest_step)

    def test_a_split_check_stopping_on_touched_failure_counts_only_touched(self):
        result = self.run_verify("check", {
            "AGENTDOCKER_AGENT_ID": "abc",
            "FAKE_FILTERSET": "package(=agentd)",
            "FAKE_JUNIT_NEXTEST_TOUCHED": "2,1",
            "FAKE_JUNIT_NEXTEST_REST": "5,0",
            "CARGO_FAIL": "nextest-touched:100",
        })
        self.assertEqual(result.returncode, 100, result.stderr)
        run = self.only_record()["run"]
        self.assertEqual((run["exit"], run["completed"]), (100, False))
        self.assertEqual(
            [(s["name"], s["status"]) for s in run["steps"]],
            [
                ("docs", 0), ("fmt", 0), ("fuzz_lock", 0), ("installer", 0),
                ("fuzz_build", 0), ("clippy", 0), ("nextest", 100),
            ],
        )
        self.assertEqual(run["steps"][-1]["counts"], {"run": 3, "passed": 2, "failed": 1})
        nextest_calls = [c for c in self.cargo if c[0] == "nextest"]
        self.assertEqual(len(nextest_calls), 1, "remaining workspace nextest never started")
        self.assertNotIn("test", [c[0] for c in self.cargo], "doctests never started")

    def test_a_split_check_failing_in_the_remaining_phase_sums_both_counts(self):
        result = self.run_verify("check", {
            "AGENTDOCKER_AGENT_ID": "abc",
            "FAKE_FILTERSET": "package(=agentd)",
            "FAKE_JUNIT_NEXTEST_TOUCHED": "3,0",
            "FAKE_JUNIT_NEXTEST_REST": "4,1",
            "CARGO_FAIL": "nextest-rest:100",
        })
        self.assertEqual(result.returncode, 100, result.stderr)
        run = self.only_record()["run"]
        self.assertEqual((run["exit"], run["completed"]), (100, False))
        self.assertEqual(run["steps"][-1]["name"], "nextest")
        self.assertEqual(run["steps"][-1]["status"], 100)
        self.assertEqual(run["steps"][-1]["counts"], {"run": 8, "passed": 7, "failed": 1})

    def test_a_lost_slot_during_split_check_stops_before_remaining_nextest(self):
        with tempfile.TemporaryDirectory() as aside:
            marker = str(Path(aside) / "entered-nextest")
            result = self.run_verify("check", {
                "AGENTDOCKER_AGENT_ID": "abc",
                "FAKE_FILTERSET": "package(=agentd)",
                "FAKE_MODE": "renew-fails",
                "FAKE_RENEW_AFTER": marker,
                "CARGO_TOUCH_ON": "nextest-touched",
                "AGENTDOCKER_CAMPAIGN_RENEW_SECS": "1",
                "CARGO_SLEEP": "nextest-touched:4",
            })
        self.assertEqual(result.returncode, 75, result.stderr)
        run = self.only_record()["run"]
        self.assertEqual((run["exit"], run["completed"]), (75, False))
        self.assertEqual(run["steps"][-1]["name"], "nextest")
        self.assertEqual(run["steps"][-1]["status"], 75)
        nextest_calls = [c for c in self.cargo if c[0] == "nextest"]
        self.assertEqual(len(nextest_calls), 1, "remaining workspace nextest never started after lost slot")
        self.assertNotIn("test", [c[0] for c in self.cargo], "doctests never started after lost slot")

    def test_an_installer_failure_is_recorded_before_any_compiling_step(self):
        for mode, expected in (
            ("check", [("docs", 0), ("fmt", 0), ("fuzz_lock", 0), ("installer", 1)]),
            ("quick", [("docs", 0), ("fmt", 0), ("fuzz_lock", 0), ("selection", 0), ("installer", 1)]),
        ):
            with self.subTest(mode=mode):
                result = self.run_verify(mode, {
                    "AGENTDOCKER_AGENT_ID": "abc",
                    "FAKE_PACKAGES": "-p agentd",
                    "FAKE_FUZZ": "true",
                    "FAKE_INSTALLER_FAIL": "1",
                })
                self.assertNotEqual(result.returncode, 0)
                run = self.only_record()["run"]
                self.assertFalse(run["completed"])
                self.assertEqual([(s["name"], s["status"]) for s in run["steps"]], expected)
                compiling = [c for c in self.cargo if c[0] in ("check", "clippy", "nextest", "test")]
                self.assertEqual(compiling, [], f"{mode}: compiling cargo ran after installer failure")

    def test_quick_uses_only_a_clean_successful_earlier_push_on_this_branch(self):
        def prepare(root):
            self.fork = git(root, "rev-parse", "HEAD")
            git(root, "checkout", "-b", "topic")
            git(root, "commit", "--allow-empty", "-m", "first")
            self.green = git(root, "rev-parse", "HEAD")
            boundary = {"head": self.green, "status": "clean"}
            steps = [dict(name=name, status=0) for name in
                     ("docs", "fmt", "fuzz_lock", "selection", "installer", "fuzz_build",
                      "clippy", "nextest", "doctests")]
            scope = dict(base=self.fork, packages=["--workspace"], doc_packages=["--workspace"], fuzz=True)
            run = dict(branch="topic", mode="quick", start=boundary, end=boundary, completed=True,
                       exit=0, gate_version=3, scope=scope, steps=steps)
            if case != "first":
                git(root, "update-ref", "refs/remotes/origin/topic", "HEAD")
            git(root, "commit", "--allow-empty", "-m", "fix")
            if case == "same head":
                boundary["head"] = git(root, "rev-parse", "HEAD")
            if case in ("merged", "diverged"):
                git(root, "checkout", "-b", "other", self.fork)
                git(root, "commit", "--allow-empty", "-m", "other")
                other = git(root, "rev-parse", "HEAD")
                git(root, "checkout", "topic")
                if case == "merged":
                    git(root, "update-ref", "refs/remotes/origin/main", other)
                    git(root, "merge", "--no-ff", "other", "-m", "merge main")
                    self.fork = other
                else:
                    boundary["head"] = other
            if case == "unreadable":
                environment["FAKE_HISTORY"] = "?"
                return
            invalid = [
                dict(run, branch="elsewhere"), dict(run, mode="check"), dict(run, exit=1),
                dict(run, completed=False), dict(run, start=dict(boundary, status="dirty")),
                dict(run, end=dict(boundary, head=self.fork)), dict(run, steps=steps[:-1]),
                dict(run, steps=[*steps[:-1], dict(steps[-1], status=1)]),
                dict(run, gate_version=99), dict(run, scope=None),
            ]
            runs = invalid if case == "no green" else [*invalid, run]
            environment["FAKE_HISTORY"] = json.dumps({"runs": [{"report": r} for r in runs]})

        for case in ("first", "fix", "no green", "merged", "diverged", "unreadable", "same head"):
            with self.subTest(case=case):
                environment = {"AGENTDOCKER_AGENT_ID": "abc"}
                result = self.run_verify("quick", environment, prepare)
                self.assertEqual(result.returncode, 0, result.stderr)
                run = self.only_record()["run"]
                expected = self.green if case == "fix" else self.fork
                self.assertEqual(run["scope"]["base"], expected)
                self.assertIn("package base " + expected, result.stderr)
                self.assertEqual([s["name"] for s in run["steps"]],
                                 ["docs", "fmt", "fuzz_lock", "selection", "installer"])
                if case == "fix":
                    query = next(c for c in self.calls if c[0] == "gate-runs")
                    self.assertEqual(query[query.index("--as") + 1], "abc")
                    self.assertEqual(query[-1], "topic")

    def test_a_quick_with_packages_names_them(self):
        result = self.run_verify("quick", {"AGENTDOCKER_AGENT_ID": "abc", "FAKE_PACKAGES": "agentd"})
        self.assertEqual(result.returncode, 0, result.stderr)
        run = self.only_record()["run"]
        self.assertEqual(run["scope"]["packages"], ["agentd"])
        self.assertIn("nextest", [s["name"] for s in run["steps"]])

    def test_a_quick_without_a_merge_base_is_recorded_failing_before_any_step(self):
        def unrelated(root):
            # origin/main names a commit that shares no history with HEAD.
            env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_SYSTEM=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                       GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.invalid",
                       GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.invalid")
            empty = subprocess.run(["git", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", "hash-object", "-t", "tree", "-w", "--stdin"], cwd=root,
                                   input="", capture_output=True, text=True, check=True, env=env).stdout.strip()
            other = subprocess.run(["git", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", "commit-tree", empty, "-m", "unrelated"], cwd=root,
                                   stdin=subprocess.DEVNULL, capture_output=True, text=True, check=True, env=env).stdout.strip()
            git(root, "update-ref", "refs/remotes/origin/main", other)

        result = self.run_verify("quick", {"AGENTDOCKER_AGENT_ID": "abc"}, prepare=unrelated)
        self.assertEqual(result.returncode, 1)
        run = self.only_record()["run"]
        self.assertEqual((run["exit"], run["completed"], run["steps"]), (1, False, []))
        self.assertNotIn("scope", run)

    def test_a_lost_slot_is_recorded_as_stopped(self):
        result = self.run_verify("test", {"AGENTDOCKER_AGENT_ID": "abc", "FAKE_MODE": "renew-fails",
                                          "AGENTDOCKER_CAMPAIGN_RENEW_SECS": "1", "CARGO_SLEEP": "4"})
        self.assertEqual(result.returncode, 75, result.stderr)
        run = self.only_record()["run"]
        self.assertEqual(run["exit"], 75)
        self.assertEqual(run["steps"][0]["status"], 75)

    def test_a_dirty_tree_is_said(self):
        self.run_verify("test", {"AGENTDOCKER_AGENT_ID": "abc"},
                        prepare=lambda root: (root / "scratch.txt").write_text("x"))
        run = self.only_record()["run"]
        self.assertEqual(run["start"]["status"], "dirty")

    def test_an_unknown_caller_is_unstated_and_its_runner_kept_apart(self):
        result = self.run_verify("test", {"FAKE_MODE": "anonymous"})
        self.assertEqual(result.returncode, 0, result.stderr)
        args = self.only_record()["args"]
        self.assertNotIn("--as", args)
        self.assertNotIn("--infer-caller", args)
        self.assertEqual(args[args.index("--runner") + 1], "transient-id")

    def test_a_caller_the_claim_inferred_is_inferred_for_the_record_too(self):
        # No session variable, and the claim needed no --as: the CLI found
        # the caller from the process's ancestry, so the record asks so too.
        result = self.run_verify("test", {"FAKE_MODE": "known"})
        self.assertEqual(result.returncode, 0, result.stderr)
        args = self.only_record()["args"]
        self.assertIn("--infer-caller", args)
        self.assertNotIn("--as", args)
        self.assertNotIn("--runner", args)

    def test_a_reply_lost_after_the_record_is_not_confirmed_and_a_refusal_is_not_recorded(self):
        for record, said, kept in (("lost", "recording this run was not confirmed", 1),
                                   ("kept-then-unavailable", "recording this run was not confirmed", 1),
                                   ("refuse", "this run was not recorded", 0)):
            result = self.run_verify("test", {"AGENTDOCKER_AGENT_ID": "abc", "FAKE_RECORD": record})
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(said, result.stderr, record)
            self.assertNotIn("recorded this run as", result.stderr, record)
            self.assertEqual(len(self.records), kept, record)
            self.assertEqual(sum(1 for call in self.calls if call[0] == "gate-run"), 1, record)
            self.assertIn("release", [call[0] for call in self.calls], record)
        failing = self.run_verify("test", {"AGENTDOCKER_AGENT_ID": "abc", "FAKE_RECORD": "lost",
                                           "CARGO_FAIL": "test:7"})
        self.assertEqual(failing.returncode, 7, "the run's own exit is kept")

    def test_a_daemon_that_never_answers_neither_holds_the_run_nor_changes_it(self):
        result = self.run_verify("test", {"AGENTDOCKER_AGENT_ID": "abc", "FAKE_RECORD": "hang"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(self.elapsed, 25)
        self.assertIn("recording this run was not confirmed", result.stderr)
        self.assertEqual(sum(1 for call in self.calls if call[0] == "gate-run"), 1)
        self.assertIn("release", [call[0] for call in self.calls])

    def test_off_and_ci_runs_record_nothing_and_keep_the_shared_report(self):
        for environment in ({"AGENTDOCKER_CAMPAIGN_LEASE": "off"}, {"CI": "1"}):
            environment["AGENTDOCKER_AGENT_ID"] = "abc"
            result = self.run_verify("test", environment)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.records, [], environment)
            self.assertNotIn("gate-run", [call[0] for call in self.calls], environment)
            nextest = next(call for call in self.cargo if call[0] == "nextest")
            self.assertNotIn("--config-file", nextest, environment)

    def test_other_modes_are_not_recorded(self):
        result = self.run_verify("package", {"AGENTDOCKER_AGENT_ID": "abc"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.records, [])


if __name__ == "__main__":
    unittest.main()
