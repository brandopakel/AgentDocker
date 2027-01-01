"""A TCP socket opened after GUI startup must still fail graphical acceptance."""
import importlib.util
import io
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("desktop_smoke", ROOT / "scripts/desktop_smoke.py")
SMOKE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SMOKE)
WORKFLOW_SPEC = importlib.util.spec_from_file_location("iced_workflow_smoke", ROOT / "scripts/iced_workflow_smoke.py")
WORKFLOW = importlib.util.module_from_spec(WORKFLOW_SPEC)
with patch.dict(sys.modules, {"desktop_smoke": SMOKE}):
    WORKFLOW_SPEC.loader.exec_module(WORKFLOW)


class TransportFailureEvidence(unittest.TestCase):
    def setUp(self):
        platform = patch.object(SMOKE.sys, "platform", "darwin")
        platform.start()
        self.addCleanup(platform.stop)

    def test_capture_write_failure_preserves_the_transport_refusal(self):
        process = SimpleNamespace(pid=42, poll=lambda: None)
        failed = subprocess.CompletedProcess([], 2, "", "inspection refused")
        with tempfile.TemporaryDirectory() as directory, patch.object(SMOKE.shutil, "which", return_value="lsof"), patch.object(SMOKE.subprocess, "run", return_value=failed), patch.object(Path, "write_text", side_effect=OSError("disk full")):
            with self.assertRaises(SMOKE.TransportCheckFailed) as caught:
                SMOKE.check_no_tcp([process], time.monotonic() + 5, Path(directory))
        self.assertEqual(caught.exception.observation["stderr"], "inspection refused")
        self.assertEqual(caught.exception.observation["capture_error"], "disk full")

    def test_failed_inspector_records_bounded_output_and_process_exit(self):
        process = SimpleNamespace(pid=42, poll=lambda: 0)
        failed = subprocess.CompletedProcess([], 2, "", "permission denied\n" + "x" * 4096)
        with tempfile.TemporaryDirectory() as directory, patch.object(SMOKE.shutil, "which", return_value="lsof"), patch.object(SMOKE.subprocess, "run", return_value=failed):
            capture = Path(directory) / "capture"
            with self.assertRaises(SMOKE.TransportCheckFailed) as caught:
                SMOKE.check_no_tcp([process], time.monotonic() + 5, capture)
            evidence = json.loads((capture / "transport-failure.json").read_text())
            self.assertEqual(evidence, caught.exception.observation)
            self.assertEqual(evidence["reason"], "transport could not be checked")
            self.assertEqual(evidence["pid"], 42)
            self.assertEqual(evidence["returncode"], 2)
            self.assertEqual(evidence["process_status"], 0)
            self.assertIn("permission denied", evidence["stderr"])
            self.assertLess(len(evidence["stderr"]), 2100)
            self.assertTrue(evidence["stderr"].endswith("[truncated]"))

    def test_timeout_retains_partial_byte_output_and_fails(self):
        process = SimpleNamespace(pid=43, poll=lambda: None)
        timeout = subprocess.TimeoutExpired("lsof", 5, output=b"partial\xff", stderr=b"inspection stalled")
        with patch.object(SMOKE.shutil, "which", return_value="lsof"), patch.object(SMOKE.subprocess, "run", side_effect=timeout):
            with self.assertRaises(SMOKE.TransportCheckFailed) as caught:
                SMOKE.check_no_tcp([process], time.monotonic() + 5)
        self.assertEqual(caught.exception.observation["reason"], "lsof timed out")
        self.assertIn("partial", caught.exception.observation["stdout"])
        self.assertEqual(caught.exception.observation["stderr"], "inspection stalled")
        self.assertIsNone(caught.exception.observation["process_status"])


