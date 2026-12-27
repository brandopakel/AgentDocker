"""A failed resource preflight must stop the build before Cargo runs, and
`--prune` removes only the caches of worktrees nothing is using."""
import importlib.util
import io
import json
import os
import shutil
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch
from contextlib import redirect_stderr, redirect_stdout

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("build_storage", ROOT / "scripts/build_storage.py")
STORAGE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(STORAGE)
# The reader itself, for tests that patch it to steer process_table.
REAL_PROCESS_PLACES = STORAGE.process_places


class BuildStorage(unittest.TestCase):
    def test_report_does_not_publish_private_target_paths(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "private-user-project"
            root.mkdir()
            target = root / "custom-cache"
            target.mkdir()
            args = SimpleNamespace(minimum_free_gib=1, max_current_gib=12, max_total_gib=40)
            with patch.object(STORAGE, "ROOT", root), \
                    patch.object(STORAGE.shutil, "disk_usage", return_value=SimpleNamespace(free=100 * STORAGE.GIB)), \
                    patch.object(STORAGE.subprocess, "check_output", side_effect=[json.dumps({"target_directory":str(target)}), b""]), \
                    patch.object(STORAGE, "allocated", return_value=4096):
                report = STORAGE.inspect(args)
            self.assertNotIn(str(root), json.dumps(report))
            self.assertNotIn("current_target", report)

    def test_failed_measurement_does_not_publish_private_oserror_path(self):
        error = OSError(13, "permission denied", "/private-user-project/custom-cache")
        captured = io.StringIO()
        with patch.object(STORAGE.sys, "argv", ["build_storage.py"]), \
                patch.object(STORAGE, "inspect", side_effect=error), redirect_stderr(captured):
            self.assertEqual(STORAGE.main(), 1)
        self.assertNotIn("private-user-project", captured.getvalue())
        self.assertIn("no build started", captured.getvalue())

    def test_fallback_counts_directory_blocks_and_deduplicates_hardlinks(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for number in range(50):
                (root / str(number)).mkdir()
            payload = root / "0/payload"
            payload.write_bytes(b"data")
            os.link(payload, root / "1/payload")
            original_lstat = Path.lstat

            def allocated_metadata(path):
                metadata = original_lstat(path)
                # Model a filesystem allocating 4 KiB per inode, including
                # empty directories. APFS can report zero for tiny directories.
                return SimpleNamespace(st_dev=metadata.st_dev, st_ino=metadata.st_ino,
                                       st_size=metadata.st_size, st_blocks=8)

            with patch.object(STORAGE.shutil, "which", return_value=None), \
                    patch.object(Path, "lstat", allocated_metadata):
                self.assertEqual(STORAGE.allocated(root), 52 * 4096)

    def test_low_space_refuses_verification_before_cargo(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            marker = root / "cargo-called"
            cargo = root / "cargo"
            cargo.write_text('#!/bin/sh\ntouch "$BUILD_TEST_MARKER"\nexit 99\n')
            cargo.chmod(0o700)
            result = subprocess.run(["bash", str(ROOT / "scripts/verify.sh"), "check"],
                                    cwd=ROOT, capture_output=True, text=True, timeout=30,
                                    env={**os.environ, "PATH": str(root) + os.pathsep + os.environ["PATH"],
                                         "BUILD_TEST_MARKER": str(marker), "AGENTDOCKER_BUILD_MIN_FREE_GIB": str(1 << 63)})
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("GiB free", result.stderr)
            self.assertFalse(marker.exists(), "resource refusal must happen before Cargo")


def record(path, branch=None, head="a" * 40):
    return {"path": Path(path), "head": head, "branch": branch}


class PruneSelection(unittest.TestCase):
    """plan_prune on fake inputs: a worktree's caches go only when no lease,
    no process and no unmerged branch speaks for it."""

    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.base = Path(self.temporary.name).resolve()
        self.records = [record(self.base / "main", "main")]
        self.caches = {}
        self.states = {}
        self.locked = set()

    def worktree(self, name, branch=None, state="merged", cache_bytes=3 * STORAGE.GIB, caches=("target",), head=None):
        root = self.base / name
        for cache in caches:
            (root / cache).mkdir(parents=True)
            self.caches[root / cache] = cache_bytes
        entry = record(root, branch, head or (("b" * 40) if branch else ("c" * 40)))
        self.records.append(entry)
        self.states[root] = state
        return root

    def plan(self, leases=frozenset(), processes=(), current=None):
        current = current or self.base / "elsewhere"
        return STORAGE.plan_prune(
            self.records, self.caches, current_root=current, current_target=current / "target",
            leases=None if leases is None else set(leases), processes=None if processes is None else list(processes),
            branch_state=lambda entry: self.states[entry["path"].resolve()],
            lock_held=lambda cache: cache in self.locked)

    def roots(self, entries):
        return [root for root, _, _ in entries]

    def test_a_merged_or_absent_branch_nobody_holds_or_builds_is_prunable_with_its_sizes(self):
        merged = self.worktree("merged", "feature/done", "merged", cache_bytes=5 * STORAGE.GIB, caches=("target", "fuzz/target"))
        absent = self.worktree("absent", "feature/gone", "absent")
        detached = self.worktree("detached", None, "merged")
        prunable, kept = self.plan()
        self.assertEqual(self.roots(prunable), [merged, absent, detached])
        root, owned, reason = prunable[0]
        self.assertEqual([(cache.relative_to(root).as_posix(), size) for cache, size in owned],
                         [("target", 5 * STORAGE.GIB), ("fuzz/target", 5 * STORAGE.GIB)])
        self.assertIn("feature/done is merged into origin/main", reason)
        self.assertIn("no longer exists", prunable[1][2])
        # The main checkout has no cache here, so nothing is kept either.
        self.assertEqual(kept, [])

    def test_the_main_checkout_and_the_current_worktree_are_never_candidates(self):
        (self.base / "main/target").mkdir(parents=True)
        self.caches[self.base / "main/target"] = STORAGE.GIB
        current = self.worktree("current", "feature/mine", "merged")
        prunable, kept = self.plan(current=current)
        self.assertEqual(prunable, [])
        self.assertEqual({root: reason for root, _, reason in kept},
                         {self.base / "main": "the project's main checkout", current: "the current worktree"})

    def test_a_cache_that_is_the_current_target_directory_is_kept_wherever_it_lives(self):
        shared = self.worktree("shared", "feature/old", "merged")
        prunable, kept = STORAGE.plan_prune(
            self.records, self.caches, current_root=self.base / "elsewhere", current_target=shared / "target",
            leases=set(), processes=[], branch_state=lambda entry: "merged", lock_held=lambda cache: False)
        self.assertEqual(prunable, [])
        self.assertEqual(kept[0][2], "the current worktree")

    def test_a_live_lease_on_the_path_a_file_in_it_a_parent_or_the_branch_keeps_it(self):
        whole = self.worktree("whole", "feature/a")
        inside = self.worktree("inside", "feature/b")
        parent = self.worktree("parent", "feature/c")
        branch = self.worktree("branch", "feature/d")
        free = self.worktree("free", "feature/e")
        leases = {f"path:{whole}", f"path:{inside}/src/lib.rs", f"path:{self.base}", "branch:feature/d",
                  "task:local-cargo-campaign"}
        prunable, kept = self.plan(leases=leases)
        # The lease on the parent folder covers every worktree under it.
        self.assertEqual(prunable, [])
        reasons = {root: reason for root, _, reason in kept}
        for root in (whole, inside, parent, free):
            self.assertRegex(reasons[root], r"^lease path:.* is live$")
        self.assertEqual(reasons[branch], "lease branch:feature/d is live")
        prunable, kept = self.plan(leases={f"path:{whole}", f"path:{inside}/src/lib.rs"})
        self.assertEqual(self.roots(prunable), [parent, branch, free])
        reasons = {root: reason for root, _, reason in kept}
        self.assertEqual(reasons[whole], f"lease path:{whole} is live")
        self.assertEqual(reasons[inside], f"lease path:{inside}/src/lib.rs is live")
        prunable, kept = self.plan(leases={"branch:feature/d", f"path:{whole}"})
        self.assertEqual(self.roots(prunable), [inside, parent, free])
        self.assertEqual({root: reason for root, _, reason in kept}[branch], "lease branch:feature/d is live")

    def test_a_checkout_inside_the_main_one_is_a_worktree_of_its_own(self):
        """A project keeps its agents' worktrees inside it. One of them is
        judged as any other: what runs or is held in the main checkout
        around it does not keep it, what runs or is held in it does, and a
        lease on a folder above it covers it as it covers everything there."""
        home = "main/.agentdocker/worktrees"
        done = self.worktree(f"{home}/agent-done", "agent/done")
        busy = self.worktree(f"{home}/agent-busy", "agent/busy")
        held = self.worktree(f"{home}/agent-held", "agent/held")
        main = self.base / "main"
        (main / "target").mkdir(parents=True)
        self.caches[main / "target"] = STORAGE.GIB
        processes = [
            (20, "cargo build", (main, Path("/usr/bin/cargo"))),
            (21, "cargo test", (busy / "crates/core", Path("/usr/bin/cargo"))),
        ]
        leases = {f"path:{main / 'src/lib.rs'}", f"path:{held / 'src/lib.rs'}"}
        prunable, kept = self.plan(leases=leases, processes=processes)
        self.assertEqual(self.roots(prunable), [done])
        self.assertEqual([cache for cache, _ in prunable[0][1]], [done / "target"])
        reasons = {root: reason for root, _, reason in kept}
        self.assertEqual(reasons[main], "the project's main checkout")
        self.assertEqual(reasons[busy], "process 21 (cargo) runs in it")
        self.assertEqual(reasons[held], f"lease path:{held / 'src/lib.rs'} is live")
        # A lease on the project's root covers the worktrees inside it.
        prunable, kept = self.plan(leases={f"path:{main}"})
        self.assertEqual(prunable, [])
        self.assertEqual({reason for root, _, reason in kept if root != main}, {f"lease path:{main} is live"})

    def test_no_daemon_or_no_process_table_means_nothing_is_prunable(self):
        self.worktree("merged", "feature/done")
        prunable, kept = self.plan(leases=None)
        self.assertEqual(prunable, [])
        self.assertIn("no daemon answers", kept[0][2])
        prunable, kept = self.plan(processes=None)
        self.assertEqual(prunable, [])
        self.assertIn("processes cannot be listed", kept[0][2])

    def test_a_process_naming_the_worktree_or_working_in_it_keeps_it_but_not_a_longer_sibling(self):
        short = self.worktree("ad-9", "feature/short")
        longer = self.worktree("ad-93", "feature/long")
        by_cwd = self.worktree("cwd", "feature/cwd")
        by_exe = self.worktree("exe", "feature/exe")
        relative = self.worktree("relative", "feature/relative")
        idle = self.worktree("idle", "feature/idle")
        processes = [
            (10, f"/usr/bin/rustc --crate-name x --out-dir {longer}/target/debug/deps", ()),
            (11, "cargo test -p agentdocker", (by_cwd / "crates/cli", Path("/usr/bin/cargo"))),
            # Started as `target/debug/app` from the worktree: the command line
            # names nothing, the kernel knows its executable's path.
            (12, "target/debug/app --serve", (Path("/elsewhere"), by_exe / "target/debug/app")),
            # `python3 server.py` in the worktree: only its working directory says so.
            (13, "python3 server.py", (relative, Path("/usr/bin/python3"))),
            (14, f"zsh -c cd {idle}-other && make", (Path("/elsewhere"),)),
        ]
        prunable, kept = self.plan(processes=processes)
        self.assertEqual(self.roots(prunable), [short, idle])
        reasons = {root: reason for root, _, reason in kept}
        self.assertEqual(reasons[longer], "process 10 (rustc) runs in it")
        self.assertEqual(reasons[by_cwd], "process 11 (cargo) runs in it")
        self.assertEqual(reasons[by_exe], "process 12 (app) runs in it")
        self.assertEqual(reasons[relative], "process 13 (python3) runs in it")

    def test_a_live_process_nothing_can_place_keeps_every_worktree(self):
        first = self.worktree("first", "feature/a")
        second = self.worktree("second", "feature/b")
        blind = STORAGE.Process(20, "python3 server.py", (), True)
        prunable, kept = self.plan(processes=[blind])
        self.assertEqual(prunable, [])
        self.assertEqual({root: reason for root, _, reason in kept},
                         {root: "process 20 (python3) runs somewhere that cannot be read; it may be here" for root in (first, second)})
        # Processes the kernel placed elsewhere rule nothing in.
        prunable, _ = self.plan(processes=[
            STORAGE.Process(21, "/usr/bin/python3 server.py", (Path("/elsewhere"), Path("/usr/bin/python3")), False),
            STORAGE.Process(22, "python3 server.py", (Path("/elsewhere"), Path("/usr/bin/python3")), False)])
        self.assertEqual(self.roots(prunable), [first, second])

    def test_an_unmerged_current_or_unknown_checkout_keeps_its_cache(self):
        unmerged = self.worktree("unmerged", "feature/wip", "unmerged")
        current = self.worktree("current", "feature/new", "current")
        detached = self.worktree("detached", None, "current")
        unknown = self.worktree("unknown", "feature/x", "unknown")
        prunable, kept = self.plan()
        self.assertEqual(prunable, [])
        reasons = {root: reason for root, _, reason in kept}
        self.assertIn("not merged into origin/main", reasons[unmerged])
        self.assertEqual(reasons[current], "feature/new is at origin/main's tip: current, not a leftover")
        self.assertEqual(reasons[detached], "cccccccccccc is at origin/main's tip: current, not a leftover")
        self.assertIn("origin/main is unknown", reasons[unknown])

    def test_git_says_merged_current_unmerged_absent_or_unknown(self):
        git_env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_SYSTEM=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        def git(*args, cwd):
            return subprocess.run(
                ["git", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", *args],
                cwd=cwd, env=git_env, stdin=subprocess.DEVNULL,
                check=True, capture_output=True, text=True,
            ).stdout.strip()
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary).resolve()
            origin, clone = base / "origin", base / "clone"
            origin.mkdir()
            git("init", "-q", "-b", "main", cwd=origin)
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "one", cwd=origin)
            old = git("rev-parse", "HEAD", cwd=origin)
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "two", cwd=origin)
            git("clone", "-q", str(origin), str(clone), cwd=base)
            git("branch", "merged", old, cwd=clone)
            git("branch", "fresh", "origin/main", cwd=clone)
            git("checkout", "-q", "-b", "wip", cwd=clone)
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "three", cwd=clone)
            branches = STORAGE.Branches(clone)
            self.assertEqual(branches.state(record(clone, "merged")), "merged")
            self.assertEqual(branches.state(record(clone, "fresh")), "current")
            self.assertEqual(branches.state(record(clone, "wip")), "unmerged")
            self.assertEqual(branches.state(record(clone, "deleted")), "absent")
            self.assertEqual(branches.state(record(clone, None, head=old)), "merged")
            self.assertEqual(branches.state(record(clone, None, head=git("rev-parse", "origin/main", cwd=clone))), "current")
            self.assertEqual(STORAGE.Branches(origin).state(record(origin, "main")), "unknown")

    def test_a_held_cargo_lock_or_a_symlinked_cache_keeps_it(self):
        locked = self.worktree("locked", "feature/building")
        self.locked.add(locked / "target")
        linked = self.base / "linked"
        linked.mkdir()
        os.symlink(self.base / "shared-target", linked / "target")
        self.records.append(record(linked, "feature/linked"))
        self.states[linked] = "merged"
        prunable, kept = self.plan()
        self.assertEqual(prunable, [])
        reasons = {root: reason for root, _, reason in kept}
        self.assertEqual(reasons[locked], "a Cargo build holds its lock")
        self.assertIn("symbolic link", reasons[linked])

    def test_a_worktree_without_a_cache_is_not_mentioned(self):
        (self.base / "bare").mkdir()
        self.records.append(record(self.base / "bare", "feature/bare"))
        self.states[self.base / "bare"] = "merged"
        self.assertEqual(self.plan(), ([], []))