class LinuxProcTransport(unittest.TestCase):
    def setUp(self):
        spec = importlib.util.spec_from_file_location("proc_tcp", ROOT / "scripts/proc_tcp.py")
        self.proc = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.proc)
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.process = self.root / "42"
        for name in ["fd", "net", "ns"]:
            (self.process / name).mkdir(parents=True)
        (self.process / "ns/net").symlink_to("net:[123]")
        (self.process / "fd/5").symlink_to("socket:[700]")
        (self.process / "net/tcp").write_text("sl local_address rem_address st queues times uid timeout inode\n")
        (self.process / "net/tcp6").write_text("sl local_address rem_address st queues times uid timeout inode\n")
        (self.process / "net/unix").write_text("Num RefCount Protocol Flags Type St Inode Path\n0: 2 0 0 1 1 700 /tmp/雪.sock\n")

    def test_unix_socket_is_classified_without_reading_filesystem_mounts(self):
        self.assertEqual(self.proc.inspect(42, self.root), {"tcp": False, "socket_count": 1})

    def test_missing_tcp6_evidence_refuses_even_with_only_unix_descriptors(self):
        (self.process / "net/tcp6").unlink()
        with self.assertRaises(FileNotFoundError):
            self.proc.inspect(42, self.root)

    def test_tcp4_and_tcp6_are_rejected_even_when_other_sockets_are_unclassified(self):
        (self.process / "fd/6").symlink_to("socket:[999]")
        for table in ["tcp", "tcp6"]:
            with self.subTest(table=table):
                path = self.process / "net" / table
                path.write_text("sl local_address rem_address st queues times uid timeout inode\n0: 00000000:0001 00000000:0000 0A 0:0 0:0 0 501 0 700\n")
                self.assertTrue(self.proc.inspect(42, self.root)["tcp"])
                path.write_text("sl inode\n")

    def test_missing_malformed_oversized_and_unclassified_evidence_refuses(self):
        table = self.process / "net/tcp"
        for data in [b"", b"unexpected header\n", b"sl inode\ntruncated\n", b"x" * (self.proc.MAX_BYTES + 1)]:
            with self.subTest(data_length=len(data)):
                table.write_bytes(data)
                with self.assertRaises(ValueError):
                    self.proc.inspect(42, self.root)
        table.unlink()
        with self.assertRaises(FileNotFoundError):
            self.proc.inspect(42, self.root)
        table.write_text("sl inode\n")
        (self.process / "net/unix").write_text("Num RefCount Protocol Flags Type St Inode Path\n")
        with self.assertRaisesRegex(ValueError, "could not be classified"):
            self.proc.inspect(42, self.root)

    def test_socket_table_bracketing_classifies_closing_unix_but_retains_tcp_evidence(self):
        # The observed descriptor can close before the second kernel table read.
        # A TCP observation on either side still defeats a non-TCP classification.
        for before, after, expected in [
                ((set(), {"700"}), (set(), set()), False),
                ((set(), set()), (set(), {"700"}), False),
                (({"700"}, set()), (set(), {"700"}), True),
                ((set(), {"700"}), ({"700"}, set()), True)]:
            with self.subTest(before=before, after=after), patch.object(self.proc, "socket_tables", side_effect=[before, after]):
                self.assertEqual(self.proc.inspect(42, self.root)["tcp"], expected)
        with patch.object(self.proc, "socket_tables", return_value=(set(), set())):
            with self.assertRaisesRegex(ValueError, "1 unknown after 8 samples"):
                self.proc.inspect(42, self.root)
        with patch.object(self.proc, "MAX_FDS", 0):
            with self.assertRaisesRegex(ValueError, "descriptor count"):
                self.proc.inspect(42, self.root)

    def test_proc_disappears_before_wait_status_without_claiming_a_live_sample(self):
        missing = subprocess.CompletedProcess([], 2, "", json.dumps({
            "error": "FileNotFoundError", "detail": "kernel observation unavailable"}) + "\n")
        process = SimpleNamespace(pid=42, poll=lambda: None, wait=Mock(return_value=0))
        with patch.object(SMOKE.sys, "platform", "linux"), patch.object(SMOKE.subprocess, "run", return_value=missing), tempfile.TemporaryDirectory() as directory:
            capture = Path(directory)
            SMOKE.check_no_tcp([process], time.monotonic() + 5, capture)
            record = json.loads((capture / "transport-exit.jsonl").read_text())
            self.assertEqual(record["pid"], 42)
            self.assertEqual(record["process_status"], 0)
            self.assertFalse(record["live_transport_observation"])
            self.assertGreater(process.wait.call_args.kwargs["timeout"], 0)
            self.assertLessEqual(process.wait.call_args.kwargs["timeout"], 0.1)

    def test_daemon_exit_during_transport_observation_cannot_pass_with_window_exit(self):
        daemon = SimpleNamespace(pid=41, poll=Mock(side_effect=[None, 0]))
        window = SimpleNamespace(pid=42, poll=lambda: 0)
        with patch.object(SMOKE, "check_no_tcp"):
            with self.assertRaisesRegex(RuntimeError, "fixture daemon exited"):
                SMOKE.wait_window(daemon, window, timeout=5)

    def test_missing_proc_for_a_still_live_child_remains_a_refusal(self):
        missing = subprocess.CompletedProcess([], 2, "", json.dumps({
            "error": "FileNotFoundError", "detail": "kernel observation unavailable"}) + "\n")
        process = SimpleNamespace(pid=42, poll=lambda: None,
                                  wait=Mock(side_effect=subprocess.TimeoutExpired("child", 0.1)))
        with patch.object(SMOKE.sys, "platform", "linux"), patch.object(SMOKE.subprocess, "run", return_value=missing):
            with self.assertRaises(SMOKE.TransportCheckFailed):
                SMOKE.check_no_tcp([process], time.monotonic() + 5)
        process.wait.assert_called_once()

    def test_malformed_observation_is_not_excused_by_child_exit(self):
        process = SimpleNamespace(pid=42, poll=lambda: 0, wait=Mock())
        errors = ["not JSON", json.dumps({"error": "FileNotFoundError", "detail": "unexpected"})]
        for error in errors:
            with self.subTest(error=error), patch.object(SMOKE.sys, "platform", "linux"), patch.object(SMOKE.subprocess, "run", return_value=subprocess.CompletedProcess([], 2, "", error)):
                with self.assertRaises(SMOKE.TransportCheckFailed):
                    SMOKE.check_no_tcp([process], time.monotonic() + 5)
        process.wait.assert_not_called()

    def test_permission_refusal_records_only_an_independently_confirmed_exit(self):
        error = {"error": "PermissionError", "detail": "kernel observation unavailable"}
        refused = subprocess.CompletedProcess([], 2, "", json.dumps(error))
        for already_exited in (False, True):
            process = SimpleNamespace(pid=42, poll=lambda: 0 if already_exited else None,
                                      wait=Mock(return_value=0))
            with self.subTest(already_exited=already_exited), patch.object(SMOKE.sys, "platform", "linux"), patch.object(SMOKE.subprocess, "run", return_value=refused), tempfile.TemporaryDirectory() as directory:
                capture = Path(directory)
                SMOKE.check_no_tcp([process], time.monotonic() + 5, capture)
                record = json.loads((capture / "transport-exit.jsonl").read_text())
                self.assertEqual(record["inspector_error"], error)
                self.assertEqual(record["process_status"], 0)
                self.assertFalse(record["live_transport_observation"])
                self.assertFalse((capture / "transport-failure.json").exists())
                if already_exited:
                    process.wait.assert_not_called()
                else:
                    self.assertLessEqual(process.wait.call_args.kwargs["timeout"], 0.1)

    def test_permission_refusal_for_live_process_still_fails(self):
        refused = subprocess.CompletedProcess([], 2, "", json.dumps({
            "error": "PermissionError", "detail": "kernel observation unavailable"}))
        process = SimpleNamespace(pid=42, poll=lambda: None,
                                  wait=Mock(side_effect=subprocess.TimeoutExpired("child", 0.1)))
        with patch.object(SMOKE.sys, "platform", "linux"), patch.object(SMOKE.subprocess, "run", return_value=refused):
            with self.assertRaises(SMOKE.TransportCheckFailed):
                SMOKE.check_no_tcp([process], time.monotonic() + 5)

    def test_permission_exit_observation_does_not_hide_nonzero_window_exit(self):
        clean = subprocess.CompletedProcess([], 0, '{"tcp": false, "socket_count": 0}', "")
        refused = subprocess.CompletedProcess([], 2, "", json.dumps({
            "error": "PermissionError", "detail": "kernel observation unavailable"}))
        daemon = SimpleNamespace(pid=41, poll=lambda: None)
        window = SimpleNamespace(pid=42, poll=lambda: 7)
        with patch.object(SMOKE.sys, "platform", "linux"), patch.object(SMOKE.subprocess, "run", side_effect=[clean, refused]):
            with self.assertRaisesRegex(RuntimeError, "graphical acceptance failed"):
                SMOKE.wait_window(daemon, window, timeout=5)

    def test_linux_inspector_failure_is_not_converted_into_no_tcp(self):
        process = SimpleNamespace(pid=42, poll=lambda: None)
        failed = subprocess.CompletedProcess([], 2, "", "unclassified")
        with patch.object(SMOKE.sys, "platform", "linux"), patch.object(SMOKE.subprocess, "run", return_value=failed), tempfile.TemporaryDirectory() as directory:
            with self.assertRaises(SMOKE.TransportCheckFailed) as caught:
                SMOKE.check_no_tcp([process], time.monotonic() + 5, Path(directory))
            self.assertEqual(caught.exception.observation["method"], "linux-proc")
            self.assertEqual(caught.exception.observation["reason"], "transport could not be checked")
            self.assertEqual(caught.exception.observation["stderr"], "unclassified")

    def test_malformed_linux_reply_never_claims_tcp_or_a_clean_observation(self):
        process = SimpleNamespace(pid=42, poll=lambda: None)
        for output in ["{}", "null", '{"tcp": "false"}', "not JSON", '{"tcp": false}',
                       '{"tcp": false, "socket_count": true}', '{"tcp": false, "socket_count": -1}',
                       '{"tcp": false, "socket_count": 4097}']:
            with self.subTest(output=output), patch.object(SMOKE.sys, "platform", "linux"), patch.object(SMOKE.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, output, "")):
                with self.assertRaises(SMOKE.TransportCheckFailed) as caught:
                    SMOKE.check_no_tcp([process], time.monotonic() + 5)
                self.assertEqual(caught.exception.observation["reason"], "transport could not be checked")

    def test_linux_reply_accepts_the_exact_descriptor_budget(self):
        process = SimpleNamespace(pid=42, poll=lambda: None)
        report = subprocess.CompletedProcess([], 0, '{"tcp": false, "socket_count": 4096}', "")
        with patch.object(SMOKE.sys, "platform", "linux"), patch.object(SMOKE.subprocess, "run", return_value=report):
            SMOKE.check_no_tcp([process], time.monotonic() + 5)

    def test_linux_inspector_timeout_refuses_with_evidence(self):
        process = SimpleNamespace(pid=42, poll=lambda: None)
        with patch.object(SMOKE.sys, "platform", "linux"), patch.object(SMOKE.subprocess, "run", side_effect=subprocess.TimeoutExpired("proc_tcp", 5)):
            with self.assertRaises(SMOKE.TransportCheckFailed) as caught:
                SMOKE.check_no_tcp([process], time.monotonic() + 5)
        self.assertEqual(caught.exception.observation["reason"], "linux-proc timed out")

    @unittest.skipUnless(sys.platform.startswith("linux"), "actual Linux proc observation")
    def test_actual_owned_unix_socket_process_passes(self):
        child = subprocess.Popen([sys.executable, "-c", "import socket,time; s=socket.socket(socket.AF_UNIX); s.bind('\\0agentdocker-transport-fixture-'+str(__import__('os').getpid())); print('ready',flush=True); time.sleep(15)"], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            import select
            self.assertTrue(select.select([child.stdout], [], [], 5)[0])
            self.assertEqual(child.stdout.readline().strip(), "ready")
            SMOKE.check_no_tcp([child], time.monotonic() + 5)
        finally:
            SMOKE.stop(child)
            child.stdout.close()
        self.assertIsNotNone(child.poll())


class WorkflowFailureEvidence(unittest.TestCase):
    def test_a_closed_or_unencodable_diagnostic_stream_keeps_the_original_exception(self):
        for error in (ValueError("closed stream"), UnicodeEncodeError("ascii", "\u2603", 0, 1, "not representable")):
            with self.subTest(error=type(error).__name__):
                primary = RuntimeError("original workflow refusal")
                stream = Mock()
                stream.write.side_effect = error
                report = {"result": "failed", "error": str(primary)}
                with tempfile.TemporaryDirectory() as directory, patch.object(WORKFLOW, "stop", side_effect=OSError("stop failed")), patch.object(sys, "stderr", stream):
                    with self.assertRaises(RuntimeError) as caught:
                        try:
                            raise primary
                        finally:
                            WORKFLOW.finish_smoke(Mock(), None, "socket", report, Path(directory), time.monotonic(), sys.exc_info()[1])
                self.assertIs(caught.exception, primary)
                self.assertTrue(stream.write.called)

    def test_workflow_stops_its_supervised_fixtures_before_daemon_shutdown(self):
        daemon = Mock()
        daemon.poll.return_value = None
        with tempfile.TemporaryDirectory() as directory, patch.object(WORKFLOW, "rpc") as rpc:
            WORKFLOW.finish_smoke(None, daemon, "socket", {}, Path(directory), time.monotonic(), None)
        self.assertEqual([call.args[1] for call in rpc.call_args_list], [
            {"op": "prepare_daemon_stop", "stop_agents": True},
            {"op": "shutdown"},
        ])
        daemon.wait.assert_called_once()

    def test_secondary_cleanup_and_report_failures_keep_the_original_exception(self):
        primary = RuntimeError("original workflow refusal")
        window, daemon = Mock(), Mock()
        daemon.poll.return_value = None
        report = {"result": "failed", "error": str(primary)}
        with tempfile.TemporaryDirectory() as directory, patch.object(WORKFLOW, "stop", side_effect=OSError("stop failed")) as stop, patch.object(WORKFLOW, "rpc", side_effect=OSError("shutdown refused")), patch.object(Path, "write_text", side_effect=OSError("disk full")), patch.object(sys, "stderr", new=io.StringIO()):
            with self.assertRaises(RuntimeError) as caught:
                try:
                    raise primary
                finally:
                    WORKFLOW.finish_smoke(window, daemon, "socket", report, Path(directory), time.monotonic(), sys.exc_info()[1])
        self.assertIs(caught.exception, primary)
        self.assertEqual([call.args[0] for call in stop.call_args_list], [window, daemon])
        self.assertEqual([error["stage"] for error in report["cleanup_errors"]], ["window cleanup", "daemon shutdown", "daemon cleanup", "result report"])
        self.assertEqual(report["error"], str(primary))

    def test_cleanup_failure_invalidates_an_otherwise_passing_result(self):
        report = {"result": "passed"}
        with tempfile.TemporaryDirectory() as directory, patch.object(WORKFLOW, "stop", side_effect=OSError("stop failed")):
            with self.assertRaisesRegex(RuntimeError, "cleanup failed"):
                WORKFLOW.finish_smoke(Mock(), None, "socket", report, Path(directory), time.monotonic(), None)
            recorded = json.loads((Path(directory) / "result.json").read_text())
        self.assertEqual(recorded["result"], "failed")
        self.assertEqual(recorded["cleanup_errors"][0]["stage"], "window cleanup")


@unittest.skipUnless(sys.platform.startswith("linux") or shutil.which("lsof"), "native transport acceptance requires Linux proc or lsof")
class DesktopTransport(unittest.TestCase):
    def test_delayed_tcp_listener_is_rejected_and_owned_children_are_stopped(self):
        children = []
        try:
            for script in ["import time; time.sleep(15)",
                           "import socket,time; time.sleep(0.3); s=socket.socket(); s.bind(('127.0.0.1',0)); s.listen(); time.sleep(15)"]:
                children.append(subprocess.Popen([sys.executable, "-c", script], stdin=subprocess.DEVNULL,
                                                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
            with tempfile.TemporaryDirectory() as directory:
                capture = Path(directory)
                with self.assertRaisesRegex(SMOKE.TransportCheckFailed, "TCP socket"):
                    SMOKE.wait_window(*children, capture, timeout=5)
                evidence = json.loads((capture / "transport-failure.json").read_text())
                self.assertEqual(evidence["reason"], "TCP socket reported")
                self.assertEqual(evidence["pid"], children[1].pid)
                self.assertEqual(evidence["returncode"], 0)
                self.assertIn("TCP", evidence["stdout"])
        finally:
            for child in children:
                SMOKE.stop(child)
        self.assertTrue(all(child.poll() is not None for child in children))


if __name__ == "__main__":
    unittest.main()