class PruneParsing(unittest.TestCase):
    def test_worktree_porcelain_yields_paths_heads_and_branches(self):
        porcelain = (b"worktree /repo\0HEAD " + b"1" * 40 + b"\0branch refs/heads/main\0\0"
                     b"worktree /wt/a b\0HEAD " + b"2" * 40 + b"\0branch refs/heads/feature/x\0\0"
                     b"worktree /wt/c\0HEAD " + b"3" * 40 + b"\0detached\0\0")
        records = STORAGE.parse_worktrees(porcelain)
        self.assertEqual([(str(r["path"]), r["head"][0], r["branch"]) for r in records],
                         [("/repo", "1", "main"), ("/wt/a b", "2", "feature/x"), ("/wt/c", "3", None)])
        self.assertEqual(STORAGE.parse_worktrees(b""), [])

    def test_lease_table_yields_resources_spaces_included(self):
        table = ("LEASE ID       RESOURCE                         HOLDER         MODE        EXPIRES   NOTE\n"
                 "9f4afa751c2a   task:local-cargo-campaign        b3a71baca609   exclusive   in 1h     verify\n"
                 "a66d59c85242   path:/Users/me/My Work/wt        b3a71baca609   exclusive   in 1h     AD-1\n"
                 "a66d59c85243   branch:feature/x                 b3a71baca609   exclusive   in 1h     \n")
        self.assertEqual(STORAGE.parse_lease_resources(table),
                         {"task:local-cargo-campaign", "path:/Users/me/My Work/wt", "branch:feature/x"})
        self.assertEqual(STORAGE.parse_lease_resources("LEASE ID  RESOURCE  HOLDER\n"), set())
        self.assertEqual(STORAGE.parse_lease_resources(""), set())

    def test_an_unreachable_daemon_is_none_and_never_started(self):
        def failing(command, **kwargs):
            self.assertEqual(kwargs["env"]["AGENTDOCKER_NO_AUTOSTART"], "1")
            self.assertNotIn("AGENTDOCKER_HOME", kwargs["env"])
            raise subprocess.CalledProcessError(1, command)
        with patch.dict(os.environ, {"AGENTDOCKER_HOME": "/tmp/private"}), \
                patch.object(STORAGE.subprocess, "check_output", side_effect=failing):
            self.assertIsNone(STORAGE.lease_resources())
        with patch.object(STORAGE.subprocess, "check_output", side_effect=FileNotFoundError("agentdocker")):
            self.assertIsNone(STORAGE.lease_resources())

    def test_command_lines_mention_a_path_only_at_a_boundary(self):
        self.assertTrue(STORAGE.mentions("cargo build --manifest-path /wt/ad-9/Cargo.toml", Path("/wt/ad-9")))
        self.assertTrue(STORAGE.mentions("bash with-cargo.sh /wt/ad-9", Path("/wt/ad-9")))
        self.assertTrue(STORAGE.mentions("rustc --out-dir=/wt/ad-9/target/debug", Path("/wt/ad-9")))
        self.assertFalse(STORAGE.mentions("bash with-cargo.sh /wt/ad-93 cargo test", Path("/wt/ad-9")))
        self.assertFalse(STORAGE.mentions("bash with-cargo.sh /wt/ad-9x", Path("/wt/ad-9")))

    def listing(self, *rows):
        me = os.getuid()
        return "".join(f"{pid:>6} {me if uid is None else uid:>4} {stat:<4} {command}\n" for pid, uid, stat, command in rows) \
            + f"{os.getpid():>6} {me:>4} S+   python3 build_storage.py\n"

    def test_every_process_gets_its_working_directory_and_executable(self):
        listing = self.listing((10, None, "S+", "target/debug/app --serve"), (11, None, "S", "python3 server.py"),
                               (12, 0, "Ss", "/usr/libexec/rootd"), (13, None, "Z", "<defunct>"), (14, None, "S", "cargo test"))
        places = {10: [Path("/wt/a"), Path("/wt/a/target/debug/app")], 11: [Path("/wt/b"), Path("/usr/bin/python3")]}
        with patch.object(STORAGE.subprocess, "check_output", return_value=listing), \
                patch.object(STORAGE, "process_places", return_value=(places, set(), {14})) as asked:
            self.assertEqual(STORAGE.process_table(), [
                STORAGE.Process(10, "target/debug/app --serve", (Path("/wt/a"), Path("/wt/a/target/debug/app")), False),
                STORAGE.Process(11, "python3 server.py", (Path("/wt/b"), Path("/usr/bin/python3")), False)])
            self.assertEqual(asked.call_args.args[0], [10, 11, 14],
                             "this process, another user's and a zombie are left out; the exited pid is dropped")
        with patch.object(STORAGE.subprocess, "check_output", return_value=listing), \
                patch.object(STORAGE, "process_places", return_value=None):
            self.assertIsNone(STORAGE.process_table(), "unreadable places make every worktree busy")

    def test_a_live_pid_missing_a_place_is_blind_whatever_its_command_names(self):
        listing = self.listing((10, None, "S", "python3 server.py"), (11, None, "S", "/usr/bin/python3 server.py"),
                               (12, None, "S", "target/debug/app"))
        # One place read, one not, for a live pid: blind, an absolute
        # interpreter included (it says where python is, not where the
        # script runs); a pid that has gone is no process at all.
        read = ({10: [Path("/usr/bin/python3")], 11: [Path("/usr/bin/python3")]}, {10, 11}, {12})
        with patch.object(STORAGE.subprocess, "check_output", return_value=listing), \
                patch.object(STORAGE, "process_places", return_value=read):
            self.assertEqual(STORAGE.process_table(), [
                STORAGE.Process(10, "python3 server.py", (Path("/usr/bin/python3"),), True),
                STORAGE.Process(11, "/usr/bin/python3 server.py", (Path("/usr/bin/python3"),), True)])

    def test_proc_reads_each_place_and_tells_unreadable_from_exited(self):
        with tempfile.TemporaryDirectory() as temporary:
            proc = Path(temporary)

            def pid(number, state=None, **links):
                (proc / str(number)).mkdir()
                if state is not None:
                    # The command name may hold spaces and parentheses.
                    (proc / str(number) / "stat").write_text(f"{number} (a (b) c) {state} 1 1 1\n")
                for name, target in links.items():
                    os.symlink(target, proc / str(number) / name)
            pid(10, "S", cwd="/wt/a", exe="/wt/a/target/debug/app")
            # 11 lives, but its cwd cannot be read (as a permission error leaves it).
            pid(11, "S", exe="/usr/bin/python3")
            # 13 is a zombie: no places, and nothing left that works anywhere.
            pid(13, "Z")
            # 14's state cannot be read either: taken as alive.
            pid(14, None, cwd="/wt/d")
            # 15 works in a directory removed under it.
            pid(15, "R", cwd="/wt/c (deleted)", exe="/wt/c/app")
            self.assertEqual(STORAGE.process_places([10, 11, 12, 13, 14, 15], proc=proc), (
                {10: [Path("/wt/a"), Path("/wt/a/target/debug/app")], 11: [Path("/usr/bin/python3")],
                 14: [Path("/wt/d")], 15: [Path("/wt/c"), Path("/wt/c/app")]},
                {11, 14}, {12, 13}))

    def test_lsof_records_tell_the_working_directory_from_the_executable(self):
        listing = ("p10\nfcwd\nn/wt/a\nftxt\nn/wt/a/target/debug/app\nftxt\nn/usr/lib/dyld\n"
                   "p11\nftxt\nn/usr/bin/python3\n"
                   # An error text in place of a path, and a name under no descriptor, read nothing.
                   "p12\nfcwd\nncwd info error: permission denied\nn/stray\nftxt\nn/bin/sh\n")
        places, seen = {}, {}
        STORAGE.read_lsof(listing, places, seen)
        self.assertEqual(places, {10: [Path("/wt/a"), Path("/wt/a/target/debug/app"), Path("/usr/lib/dyld")],
                                  11: [Path("/usr/bin/python3")], 12: [Path("/bin/sh")]})
        self.assertEqual(seen, {10: {"cwd", "txt"}, 11: {"txt"}, 12: {"txt"}})

    def lsof_places(self, pids, scan, again, gone=()):
        """process_places through lsof with a scan of every process, the
        by-pid answers, and the pids that have ended; returns the result
        and the selections lsof was asked for."""
        asked = []

        def lsof(*selection):
            asked.append(selection)
            if not selection:
                return scan
            wanted = selection[2].split(",")
            return "".join(again.get(int(number), "") for number in wanted)
        no_proc = Path(tempfile.gettempdir()) / "no-proc-here"
        with patch.object(STORAGE.shutil, "which", return_value="/usr/sbin/lsof"), \
                patch.object(STORAGE, "lsof_records", lsof), \
                patch.object(STORAGE, "ended", lambda pids: set(gone) & set(pids)):
            result = REAL_PROCESS_PLACES(pids, proc=no_proc)
        return result, asked

    def test_a_pid_the_scan_passed_is_asked_about_again_and_read_there(self):
        scan = "p10\nfcwd\nn/wt/a\nftxt\nn/wt/a/target/debug/app\np12\nftxt\nn/usr/bin/python3\n"
        # 11 was not in the scan at all; asked on its own, its cwd is read.
        again = {11: "p11\nfcwd\nn/wt/b\nftxt\nn/usr/bin/python3\n", 12: "p12\nftxt\nn/usr/bin/python3\n"}
        (places, unread, exited), asked = self.lsof_places([10, 11, 12, 13], scan, again, gone={13})
        self.assertEqual(asked, [(), ("-a", "-p", "11,12,13")], "only the pids the scan did not place are asked again")
        self.assertEqual(places[11], [Path("/wt/b"), Path("/usr/bin/python3")])
        # 12 has a txt record and no cwd, by the scan and by pid: unread, so blind.
        self.assertEqual(unread, {12})
        self.assertEqual(exited, {13})
        self.assertNotIn(10, unread | exited)
        self.assertEqual(places[12], [Path("/usr/bin/python3")], "a place read twice is listed once")

    def test_lsof_absent_or_failing_reads_nothing(self):
        no_proc = Path(tempfile.gettempdir()) / "no-proc-here"
        with patch.object(STORAGE.shutil, "which", return_value=None):
            self.assertIsNone(STORAGE.process_places([10], proc=no_proc))
        with patch.object(STORAGE.shutil, "which", return_value="/usr/sbin/lsof"), \
                patch.object(STORAGE, "lsof_records", return_value=None):
            self.assertIsNone(STORAGE.process_places([10], proc=no_proc))
        # A by-pid question that cannot be asked leaves the pid unread, never placed.
        answers = iter(["p10\nfcwd\nn/wt/a\nftxt\nn/bin/sh\n", None])
        with patch.object(STORAGE.shutil, "which", return_value="/usr/sbin/lsof"), \
                patch.object(STORAGE, "lsof_records", lambda *selection: next(answers)), \
                patch.object(STORAGE, "ended", return_value=set()):
            self.assertEqual(STORAGE.process_places([10, 11], proc=no_proc)[1], {11})
        # lsof's exit status 1 still carries what it read.
        failing = subprocess.CalledProcessError(1, ["lsof"], output="p10\nfcwd\nn/wt/a\n")
        with patch.object(STORAGE.subprocess, "check_output", side_effect=failing) as called:
            self.assertEqual(STORAGE.lsof_records("-a", "-p", "10"), "p10\nfcwd\nn/wt/a\n")
        self.assertEqual(called.call_args.args[0], ["lsof", "-a", "-p", "10", "-d", "cwd,txt", "-F", "pfn"])
        with patch.object(STORAGE.subprocess, "check_output", side_effect=subprocess.TimeoutExpired(["lsof"], 120)):
            self.assertIsNone(STORAGE.lsof_records())

    def test_a_pid_has_ended_only_when_the_kernel_says_so_or_it_is_a_zombie(self):
        def kill(pid, signal):
            self.assertEqual(signal, 0)
            if pid == 13:
                raise ProcessLookupError(pid)
            if pid == 14:
                raise PermissionError(pid)
        zombie = SimpleNamespace(stdout="   11 Z\n   12 S+\n   14 R\n")
        with patch.object(STORAGE.os, "kill", kill), \
                patch.object(STORAGE.subprocess, "run", return_value=zombie) as ps:
            self.assertEqual(STORAGE.ended([11, 12, 13, 14]), {11, 13})
        self.assertEqual(ps.call_args.args[0], ["ps", "-o", "pid=,stat=", "-p", "11,12,14"])
        # A ps that answers for none, or cannot run, finds no zombie: the
        # pids that exist are taken as alive.
        for failure in (SimpleNamespace(stdout=""), subprocess.TimeoutExpired(["ps"], 60)):
            with patch.object(STORAGE.os, "kill", kill), \
                    patch.object(STORAGE.subprocess, "run", side_effect=[failure] if isinstance(failure, Exception) else None,
                                 return_value=failure):
                self.assertEqual(STORAGE.ended([11, 12, 13, 14]), {13})
        # Signal 0 to pid 0 or below would address a process group: never sent.
        with patch.object(STORAGE.os, "kill", side_effect=AssertionError("signalled a group")), \
                patch.object(STORAGE.subprocess, "run", return_value=SimpleNamespace(stdout="")):
            self.assertEqual(STORAGE.ended([0]), set())

    def test_unreadable_places_keep_every_cache_through_process_table_and_decide(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary).resolve()
            (base / "gone/target").mkdir(parents=True)
            records = [record(base / "main", "main"), record(base / "gone", "feature/a")]
            caches = {base / "gone/target": STORAGE.GIB}
            places = STORAGE.process_places

            def judge(reader, command="/usr/bin/python3 server.py"):
                with patch.object(STORAGE.subprocess, "check_output", return_value=self.listing((10, None, "S", command))), \
                        patch.object(STORAGE, "process_places", reader):
                    table = STORAGE.process_table()
                return table, STORAGE.plan_prune(
                    records, caches, current_root=base / "elsewhere", current_target=base / "elsewhere/target",
                    leases=set(), processes=table, branch_state=lambda entry: "merged", lock_held=lambda cache: False)

            # /proc: an absolute interpreter whose exe is read and whose cwd is
            # not, the process alive: blind, every cache kept.
            proc = base / "proc"
            (proc / "10").mkdir(parents=True)
            (proc / "10/stat").write_text("10 (python3) S 1 1 1\n")
            os.symlink("/usr/bin/python3", proc / "10/exe")
            table, (prunable, kept) = judge(lambda pids: places(pids, proc=proc))
            self.assertEqual(table, [STORAGE.Process(10, "/usr/bin/python3 server.py", (Path("/usr/bin/python3"),), True)])
            self.assertEqual(prunable, [])
            self.assertEqual(kept[0][2], "process 10 (python3) runs somewhere that cannot be read; it may be here")

            def through_lsof(scan, again, gone=()):
                def reader(pids):
                    return self.lsof_places(pids, scan, again, gone)[0]
                return reader
            # lsof: a txt record and no cwd, by the scan and by pid: blind.
            txt_only = "p10\nftxt\nn/usr/bin/python3\n"
            _, (prunable, kept) = judge(through_lsof(txt_only, {10: txt_only}))
            self.assertEqual(prunable, [])
            self.assertIn("cannot be read", kept[0][2])
            # lsof: not in the scan, not read by pid, still alive: blind.
            _, (prunable, kept) = judge(through_lsof("", {}))
            self.assertEqual(prunable, [])
            self.assertIn("cannot be read", kept[0][2])
            # The by-pid question reads what the scan passed: placed elsewhere, the cache may go;
            # placed in the worktree, it stays.
            elsewhere = f"p10\nfcwd\nn{base}/elsewhere\nftxt\nn/usr/bin/python3\n"
            _, (prunable, _) = judge(through_lsof("", {10: elsewhere}))
            self.assertEqual(len(prunable), 1)
            inside = f"p10\nfcwd\nn{base}/gone/src\nftxt\nn/usr/bin/python3\n"
            _, (prunable, kept) = judge(through_lsof("", {10: inside}), command="python3 server.py")
            self.assertEqual(prunable, [])
            self.assertEqual(kept[0][2], "process 10 (python3) runs in it")
            # Not read, but ended by then: no process, the cache may go.
            table, (prunable, _) = judge(through_lsof(txt_only, {}, gone={10}))
            self.assertEqual(table, [])
            self.assertEqual(len(prunable), 1)

    def test_this_machine_places_a_process_where_it_runs(self):
        if not Path("/proc").is_dir() and not shutil.which("lsof"):
            self.skipTest("neither /proc nor lsof here")
        with tempfile.TemporaryDirectory() as temporary:
            worktree = Path(temporary).resolve() / "wt"
            (worktree / "target").mkdir(parents=True)
            # A relative command in the worktree: only the kernel says where it is.
            child = subprocess.Popen(["sleep", "30"], cwd=worktree)
            try:
                table = STORAGE.process_table()
                self.assertIsNotNone(table)
                mine = [entry for entry in table if entry.pid == child.pid]
                self.assertEqual(len(mine), 1, "the child is listed")
                self.assertFalse(mine[0].blind)
                self.assertTrue(any(STORAGE.within(place.resolve(), worktree) for place in mine[0].places), mine[0])
                prunable, kept = STORAGE.plan_prune(
                    [record(Path(temporary) / "main", "main"), record(worktree, "feature/a")], {worktree / "target": 1},
                    current_root=Path(temporary) / "elsewhere", current_target=Path(temporary) / "elsewhere/target",
                    leases=set(), processes=table, branch_state=lambda entry: "merged", lock_held=lambda cache: False)
                self.assertEqual(prunable, [])
                self.assertEqual(len(kept), 1)
            finally:
                child.kill()
                child.wait()

    def test_a_cargo_lock_somebody_holds_is_seen(self):
        fcntl = __import__("fcntl")
        with tempfile.TemporaryDirectory() as temporary:
            cache = Path(temporary) / "target"
            (cache / "debug").mkdir(parents=True)
            lock = cache / "debug/.cargo-lock"
            lock.write_bytes(b"")
            self.assertFalse(STORAGE.build_lock_held(cache))
            # A second descriptor holds the lock, as a running cargo would; one
            # process's flock is not exclusive against itself, so hold it from
            # a child.
            holder = subprocess.Popen([
                "python3", "-c",
                "import fcntl, sys, time; f = open(sys.argv[1], 'rb'); fcntl.flock(f, fcntl.LOCK_EX); "
                "print('held', flush=True); time.sleep(30)", str(lock)], stdout=subprocess.PIPE, text=True)
            try:
                self.assertEqual(holder.stdout.readline().strip(), "held")
                self.assertTrue(STORAGE.build_lock_held(cache))
            finally:
                holder.kill()
                holder.wait()
                holder.stdout.close()
            del fcntl


class PruneRun(unittest.TestCase):
    """main() with --prune: a dry run removes nothing and names sizes; a real
    run removes exactly the prunable caches."""

    def run_main(self, argv, records, caches, leases, processes, state, leases_later=None, cli=None, build_lock_held=None):
        out, err = io.StringIO(), io.StringIO()
        self.calls = []

        def fake_cli(*args, **kwargs):
            self.calls.append(list(args))
            return cli(*args) if cli else {"claim": "lease-known\n"}.get(args[0], "")

        lock_check = build_lock_held if build_lock_held is not None else (lambda _cache: False)
        with patch.object(STORAGE.sys, "argv", ["build_storage.py", *argv]), \
                patch.object(STORAGE, "measure", return_value=(Path("/nowhere/target"), records, caches)), \
                patch.object(STORAGE, "lease_resources", side_effect=[leases, *(leases_later or [leases] * 8)]), \
                patch.object(STORAGE, "process_table", return_value=processes), \
                patch.object(STORAGE, "Branches", lambda: SimpleNamespace(state=lambda entry: state)), \
                patch.object(STORAGE, "build_lock_held", side_effect=lock_check), \
                patch.object(STORAGE, "cli", fake_cli), \
                patch.dict(os.environ, {"AGENTDOCKER_CAMPAIGN_WAIT": "1"}), \
                redirect_stdout(out), redirect_stderr(err):
            os.environ.pop("AGENTDOCKER_CAMPAIGN_LEASE", None)
            os.environ.pop("AGENTDOCKER_AGENT_ID", None)
            code = STORAGE.main()
        return code, out.getvalue(), err.getvalue()

    def tree(self, base, names):
        for name in names:
            (base / name / "target/debug").mkdir(parents=True)
            (base / name / "target/debug/out").write_text("x")

    def test_dry_run_lists_sizes_and_removes_nothing_and_a_real_run_removes_only_the_candidates(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary).resolve()
            gone, busy = base / "gone", base / "busy"
            for root in (gone, busy):
                (root / "target/debug").mkdir(parents=True)
                (root / "target/debug/out").write_text("x")
            records = [record(base / "main", "main"), record(gone, "feature/done"), record(busy, "feature/busy")]
            caches = {gone / "target": 2 * STORAGE.GIB, busy / "target": STORAGE.GIB}
            leases = {f"path:{busy}"}
            code, out, err = self.run_main(["--prune", "--dry-run"], records, caches, leases, [], "merged")
            self.assertEqual(code, 0, err)
            self.assertIn("registered worktree caches use 3.0 GiB", out)
            self.assertIn(f"would remove   2.00 GiB  {gone}  (target)", out)
            self.assertIn(f"keeping        1.00 GiB  {busy}  (target): lease path:{busy} is live", out)
            self.assertTrue((gone / "target/debug/out").exists(), "a dry run removed something")
            self.assertEqual(self.calls, [], "a dry run takes no build slot")
            code, out, err = self.run_main(["--prune"], records, caches, leases, [], "merged")
            self.assertEqual(code, 0, err)
            self.assertIn(f"removed   2.00 GiB  {gone / 'target'}", out)
            self.assertIn("freed 2.0 GiB", out)
            self.assertFalse((gone / "target").exists())
            self.assertTrue((busy / "target/debug/out").exists(), "a leased cache was removed")
            self.assertTrue(gone.exists(), "only the cache goes, never the worktree")
            # The slot was held across the removal, as the session when the
            # daemon knows it, and released after.
            self.assertEqual([call[0] for call in self.calls], ["claim", "release"])
            self.assertEqual(self.calls[0][1], STORAGE.CAMPAIGN)
            self.assertEqual(self.calls[1][1], "lease-known")

    def test_a_lease_appearing_between_the_plan_and_the_removal_keeps_the_cache(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary).resolve()
            self.tree(base, ["first", "second"])
            first, second = base / "first", base / "second"
            records = [record(base / "main", "main"), record(first, "feature/a"), record(second, "feature/b")]
            caches = {first / "target": STORAGE.GIB, second / "target": STORAGE.GIB}
            # Nobody holds anything at the plan; by the time the second
            # worktree's turn comes, somebody has taken it.
            code, out, err = self.run_main(["--prune"], records, caches, set(), [], "merged",
                                           leases_later=[set(), {f"path:{second}"}])
            self.assertEqual(code, 0, err)
            self.assertFalse((first / "target").exists())
            self.assertTrue((second / "target/debug/out").exists(), "a cache leased after the plan was removed")
            self.assertIn(f"skipped   1.00 GiB  {second}: lease path:{second} is live (changed since the plan)", out)
            self.assertIn("freed 1.0 GiB", out)
            self.assertIn(f"keeping        1.00 GiB  {second}", out)

    def test_prune_holding_one_build_slot_skips_a_worktree_building_in_the_other_slot(self):
        # Under [build] slots >= 2, prune holding one task:local-cargo-campaign
        # slot no longer guarantees no other build runs on the machine. The
        # active worktree's own path lease, Cargo .cargo-lock, or folder flock
        # (and --seed-from's package lock + folder flock) must each keep prune
        # out while an unrelated merged worktree is still cleaned.
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary).resolve()
            self.tree(base, ["idle", "leased-wt", "locked-wt", "flocked-wt"])
            idle = base / "idle"
            leased = base / "leased-wt"
            locked = base / "locked-wt"
            flocked = base / "flocked-wt"
            records = [
                record(base / "main", "main"),
                record(idle, "feature/idle"),
                record(leased, "feature/leased"),
                record(locked, "feature/locked"),
                record(flocked, "feature/flocked"),
            ]
            caches = {
                idle / "target": STORAGE.GIB,
                leased / "target": STORAGE.GIB,
                locked / "target": STORAGE.GIB,
                flocked / "target": STORAGE.GIB,
            }
            # Another campaign already holds slot 1 while prune claims slot 2;
            # `leased` has a live path lease, `locked` holds Cargo's .cargo-lock,
            # and `flocked` holds the checkout advisory flock in a child process
            # (as a concurrent --seed-from or prune does).
            leases = {"task:local-cargo-campaign", f"path:{leased}"}

            holder = subprocess.Popen(
                [
                    sys.executable,
                    "-c",
                    "import fcntl, os, sys, time; "
                    "fd = os.open(sys.argv[1], os.O_RDONLY); "
                    "fcntl.flock(fd, fcntl.LOCK_EX); "
                    "print('held', flush=True); time.sleep(30)",
                    str(flocked),
                ],
                stdout=subprocess.PIPE,
                text=True,
            )
            try:
                self.assertEqual(holder.stdout.readline().strip(), "held")
                code, out, err = self.run_main(
                    ["--prune"],
                    records,
                    caches,
                    leases,
                    [],
                    "merged",
                    build_lock_held=lambda cache: cache == locked / "target",
                )
            finally:
                holder.kill()
                holder.wait()
                holder.stdout.close()

            self.assertEqual(code, 0, err)
            self.assertFalse((idle / "target").exists(), "idle merged cache should be pruned")
            self.assertTrue((leased / "target/debug/out").exists(), "leased building worktree skipped")
            self.assertTrue((locked / "target/debug/out").exists(), "cargo-locked building worktree skipped")
            self.assertTrue((flocked / "target/debug/out").exists(), "flocked worktree skipped")
            self.assertIn(f"keeping        1.00 GiB  {leased}", out)
            self.assertIn(f"keeping        1.00 GiB  {locked}", out)
            self.assertIn(f"skipped   1.00 GiB  {flocked}", out)

    def test_an_unnamed_prune_registers_itself_for_the_slot_and_ends_its_agent(self):
        def daemon(*args):
            if args[0] == "claim" and "--as" not in args:
                raise subprocess.CalledProcessError(2, args, stderr="Error: cannot tell which agent this is; give --as\n")
            return {"register": "transient-id\n", "claim": "lease-1\n"}.get(args[0], "")
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary).resolve()
            self.tree(base, ["gone"])
            records = [record(base / "main", "main"), record(base / "gone", "feature/a")]
            code, _, err = self.run_main(["--prune"], records, {base / "gone/target": STORAGE.GIB}, set(), [], "merged", cli=daemon)
            self.assertEqual(code, 0, err)
            self.assertFalse((base / "gone/target").exists())
            self.assertEqual([call[:1] + [a for a in call if a in ("--as", "transient-id", "lease-1")] for call in self.calls],
                             [["claim"], ["register"], ["claim", "--as", "transient-id"],
                              ["release", "lease-1", "--as", "transient-id"], ["deregister", "--as", "transient-id"]])

    def test_a_slot_somebody_holds_or_no_daemon_prunes_nothing(self):
        def held(*args):
            if args[0] == "claim":
                raise subprocess.CalledProcessError(3, args, stderr="Error: task:local-cargo-campaign is held by somebody (conflict)\n")
            return ""
        def gone(*args):
            raise FileNotFoundError("agentdocker")
        for daemon, message in ((held, "held by another campaign"), (gone, "no daemon answers")):
            with tempfile.TemporaryDirectory() as temporary:
                base = Path(temporary).resolve()
                self.tree(base, ["gone"])
                records = [record(base / "main", "main"), record(base / "gone", "feature/a")]
                code, _, err = self.run_main(["--prune"], records, {base / "gone/target": STORAGE.GIB}, set(), [], "merged", cli=daemon)
                self.assertEqual(code, 1)
                self.assertIn(message, err)
                self.assertIn("nothing pruned", err)
                self.assertTrue((base / "gone/target/debug/out").exists(), "a cache went without the slot")
                self.assertNotIn("release", [call[0] for call in self.calls])

    def test_a_slot_the_caller_holds_is_not_taken_again(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary).resolve()
            self.tree(base, ["gone"])
            records = [record(base / "main", "main"), record(base / "gone", "feature/a")]
            with patch.dict(os.environ, {"AGENTDOCKER_CAMPAIGN_LEASE": "off"}):
                with patch.object(STORAGE.os.environ, "pop", lambda key, default=None: None):
                    code, _, err = self.run_main(["--prune"], records, {base / "gone/target": STORAGE.GIB}, set(), [], "merged")
            self.assertEqual(code, 0, err)
            self.assertFalse((base / "gone/target").exists())
            self.assertEqual(self.calls, [])

    def test_a_blind_process_blocks_the_prune_and_is_named(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary).resolve()
            self.tree(base, ["gone"])
            records = [record(base / "main", "main"), record(base / "gone", "feature/a")]
            blind = [STORAGE.Process(30, "python3 server.py", (Path("/usr/bin/python3"),), True)]
            for argv in (["--prune", "--dry-run"], ["--prune"]):
                code, out, err = self.run_main(argv, records, {base / "gone/target": STORAGE.GIB}, set(), blind, "merged")
                self.assertEqual(code, 0, err)
                self.assertIn("process 30 (python3) cannot be placed", out)
                self.assertIn("nothing is prunable while it runs", out)
                self.assertIn("prunable: nothing" if "--dry-run" in argv else "pruning: nothing", out)
                self.assertTrue((base / "gone/target/debug/out").exists())
                self.assertEqual(self.calls, [], "no build slot is taken for nothing")

    def test_a_ps_that_fails_or_hangs_prunes_nothing(self):
        for failure in (subprocess.CalledProcessError(1, "ps"), subprocess.TimeoutExpired("ps", 60)):
            with tempfile.TemporaryDirectory() as temporary:
                base = Path(temporary).resolve()
                self.tree(base, ["gone"])
                records = [record(base / "main", "main"), record(base / "gone", "feature/a")]
                with patch.object(STORAGE.subprocess, "check_output", side_effect=failure):
                    processes = STORAGE.process_table()
                self.assertIsNone(processes)
                code, out, err = self.run_main(["--prune"], records, {base / "gone/target": STORAGE.GIB},
                                               set(), processes, "merged")
                self.assertEqual(code, 0, err)
                self.assertIn("pruning: nothing", out)
                self.assertTrue((base / "gone/target/debug/out").exists())

    def test_a_git_that_hangs_is_unknown_never_a_branch_that_is_gone(self):
        hang = subprocess.TimeoutExpired("git", 60)
        entry = {"branch": "feature/a", "head": "abc"}
        with patch.object(STORAGE.subprocess, "check_output", side_effect=hang):
            self.assertEqual(STORAGE.Branches().state(entry), "unknown", "no main tip")
        branches = STORAGE.Branches.__new__(STORAGE.Branches)
        branches.root, branches.main_tip = ".", "def"
        with patch.object(STORAGE.subprocess, "check_output", side_effect=hang):
            self.assertEqual(branches.state(entry), "unknown", "not absent")
        with patch.object(STORAGE.subprocess, "check_output", return_value="abc\n"), \
                patch.object(STORAGE.subprocess, "run", side_effect=hang):
            self.assertEqual(branches.state(entry), "unknown")

    def test_no_daemon_prunes_nothing_and_says_so(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary).resolve()
            (base / "gone/target").mkdir(parents=True)
            records = [record(base / "main", "main"), record(base / "gone", "feature/done")]
            code, out, _ = self.run_main(["--prune"], records, {base / "gone/target": STORAGE.GIB}, None, [], "merged")
            self.assertEqual(code, 0)
            self.assertIn("no daemon answers", out)
            self.assertIn("pruning: nothing", out)
            self.assertTrue((base / "gone/target").exists())

    def test_dry_run_needs_prune(self):
        with patch.object(STORAGE.sys, "argv", ["build_storage.py", "--dry-run"]), redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                STORAGE.main()


LOCK = """version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["helper", "serde"]

[[package]]
name = "helper"
version = "0.1.0"

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "00"

[[package]]
name = "syn"
version = "2.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "00"
"""


class SeedCache(unittest.TestCase):
    """`--seed-from`: a checkout's cache is started from another's with the
    builds of the packages that come from elsewhere, and with nothing built
    from a checkout's own files."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.base = Path(folder.name).resolve()
        self.warm, self.new = self.base / "warm", self.base / "new"
        for root in (self.warm, self.new):
            root.mkdir()
            (root / "Cargo.lock").write_text(LOCK)
        # A cache as Cargo leaves it: a folder a package, the lock, the
        # incremental state and a binary; beside them a folder an older
        # Cargo left and one of a package the lock no longer names.
        self.profile = self.warm / "target/debug"
        for name in ("app", "helper", "serde", "syn", "serde-0123456789abcdef", "dropped"):
            unit = self.profile / "build" / name / "1a2b3c4d5e6f7a8b"
            (unit / "fingerprint").mkdir(parents=True)
            (unit / "out").mkdir()
            (unit / "fingerprint/invoked.timestamp").write_text("built for " + name)
            (unit / "out/lib.rlib").write_text(name)
        (self.profile / "incremental/app-1").mkdir(parents=True)
        (self.profile / ".cargo-lock").write_text("")
        (self.profile / "app").write_text("a binary")
        (self.warm / "target/CACHEDIR.TAG").write_text("Signature: 8a477f597d28d172789f06886806bc55\n")

    def seed(self, **more):
        return STORAGE.seed_cache(self.warm, self.warm / "target", self.new, self.new / "target", **more)

    def refused(self, **more):
        with self.assertRaises(STORAGE.SeedRefused) as raised:
            self.seed(**more)
        return str(raised.exception)

    def test_a_seed_brings_what_comes_from_elsewhere_and_nothing_a_checkout_builds_itself(self):
        stamp = self.profile / "build/serde/1a2b3c4d5e6f7a8b/fingerprint/invoked.timestamp"
        os.utime(stamp, (1_700_000_000, 1_700_000_000))
        (self.profile / "build/syn/1a2b3c4d5e6f7a8b/out/link").symlink_to("lib.rlib")

        brought, own, others = self.seed()

        self.assertEqual((brought, own, others), (["serde", "syn"], ["app", "helper"], 2))
        made = self.new / "target/debug"
        self.assertEqual(sorted(entry.name for entry in (made / "build").iterdir()), ["serde", "syn"])
        self.assertEqual((made / "build/serde/1a2b3c4d5e6f7a8b/out/lib.rlib").read_text(), "serde")
        # Times are kept: Cargo tells a fresh unit by them.
        self.assertEqual((made / "build/serde/1a2b3c4d5e6f7a8b/fingerprint/invoked.timestamp").stat().st_mtime, 1_700_000_000)
        self.assertTrue((made / "build/syn/1a2b3c4d5e6f7a8b/out/link").is_symlink())
        # Nothing else of the profile comes: no incremental state, no binary.
        self.assertEqual(sorted(entry.name for entry in made.iterdir()), [".cargo-lock", "build"])
        self.assertEqual((self.new / "target/CACHEDIR.TAG").read_text(), (self.warm / "target/CACHEDIR.TAG").read_text())
        # The source is as it was.
        self.assertEqual(len(list((self.profile / "build").iterdir())), 6)

    def test_a_package_either_checkout_builds_from_its_own_files_is_left_out(self):
        # Here `serde` is a path dependency of the warm checkout: its build
        # there came from that checkout's files, whatever this one's lock says.
        (self.warm / "Cargo.lock").write_text(LOCK.replace(
            'name = "serde"\nversion = "1.0.0"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\nchecksum = "00"\n',
            'name = "serde"\nversion = "1.0.0"\n'))
        self.assertEqual(self.seed(), (["syn"], ["app", "helper", "serde"], 2))

        # And a package this checkout's lock does not take from elsewhere is
        # not brought on the warm one's word.
        shutil.rmtree(self.new / "target")
        (self.warm / "Cargo.lock").write_text(LOCK)
        (self.new / "Cargo.lock").write_text(LOCK.split('[[package]]\nname = "syn"')[0])
        self.assertEqual(self.seed(), (["serde"], ["app", "helper"], 3))

    def test_a_build_running_in_either_checkout_refuses_the_seed(self):
        import fcntl
        # Cargo holds the lock shared while it builds.
        with open(self.profile / ".cargo-lock", "rb") as held:
            fcntl.flock(held, fcntl.LOCK_SH)
            self.assertIn("a Cargo build is running", self.refused())
            # Refused before anything is made.
            self.assertFalse((self.new / "target").exists())
        (self.new / "target/debug").mkdir(parents=True)
        (self.new / "target/debug/.cargo-lock").write_text("")
        with open(self.new / "target/debug/.cargo-lock", "rb") as held:
            fcntl.flock(held, fcntl.LOCK_SH)
            self.assertIn("a Cargo build is running", self.refused())
            self.assertFalse((self.new / "target/debug/build").exists())
        self.assertEqual(self.seed()[0], ["serde", "syn"])

    def test_no_build_starts_in_either_checkout_while_the_copy_is_made(self):
        import fcntl
        locks = [self.profile / ".cargo-lock", self.new / "target/debug/.cargo-lock"]

        def free(lock):
            # What a starting Cargo asks for: the lock, shared.
            with open(lock, "rb") as handle:
                try:
                    fcntl.flock(handle, fcntl.LOCK_SH | fcntl.LOCK_NB)
                except BlockingIOError:
                    return False
                fcntl.flock(handle, fcntl.LOCK_UN)
                return True

        seen = []

        def copy(sources, into):
            seen.append([free(lock) for lock in locks])
            STORAGE.copy_units(sources, into)

        self.seed(copy=copy)
        self.assertEqual(seen, [[False, False]])
        self.assertEqual([free(lock) for lock in locks], [True, True])

    def test_a_checkout_that_has_built_is_not_seeded(self):
        unit = self.new / "target/debug/build/app/9f"
        unit.mkdir(parents=True)
        self.assertIn("holds build output already", self.refused())
        self.assertEqual([entry.name for entry in (self.new / "target/debug/build").iterdir()], ["app"])
        # An empty build folder is no build.
        shutil.rmtree(self.new / "target/debug/build/app")
        self.assertEqual(self.seed()[0], ["serde", "syn"])

    def test_what_cannot_be_told_or_trusted_is_refused_and_nothing_is_made(self):
        cases = []
        (self.new / "Cargo.lock").unlink()
        cases.append(("cannot be read", self.refused()))
        (self.new / "Cargo.lock").write_text("[[package]\n")
        cases.append(("cannot be read", self.refused()))
        (self.new / "Cargo.lock").write_text('[[package]]\nversion = "1"\n')
        cases.append(("cannot be read", self.refused()))
        (self.new / "Cargo.lock").write_text('[[package]]\nname = "app"\nversion = "1"\n')
        cases.append(("no build of a package this checkout takes from elsewhere", self.refused()))
        (self.new / "Cargo.lock").write_text(LOCK)
        (self.new / "target").symlink_to(self.base)
        cases.append(("is a symbolic link", self.refused()))
        (self.new / "target").unlink()
        shutil.move(self.profile / "build", self.base / "elsewhere")
        cases.append(("has no debug build to seed from", self.refused()))
        (self.profile / "build").symlink_to(self.base / "elsewhere")
        cases.append(("is a symbolic link", self.refused()))
        (self.profile / "build").unlink()
        shutil.move(self.base / "elsewhere", self.profile / "build")
        (self.profile / ".cargo-lock").unlink()
        cases.append(("has no Cargo lock to hold", self.refused()))
        for expected, message in cases:
            self.assertIn(expected, message)
        self.assertFalse((self.new / "target").exists())

    def test_a_folder_that_is_a_link_is_not_followed(self):
        shutil.move(self.profile / "build/syn", self.base / "syn-elsewhere")
        (self.profile / "build/syn").symlink_to(self.base / "syn-elsewhere")
        self.assertEqual(self.seed()[0], ["serde"])
        self.assertFalse((self.new / "target/debug/build/syn").exists())

    def test_a_copy_that_fails_leaves_nothing_of_itself(self):
        def copy(sources, into):
            (into / "serde").mkdir()
            raise OSError(28, "No space left on device", str(into))

        message = self.refused(copy=copy)
        self.assertIn("the copy failed (OSError)", message)
        self.assertNotIn(str(self.base), message)
        self.assertFalse((self.new / "target/debug/build").exists())
        # And the lock it held is let go: the next seed goes through.
        self.assertEqual(self.seed()[0], ["serde", "syn"])

    def test_a_cp_that_cannot_clone_is_followed_by_a_plain_copy(self):
        into = self.base / "into"
        into.mkdir()
        sources = [self.profile / "build/serde", self.profile / "build/syn"]
        calls = []

        def cp(command, **_):
            calls.append(command[0])
            # It had begun before it failed, in a folder whose mode it kept:
            # one its owner may not write to.
            (into / "serde/kept").mkdir(parents=True)
            (into / "serde/half").write_text("")
            (into / "serde/kept/half").write_text("")
            (into / "serde/kept").chmod(0o555)
            return SimpleNamespace(returncode=1)

        with patch.object(STORAGE.sys, "platform", "linux"), patch.object(STORAGE.subprocess, "run", cp):
            STORAGE.copy_units(sources, into)
        self.assertEqual(calls, ["cp"])
        self.assertEqual(sorted(entry.name for entry in into.iterdir()), ["serde", "syn"])
        self.assertFalse((into / "serde/half").exists())
        self.assertFalse((into / "serde/kept").exists())
        self.assertEqual((into / "syn/1a2b3c4d5e6f7a8b/out/lib.rlib").read_text(), "syn")
        # A system with neither flavour of cp copies plainly from the start.
        shutil.rmtree(into)
        into.mkdir()
        with patch.object(STORAGE.sys, "platform", "sunos5"), \
                patch.object(STORAGE.subprocess, "run", side_effect=AssertionError("no cp is asked")):
            STORAGE.copy_units(sources, into)
        self.assertEqual(sorted(entry.name for entry in into.iterdir()), ["serde", "syn"])

    @unittest.skipUnless(sys.platform == "darwin" and shutil.which("xattr"), "the backup mark is macOS's")
    def test_a_target_the_seed_makes_is_kept_out_of_backups_as_cargos_own_is(self):
        mark = STORAGE.BACKUP_EXCLUSION
        subprocess.run(["xattr", "-w", mark, "com.apple.backupd", str(self.warm / "target")], check=True)
        self.seed()
        self.assertEqual(subprocess.run(["xattr", "-p", mark, str(self.new / "target")],
                                        capture_output=True, text=True).stdout.strip(), "com.apple.backupd")

    def test_a_failed_copy_takes_back_folders_it_copied_read_only(self):
        # A copy keeps modes, and a folder its owner may not write to keeps
        # its entries: the unit below is such a folder in the warm cache.
        unit = self.profile / "build/serde/1a2b3c4d5e6f7a8b"
        (unit / "out").chmod(0o555)
        unit.chmod(0o555)
        self.addCleanup(lambda: [path.chmod(0o755) for path in (unit, unit / "out") if path.exists()])

        def copy(sources, into):
            STORAGE.copy_units(sources, into)
            self.assertEqual((into / "serde/1a2b3c4d5e6f7a8b").stat().st_mode & 0o777, 0o555)
            raise OSError(28, "No space left on device", str(into))

        message = self.refused(copy=copy)
        self.assertIn("what it had made is removed", message)
        # It is: nothing is left for the next seed to trip over.
        self.assertFalse((self.new / "target/debug/build").exists())
        self.assertEqual(self.seed()[0], ["serde", "syn"])
        self.assertEqual((self.new / "target/debug/build/serde/1a2b3c4d5e6f7a8b/out/lib.rlib").read_text(), "serde")

    def test_a_cleanup_that_cannot_finish_says_what_is_left_and_what_to_do(self):
        def copy(sources, into):
            (into / "serde").mkdir()
            raise OSError(28, "No space left on device", str(into))

        with patch.object(STORAGE, "remove_copied", side_effect=PermissionError(1, "Operation not permitted")):
            with self.assertRaises(STORAGE.SeedLeft) as raised:
                self.seed(copy=copy)
            message = str(raised.exception)
            self.assertIn("could not all be removed (PermissionError)", message)
            self.assertIn(f"{self.new / 'target/debug/build'} is left partly filled", message)
            self.assertIn(f"Remove {self.new / 'target'} before a build there or another seed", message)
            # The command says that, and does not say that nothing was seeded.
            shutil.rmtree(self.new / "target")
            with patch.object(STORAGE, "copy_units", copy):
                code, out, err = self.run_main(["--seed-from", str(self.warm)])
        self.assertEqual((code, out), (1, ""))
        self.assertIn("is left partly filled", err)
        self.assertNotIn("nothing was seeded", err)

    def test_a_copied_tree_is_removed_whatever_modes_it_kept_and_nothing_outside_it(self):
        tree, outside = self.base / "copied", self.base / "outside"
        (tree / "read-only/inner").mkdir(parents=True)
        (tree / "unreadable").mkdir()
        outside.mkdir()
        for path in (tree / "read-only/inner/file", tree / "read-only/file", tree / "unreadable/file", outside / "kept"):
            path.write_text("x")
        (tree / "read-only/out").symlink_to(outside)
        (tree / "read-only/inner").chmod(0o555)
        (tree / "read-only").chmod(0o555)
        (tree / "unreadable").chmod(0o000)
        STORAGE.remove_copied(tree)
        self.assertFalse(tree.exists())
        self.assertEqual((outside / "kept").read_text(), "x")
        # A tree that is not there is no failure.
        STORAGE.remove_copied(tree)

    def test_a_checkout_is_held_by_one_at_a_time(self):
        with STORAGE.checkout_held(self.warm) as first:
            self.assertIsNone(first)
            with STORAGE.checkout_held(self.warm) as second:
                self.assertEqual(second, "has a prune or another seed at work on its cache")
            # Another checkout is nobody's business.
            with STORAGE.checkout_held(self.new) as other:
                self.assertIsNone(other)
        with STORAGE.checkout_held(self.warm) as again:
            self.assertIsNone(again)
        with STORAGE.checkout_held(self.base / "gone") as missing:
            self.assertIn("its folder cannot be opened (FileNotFoundError)", missing)

    def prune(self, hold=None):
        """A real `--prune` in which the warm checkout is prunable by every
        test `decide` makes; `hold` runs at the last question of the last
        judgement, the one made right before the cache is removed (the plan
        asked the same question once before it)."""
        out, err = io.StringIO(), io.StringIO()
        records = [record(self.base / "main"), record(self.warm, branch="warm"), record(self.new, branch="new")]
        caches = {self.warm / "target": 2 * STORAGE.GIB}
        asked = []

        def last_question(cache):
            asked.append(cache)
            if hold is not None and len(asked) == 2:
                hold()
            return False

        with patch.object(STORAGE.sys, "argv", ["build_storage.py", "--prune"]), \
                patch.object(STORAGE, "measure", return_value=(Path("/nowhere/target"), records, caches)), \
                patch.object(STORAGE, "lease_resources", return_value=set()), \
                patch.object(STORAGE, "process_table", return_value=[]), \
                patch.object(STORAGE, "Branches", lambda: SimpleNamespace(state=lambda entry: "merged")), \
                patch.object(STORAGE, "build_lock_held", last_question), \
                patch.object(STORAGE, "cli", lambda *args, **kwargs: {"claim": "lease-known\n"}.get(args[0], "")), \
                redirect_stdout(out), redirect_stderr(err):
            code = STORAGE.main()
        return code, out.getvalue(), err.getvalue()

    def test_a_prune_and_a_seed_never_work_on_one_cache_together(self):
        # A seed is copying from the warm checkout when a prune, which would
        # remove that checkout's cache, comes to it: the prune leaves it.
        pruned = []

        def copy(sources, into):
            pruned.append(self.prune())
            STORAGE.copy_units(sources, into)

        self.assertEqual(self.seed(copy=copy)[0], ["serde", "syn"])
        code, out, _ = pruned[0]
        self.assertEqual(code, 0)
        self.assertIn(f"skipped   2.00 GiB  {self.warm}: it has a prune or another seed at work on its cache", out)
        self.assertNotIn("removed", out)
        # The copy was whole: its source was there to the end.
        self.assertEqual((self.new / "target/debug/build/syn/1a2b3c4d5e6f7a8b/out/lib.rlib").read_text(), "syn")
        self.assertTrue((self.profile / "build/serde").is_dir())

        # The other way round: a prune has judged the warm checkout for the
        # last time and is about to remove its cache when a seed from it
        # starts. The seed is refused, and makes nothing; the prune goes on.
        shutil.rmtree(self.new / "target")
        refusals = []

        def seed_now():
            refusals.append(self.refused())

        code, out, _ = self.prune(hold=seed_now)
        self.assertEqual(code, 0)
        self.assertEqual(refusals, [f"{self.warm} has a prune or another seed at work on its cache"])
        self.assertFalse((self.new / "target").exists())
        self.assertIn(f"removed   2.00 GiB  {self.warm / 'target'}", out)
        self.assertFalse((self.warm / "target").exists())

    def test_a_prune_leaves_a_cache_a_seed_is_filling(self):
        # The checkout being seeded is one a prune would empty: it has an
        # older cache of another profile, a merged branch and no lease.
        (self.new / "target/release").mkdir(parents=True)
        (self.new / "target/release/old").write_text("x")
        pruned = []

        def copy(sources, into):
            out, err = io.StringIO(), io.StringIO()
            records = [record(self.base / "main"), record(self.warm, branch="warm"), record(self.new, branch="new")]
            with patch.object(STORAGE.sys, "argv", ["build_storage.py", "--prune"]), \
                    patch.object(STORAGE, "measure", return_value=(Path("/nowhere/target"), records,
                                                                   {self.new / "target": STORAGE.GIB})), \
                    patch.object(STORAGE, "lease_resources", return_value=set()), \
                    patch.object(STORAGE, "process_table", return_value=[]), \
                    patch.object(STORAGE, "Branches", lambda: SimpleNamespace(state=lambda entry: "merged")), \
                    patch.object(STORAGE, "build_lock_held", return_value=False), \
                    patch.object(STORAGE, "cli", lambda *args, **kwargs: {"claim": "lease-known\n"}.get(args[0], "")), \
                    redirect_stdout(out), redirect_stderr(err):
                pruned.append((STORAGE.main(), out.getvalue()))
            STORAGE.copy_units(sources, into)

        self.assertEqual(self.seed(copy=copy)[0], ["serde", "syn"])
        self.assertEqual(pruned[0][0], 0)
        self.assertIn(f"{self.new}: it has a prune or another seed at work on its cache", pruned[0][1])
        self.assertTrue((self.new / "target/release/old").exists())
        self.assertTrue((self.new / "target/debug/build/serde").is_dir())

    def run_main(self, argv, *, target=None, free=100, worktrees=None):
        out, err = io.StringIO(), io.StringIO()
        records = [record(root) for root in (worktrees if worktrees is not None else [self.base / "main", self.warm, self.new])]
        with patch.object(STORAGE.sys, "argv", ["build_storage.py", *argv]), \
                patch.object(STORAGE, "ROOT", self.new), \
                patch.object(STORAGE, "registered_worktrees", return_value=records), \
                patch.object(STORAGE, "cargo_target_directory", return_value=target or self.new / "target"), \
                patch.object(STORAGE.shutil, "disk_usage", return_value=SimpleNamespace(free=free * STORAGE.GIB)), \
                redirect_stdout(out), redirect_stderr(err):
            code = STORAGE.main()
        return code, out.getvalue(), err.getvalue()

    def test_the_command_seeds_this_checkout_from_the_worktree_named_and_says_what_it_brought(self):
        code, out, err = self.run_main(["--seed-from", str(self.warm)])
        self.assertEqual((code, err), (0, ""))
        self.assertIn(f"seeded {self.new / 'target/debug'} from {self.warm / 'target/debug'}", out)
        self.assertIn("the builds of 2 packages that come from elsewhere", out)
        self.assertIn("the checkouts' own packages (app, helper)", out)
        self.assertIn("and 2 folders this checkout's Cargo.lock does not name", out)
        self.assertTrue((self.new / "target/debug/build/serde").is_dir())

    def test_the_command_reads_a_relative_name_where_it_is_run(self):
        before = os.getcwd()
        os.chdir(self.new)
        try:
            code, out, _ = self.run_main(["--seed-from", "../warm"])
        finally:
            os.chdir(before)
        self.assertEqual(code, 0, out)

    def test_the_command_refuses_what_is_no_other_checkout_of_the_repository_or_has_no_room(self):
        for argv, more, expected in (
                (["--seed-from", str(self.base / "stranger")], {}, "is not a checkout of this repository"),
                (["--seed-from", str(self.new)], {}, "that is this checkout"),
                (["--seed-from", str(self.warm)], {"target": self.warm / "target"}, "both checkouts build in one target directory"),
                (["--seed-from", str(self.warm), "--minimum-free-gib", "20"], {"free": 19}, "less than 20 GiB is free"),
        ):
            with self.subTest(expected=expected):
                code, out, err = self.run_main(argv, **more)
                self.assertEqual((code, out), (1, ""))
                self.assertIn(expected, err)
                self.assertIn("nothing was seeded", err)
                self.assertFalse((self.new / "target").exists())

    def test_a_failure_nobody_foresaw_says_nothing_was_seeded_and_names_no_path(self):
        out, err = io.StringIO(), io.StringIO()
        with patch.object(STORAGE.sys, "argv", ["build_storage.py", "--seed-from", str(self.warm)]), \
                patch.object(STORAGE, "registered_worktrees", side_effect=OSError(13, "permission denied", str(self.base))), \
                redirect_stdout(out), redirect_stderr(err):
            self.assertEqual(STORAGE.main(), 1)
        self.assertIn("cannot seed the cache (PermissionError); nothing was seeded", err.getvalue())
        self.assertNotIn(str(self.base), err.getvalue())

    def test_seeding_and_pruning_are_separate_runs(self):
        with patch.object(STORAGE.sys, "argv", ["build_storage.py", "--seed-from", "x", "--prune"]), redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                STORAGE.main()


@unittest.skipUnless(os.name == "posix" and shutil.which("cargo") and shutil.which("git"), "needs Cargo and git")
class SeedUnderCargo(unittest.TestCase):
    """The seed as Cargo takes it: a real build of a small workspace, with a
    dependency from a git repository standing for everything that comes from
    elsewhere."""

    def cargo(self, root, *args):
        env = {key: value for key, value in os.environ.items()
               if not key.startswith(("AGENTDOCKER_", "CARGO_BUILD_", "CARGO_TARGET_")) and key not in ("CARGO_NET_OFFLINE", "RUSTC_WRAPPER")}
        env["CARGO_HOME"] = str(self.base / "cargo-home")
        return subprocess.run(["cargo", *args], cwd=root, env=env, capture_output=True, text=True, timeout=600)

    def checkout(self, name, says):
        root = self.base / name
        (root / "app/src").mkdir(parents=True)
        (root / "Cargo.toml").write_text('[workspace]\nmembers = ["app"]\nresolver = "2"\n')
        (root / "app/Cargo.toml").write_text(
            '[package]\nname = "seed-app"\nversion = "0.1.0"\nedition = "2021"\n\n'
            f'[dependencies]\nseed-dep = {{ git = "{(self.base / "dep").as_uri()}" }}\n')
        (root / "app/src/main.rs").write_text(f'fn main() {{ println!("{says} says {{}}", seed_dep::word()); }}\n')
        # The toolchain this repository builds with, whose layout the seed reads.
        shutil.copy2(ROOT / "rust-toolchain.toml", root / "rust-toolchain.toml")
        return root

    def test_cargo_builds_a_seeded_checkouts_own_crates_and_nothing_else(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.base = Path(folder.name).resolve()
        dep = self.base / "dep"
        (dep / "src").mkdir(parents=True)
        (dep / "Cargo.toml").write_text('[package]\nname = "seed-dep"\nversion = "0.1.0"\nedition = "2021"\n')
        # Its build script writes into its own output folder, which a seed
        # moves: Cargo has to find it again from the new place.
        (dep / "build.rs").write_text(
            'fn main() {\n    let out = std::env::var("OUT_DIR").unwrap();\n'
            '    std::fs::write(format!("{out}/made.rs"), "pub const MADE: &str = \\"the dependency\\";").unwrap();\n'
            '    println!("cargo:rerun-if-changed=build.rs");\n}\n')
        (dep / "src/lib.rs").write_text(
            'include!(concat!(env!("OUT_DIR"), "/made.rs"));\npub fn word() -> &\'static str { MADE }\n')
        git_env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_SYSTEM=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        git = ["git", "-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"]
        for command in (["init", "-q", "-b", "main"], ["add", "."], ["commit", "-q", "-m", "a dependency"]):
            subprocess.run([*git, *command], cwd=dep, env=git_env, stdin=subprocess.DEVNULL, check=True, capture_output=True, timeout=60)

        warm = self.checkout("warm", "warm")
        built = self.cargo(warm, "build")
        self.assertEqual(built.returncode, 0, built.stderr)
        # The new checkout's files are older than the warm one's output, as
        # those of a worktree made before the warm one last built are: the
        # case in which Cargo takes a copied unit of the other checkout's own
        # crate as fresh.
        new = self.checkout("new", "new")
        shutil.copy2(warm / "Cargo.lock", new / "Cargo.lock")
        for path in [new, *new.rglob("*")]:
            os.utime(path, (1_700_000_000, 1_700_000_000))

        brought, own, others = STORAGE.seed_cache(warm, warm / "target", new, new / "target")
        self.assertEqual((brought, own, others), (["seed-dep"], ["seed-app"], 0))

        rebuilt = self.cargo(new, "build", "--message-format=json")
        self.assertEqual(rebuilt.returncode, 0, rebuilt.stderr)
        fresh = {"own": set(), "elsewhere": set()}
        for line in rebuilt.stdout.splitlines():
            try:
                message = json.loads(line)
            except ValueError:
                continue
            if message.get("reason") == "compiler-artifact":
                whose = "own" if Path(message["manifest_path"]).resolve().is_relative_to(new) else "elsewhere"
                fresh[whose].add(message["fresh"])
        # Everything from elsewhere was taken from the seed; everything of
        # the checkout's own was built from its own files.
        self.assertEqual(fresh, {"own": {False}, "elsewhere": {True}})
        said = subprocess.run([str(new / "target/debug/seed-app")], capture_output=True, text=True, timeout=60)
        self.assertEqual(said.stdout.strip(), "new says the dependency")


class VerifyReport(unittest.TestCase):
    def test_verify_reports_prunable_caches_after_the_run_without_pruning_or_failing_it(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder).resolve()
            (root / "scripts").mkdir()
            shutil.copy2(ROOT / "scripts/verify.sh", root / "scripts/verify.sh")
            log = root / "storage.log"
            # The stand-in preflight records how it was called; its report
            # run fails, which must not fail the verification.
            (root / "scripts/build_storage.py").write_text(
                "import sys, os\n"
                "open(os.environ['STORAGE_LOG'], 'a').write(' '.join(sys.argv[1:]) + '\\n')\n"
                "sys.exit(1 if '--prune' in sys.argv else 0)\n")
            binary = root / "bin"; binary.mkdir()
            cargo = binary / "cargo"
            cargo.write_text("#!/bin/sh\necho cargo >> \"$STORAGE_LOG\"\n")
            cargo.chmod(0o700)
            # The run looks for the tools its mode needs before anything else.
            nextest = binary / "cargo-nextest"; nextest.write_text("#!/bin/sh\n"); nextest.chmod(0o700)
            env = {k: v for k, v in os.environ.items() if not k.startswith("AGENTDOCKER_")}
            env.update(PATH=str(binary) + os.pathsep + os.environ["PATH"], STORAGE_LOG=str(log), CI="1")
            result = subprocess.run(["bash", "scripts/verify.sh", "test"], cwd=root, env=env,
                                    capture_output=True, text=True, timeout=30)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(log.read_text().splitlines(), ["", "cargo", "cargo", "--prune --dry-run"])
            self.assertIn("the cache report is unavailable", result.stderr)
