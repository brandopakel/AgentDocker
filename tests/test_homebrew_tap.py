"""Homebrew tap publication must fail on refused writes and prove tokens before tagging."""
import base64
from contextlib import redirect_stderr, redirect_stdout
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import io
import os
from pathlib import Path
import re
import subprocess
import tempfile
import threading
import unittest
from urllib.parse import parse_qs, urlparse

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location(
    "publish_tap", ROOT / "packaging/homebrew/publish_tap.py"
)
TAP = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(TAP)

SAMPLE_FORMULA = """class Agentdocker < Formula
  desc "Coordinate AI coding agents on one machine"
  version "0.2.0"
end
"""


def _isolated_git_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_CONFIG_SYSTEM": "/dev/null",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0",
    }
    if extra:
        env.update(extra)
    return env


def isolated_test_git(cwd: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [
            "git",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            *args,
        ],
        cwd=cwd,
        env=_isolated_git_env(),
        check=True,
        capture_output=True,
        text=True,
    )


def _init_bare_tap(root: Path, initial_formula: str | None = None) -> Path:
    bare = root / "tap.git"
    subprocess.run(
        ["git", "init", "--bare", "-b", "main", str(bare)],
        env=_isolated_git_env(),
        check=True,
        capture_output=True,
        text=True,
    )
    seed = root / "seed"
    subprocess.run(
        ["git", "clone", str(bare), str(seed)],
        env=_isolated_git_env(),
        check=True,
        capture_output=True,
        text=True,
    )
    formula = seed / "Formula" / "agentdocker.rb"
    formula.parent.mkdir(parents=True, exist_ok=True)
    formula.write_text(
        initial_formula
        or 'class Agentdocker < Formula\n  version "0.1.0"\nend\n',
        encoding="utf-8",
    )
    isolated_test_git(seed, "add", "Formula/agentdocker.rb")
    isolated_test_git(seed, "commit", "-m", "agentdocker v0.1.0")
    isolated_test_git(seed, "push", "-u", "origin", "HEAD:refs/heads/main")
    return bare


def _pkt_line(payload: bytes) -> bytes:
    return f"{len(payload) + 4:04x}".encode("ascii") + payload


class _SmartHttpTapServer:
    """Minimal Git smart-HTTP server exercising real `git` auth and push flows.

    Mirrors a public GitHub tap repository: `git-upload-pack` (clone/ls-remote)
    can succeed anonymously when `require_read_auth=False`, while
    `git-receive-pack` always challenges for HTTP Basic auth and enforces write
    authorization (`401` on invalid/expired tokens, `403` on read-only tokens).
    """

    def __init__(
        self,
        bare: Path,
        *,
        write_token: str = "valid-write-token",
        readonly_token: str = "valid-readonly-token",
        require_read_auth: bool = False,
    ):
        self.bare = bare
        self.write_token = write_token
        self.readonly_token = readonly_token
        self.require_read_auth = require_read_auth
        self.requests: list[tuple[str, str, str | None]] = []
        self.post_receive_count = 0
        self.receive_pack_get_count = 0

        server_self = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format, *args):  # noqa: A002
                pass

            def _parsed_basic(self) -> tuple[str, str] | None:
                header = self.headers.get("Authorization", "")
                if not header.startswith("Basic "):
                    return None
                raw = base64.b64decode(header[6:].strip()).decode("utf-8", "replace")
                if ":" not in raw:
                    return None
                user, password = raw.split(":", 1)
                return user, password

            def _send(self, status: int, body: bytes, content_type: str = "text/plain", headers: dict[str, str] | None = None):
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                if headers:
                    for key, value in headers.items():
                        self.send_header(key, value)
                self.end_headers()
                self.wfile.write(body)

            def _authorize_write(self) -> bool:
                creds = self._parsed_basic()
                if creds is None:
                    self._send(
                        401,
                        b"Authentication required\n",
                        headers={"WWW-Authenticate": 'Basic realm="GitHub"'},
                    )
                    return False
                user, password = creds
                if user == "x-access-token" and password == server_self.write_token:
                    return True
                if user == "x-access-token" and password == server_self.readonly_token:
                    self._send(403, b"Write access to repository not granted.\n")
                    return False
                self._send(
                    401,
                    b"Invalid username or token.\n",
                    headers={"WWW-Authenticate": 'Basic realm="GitHub"'},
                )
                return False

            def _authorize_read(self) -> bool:
                if not server_self.require_read_auth:
                    return True
                creds = self._parsed_basic()
                if creds is None:
                    self._send(
                        401,
                        b"Authentication required\n",
                        headers={"WWW-Authenticate": 'Basic realm="GitHub"'},
                    )
                    return False
                user, password = creds
                if user == "x-access-token" and password in (
                    server_self.write_token,
                    server_self.readonly_token,
                ):
                    return True
                self._send(
                    401,
                    b"Invalid username or token.\n",
                    headers={"WWW-Authenticate": 'Basic realm="GitHub"'},
                )
                return False

            def do_GET(self):
                parsed = urlparse(self.path)
                service = (parse_qs(parsed.query).get("service") or [""])[0]
                server_self.requests.append(("GET", self.path, self.headers.get("Authorization")))
                if parsed.path != "/tap.git/info/refs":
                    self._send(404, b"not found\n")
                    return
                if service == "git-upload-pack":
                    if not self._authorize_read():
                        return
                    out = subprocess.check_output(
                        ["git", "upload-pack", "--stateless-rpc", "--advertise-refs", str(server_self.bare)]
                    )
                    body = _pkt_line(b"# service=git-upload-pack\n") + b"0000" + out
                    self._send(200, body, "application/x-git-upload-pack-advertisement")
                    return
                if service == "git-receive-pack":
                    server_self.receive_pack_get_count += 1
                    if not self._authorize_write():
                        return
                    out = subprocess.check_output(
                        ["git", "receive-pack", "--stateless-rpc", "--advertise-refs", str(server_self.bare)]
                    )
                    body = _pkt_line(b"# service=git-receive-pack\n") + b"0000" + out
                    self._send(200, body, "application/x-git-receive-pack-advertisement")
                    return
                self._send(403, b"unsupported service\n")

            def do_POST(self):
                parsed = urlparse(self.path)
                length = int(self.headers.get("Content-Length", "0"))
                payload = self.rfile.read(length) if length else b""
                server_self.requests.append(("POST", self.path, self.headers.get("Authorization")))
                if parsed.path == "/tap.git/git-upload-pack":
                    if not self._authorize_read():
                        return
                    out = subprocess.check_output(
                        ["git", "upload-pack", "--stateless-rpc", str(server_self.bare)],
                        input=payload,
                    )
                    self._send(200, out, "application/x-git-upload-pack-result")
                    return
                if parsed.path == "/tap.git/git-receive-pack":
                    server_self.post_receive_count += 1
                    if not self._authorize_write():
                        return
                    out = subprocess.check_output(
                        ["git", "receive-pack", "--stateless-rpc", str(server_self.bare)],
                        input=payload,
                    )
                    self._send(200, out, "application/x-git-receive-pack-result")
                    return
                self._send(404, b"not found\n")

        self._httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self._httpd.server_port}/tap.git"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    def __enter__(self):
        self._thread.start()
        return self

    def __exit__(self, exc_type, exc, tb):
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5)


def _capture(fn, *args, **kwargs) -> tuple[int, str, str]:
    kwargs.setdefault("base_env", _isolated_git_env())
    stdout, stderr = io.StringIO(), io.StringIO()
    with redirect_stdout(stdout), redirect_stderr(stderr):
        rc = fn(*args, **kwargs)
    return rc, stdout.getvalue(), stderr.getvalue()


class HomebrewTapPublication(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.formula = self.root / "agentdocker.rb"
        self.formula.write_text(SAMPLE_FORMULA, encoding="utf-8")

    def test_refused_push_on_stable_tag_fails_job_and_never_reads_green(self):
        bare = _init_bare_tap(self.root)
        hook = bare / "hooks" / "pre-receive"
        hook.write_text("#!/bin/sh\necho 'push refused by policy' >&2\nexit 1\n", encoding="utf-8")
        hook.chmod(0o755)
        before = subprocess.check_output(
            ["git", "-C", str(bare), "rev-parse", "refs/heads/main"], text=True
        ).strip()

        rc, out, err = _capture(
            TAP.publish_tap,
            tag="v0.2.0",
            formula=self.formula,
            tap_repo="owner/homebrew-tap",
            tap_token="secret-token-value",
            latest_tag="v0.2.0",
            remote_url=str(bare),
        )
        self.assertEqual(rc, 1, f"refused push must exit 1, got {rc}; stdout={out!r} stderr={err!r}")
        self.assertIn("::error::cannot write to owner/homebrew-tap", err)
        self.assertNotIn("secret-token-value", out + err)
        after = subprocess.check_output(
            ["git", "-C", str(bare), "rev-parse", "refs/heads/main"], text=True
        ).strip()
        self.assertEqual(before, after)

    def test_stable_latest_publishes_formula_and_repeat_run_is_idempotent(self):
        bare = _init_bare_tap(self.root)

        rc, out, err = _capture(
            TAP.publish_tap,
            tag="v0.2.0",
            formula=self.formula,
            tap_repo="owner/homebrew-tap",
            tap_token="secret-token-value",
            latest_tag="v0.2.0",
            remote_url=str(bare),
        )
        self.assertEqual(rc, 0, err)
        self.assertIn("Published Formula/agentdocker.rb for v0.2.0", out)
        published = subprocess.check_output(
            ["git", "-C", str(bare), "show", "refs/heads/main:Formula/agentdocker.rb"],
            text=True,
        )
        self.assertEqual(published, SAMPLE_FORMULA)
        subject = subprocess.check_output(
            ["git", "-C", str(bare), "log", "-1", "--format=%s", "refs/heads/main"],
            text=True,
        ).strip()
        self.assertEqual(subject, "agentdocker v0.2.0")
        head_after_first = subprocess.check_output(
            ["git", "-C", str(bare), "rev-parse", "refs/heads/main"], text=True
        ).strip()

        rc2, out2, err2 = _capture(
            TAP.publish_tap,
            tag="v0.2.0",
            formula=self.formula,
            tap_repo="owner/homebrew-tap",
            tap_token="secret-token-value",
            latest_tag="v0.2.0",
            remote_url=str(bare),
        )
        self.assertEqual(rc2, 0, err2)
        self.assertIn("tap already current", out2)
        head_after_second = subprocess.check_output(
            ["git", "-C", str(bare), "rev-parse", "refs/heads/main"], text=True
        ).strip()
        self.assertEqual(head_after_first, head_after_second)

    def test_preview_and_non_latest_releases_leave_tap_unchanged(self):
        bare = _init_bare_tap(self.root)
        before = subprocess.check_output(
            ["git", "-C", str(bare), "rev-parse", "refs/heads/main"], text=True
        ).strip()
        # Even with a broken remote / missing token, preview and non-latest
        # releases do not touch the tap and succeed.
        for tag, latest, expected_msg in (
            ("v0.3.0-rc.1", "v0.2.0", "Preview release; leaving the Homebrew tap unchanged."),
            ("v0.1.1", "v0.2.0", "Release is not latest; leaving the Homebrew tap unchanged."),
        ):
            with self.subTest(tag=tag):
                rc, out, err = _capture(
                    TAP.publish_tap,
                    tag=tag,
                    formula=self.formula,
                    tap_repo="owner/homebrew-tap",
                    tap_token="",
                    latest_tag=latest,
                    remote_url=str(self.root / "does-not-exist.git"),
                )
                self.assertEqual(rc, 0, err)
                self.assertIn(expected_msg, out)
        after = subprocess.check_output(
            ["git", "-C", str(bare), "rev-parse", "refs/heads/main"], text=True
        ).strip()
        self.assertEqual(before, after)

    def test_unconfigured_tap_exits_zero_but_configured_tap_without_token_fails(self):
        rc_unconfigured, out, err = _capture(
            TAP.publish_tap,
            tag="v0.2.0",
            formula=self.formula,
            tap_repo="",
            tap_token="",
            latest_tag="v0.2.0",
        )
        self.assertEqual(rc_unconfigured, 0, err)
        self.assertIn("No tap configured", out)

        rc_missing_token, _, err_missing = _capture(
            TAP.publish_tap,
            tag="v0.2.0",
            formula=self.formula,
            tap_repo="owner/homebrew-tap",
            tap_token="",
            latest_tag="v0.2.0",
        )
        self.assertEqual(rc_missing_token, 1)
        self.assertIn("HOMEBREW_TAP_TOKEN is not configured", err_missing)

    def test_smart_http_check_proves_write_access_without_mutating_remote(self):
        bare = _init_bare_tap(self.root)
        before = subprocess.check_output(
            ["git", "-C", str(bare), "rev-parse", "refs/heads/main"], text=True
        ).strip()

        with _SmartHttpTapServer(bare, write_token="tok-write-123", readonly_token="tok-ro-456") as srv:
            # 1. Valid write token passes dry-run without sending POST /git-receive-pack.
            rc, out, err = _capture(
                TAP.check_tap,
                tap_repo="owner/homebrew-tap",
                tap_token="tok-write-123",
                remote_url=srv.url,
            )
            self.assertEqual(rc, 0, err)
            self.assertIn("Verified write access", out)
            self.assertGreaterEqual(srv.receive_pack_get_count, 1)
            self.assertEqual(srv.post_receive_count, 0, "dry-run must never POST to git-receive-pack")
            self.assertNotIn("tok-write-123", out + err)

            # 2. Expired/invalid token fails even though public clone succeeded anonymously.
            rc_expired, out_exp, err_exp = _capture(
                TAP.check_tap,
                tap_repo="owner/homebrew-tap",
                tap_token="tok-expired-999",
                remote_url=srv.url,
            )
            self.assertEqual(rc_expired, 1)
            self.assertIn("::error::cannot write to owner/homebrew-tap", err_exp)
            self.assertNotIn("tok-expired-999", out_exp + err_exp)

            # 3. Read-only token (403 on git-receive-pack) fails dry-run check.
            rc_ro, out_ro, err_ro = _capture(
                TAP.check_tap,
                tap_repo="owner/homebrew-tap",
                tap_token="tok-ro-456",
                remote_url=srv.url,
            )
            self.assertEqual(rc_ro, 1)
            self.assertIn("::error::cannot write to owner/homebrew-tap", err_ro)
            self.assertNotIn("tok-ro-456", out_ro + err_ro)

            # 4. Publish with expired or read-only token also fails (exit 1).
            for bad_token in ("tok-expired-999", "tok-ro-456"):
                with self.subTest(bad_token=bad_token):
                    rc_pub, out_pub, err_pub = _capture(
                        TAP.publish_tap,
                        tag="v0.2.0",
                        formula=self.formula,
                        tap_repo="owner/homebrew-tap",
                        tap_token=bad_token,
                        latest_tag="v0.2.0",
                        remote_url=srv.url,
                    )
                    self.assertEqual(rc_pub, 1)
                    self.assertIn("::error::cannot write to owner/homebrew-tap", err_pub)
                    self.assertNotIn(bad_token, out_pub + err_pub)

            self.assertEqual(srv.post_receive_count, 0)
            after_checks = subprocess.check_output(
                ["git", "-C", str(bare), "rev-parse", "refs/heads/main"], text=True
            ).strip()
            self.assertEqual(before, after_checks)

            # 5. Publish with the write token succeeds over real smart HTTP.
            rc_ok, out_ok, err_ok = _capture(
                TAP.publish_tap,
                tag="v0.2.0",
                formula=self.formula,
                tap_repo="owner/homebrew-tap",
                tap_token="tok-write-123",
                latest_tag="v0.2.0",
                remote_url=srv.url,
            )
            self.assertEqual(rc_ok, 0, err_ok)
            self.assertEqual(srv.post_receive_count, 1)
            self.assertNotIn("tok-write-123", out_ok + err_ok)

    def test_smart_http_clone_failure_on_private_tap_fails_job(self):
        bare = _init_bare_tap(self.root)
        with _SmartHttpTapServer(bare, write_token="tok-write-123", require_read_auth=True) as srv:
            rc_check, out_check, err_check = _capture(
                TAP.check_tap,
                tap_repo="owner/homebrew-tap",
                tap_token="tok-bad",
                remote_url=srv.url,
            )
            self.assertEqual(rc_check, 1)
            self.assertIn("::error::cannot read owner/homebrew-tap", err_check)
            self.assertNotIn("tok-bad", out_check + err_check)
            self.assertTrue(
                any(auth is not None for _, _, auth in srv.requests),
                "git must retry with Basic auth supplied by the credential helper",
            )

            before_pub_reqs = len(srv.requests)
            rc_pub, out_pub, err_pub = _capture(
                TAP.publish_tap,
                tag="v0.2.0",
                formula=self.formula,
                tap_repo="owner/homebrew-tap",
                tap_token="tok-bad",
                latest_tag="v0.2.0",
                remote_url=srv.url,
            )
            self.assertEqual(rc_pub, 1)
            self.assertIn("::error::cannot read owner/homebrew-tap", err_pub)
            self.assertNotIn("tok-bad", out_pub + err_pub)
            self.assertGreater(len(srv.requests), before_pub_reqs)

    def test_failed_latest_release_lookup_fails_job_instead_of_skipping(self):
        fake_bin = self.root / "bin"
        fake_bin.mkdir()
        fake_gh = fake_bin / "gh"
        fake_gh.write_text("#!/bin/sh\necho 'API rate limit' >&2\nexit 1\n", encoding="utf-8")
        fake_gh.chmod(0o755)
        env = {"PATH": f"{fake_bin}:/usr/bin:/bin"}
        rc, _, err = _capture(
            TAP.publish_tap,
            tag="v0.2.0",
            formula=self.formula,
            tap_repo="owner/homebrew-tap",
            tap_token="tok-write-123",
            github_repository="owner/repo",
            latest_tag=None,
            base_env=env,
        )
        self.assertEqual(rc, 1)
        self.assertIn("cannot determine latest release", err)

    def test_cli_subcommands_check_and_publish_end_to_end(self):
        bare = _init_bare_tap(self.root)
        script = str(ROOT / "packaging/homebrew/publish_tap.py")
        with _SmartHttpTapServer(bare, write_token="cli-write-tok") as srv:
            env = _isolated_git_env(
                {
                    "TAP_REPOSITORY": "owner/homebrew-tap",
                    "TAP_TOKEN": "cli-write-tok",
                }
            )
            check_res = subprocess.run(
                ["python3", script, "check", "--remote-url", srv.url],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(check_res.returncode, 0, check_res.stderr)
            self.assertEqual(srv.post_receive_count, 0)
            self.assertNotIn("cli-write-tok", check_res.stdout + check_res.stderr)

            pub_res = subprocess.run(
                [
                    "python3",
                    script,
                    "publish",
                    "--tag",
                    "v0.2.0",
                    "--formula",
                    str(self.formula),
                    "--latest-tag",
                    "v0.2.0",
                    "--remote-url",
                    srv.url,
                ],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(pub_res.returncode, 0, pub_res.stderr)
            self.assertEqual(srv.post_receive_count, 1)
            self.assertNotIn("cli-write-tok", pub_res.stdout + pub_res.stderr)

    def test_check_requires_repository_and_token(self):
        rc_repo, _, err_repo = _capture(TAP.check_tap, tap_repo="", tap_token="tok")
        self.assertEqual(rc_repo, 1)
        self.assertIn("HOMEBREW_TAP_REPOSITORY", err_repo)

        rc_tok, _, err_tok = _capture(TAP.check_tap, tap_repo="owner/homebrew-tap", tap_token="")
        self.assertEqual(rc_tok, 1)
        self.assertIn("HOMEBREW_TAP_TOKEN", err_tok)

    def test_release_and_tap_check_workflows_wire_publish_tap_safely(self):
        release = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        _, tap_job = release.split("\n  tap:\n", 1)
        self.assertIn("needs: publish", tap_job)
        self.assertNotIn("continue-on-error", tap_job)
        self.assertIn("timeout-minutes:", tap_job)
        self.assertRegex(tap_job, r"uses: actions/checkout@[a-f0-9]{40}\b")
        self.assertIn("persist-credentials: false", tap_job)
        self.assertIn('GIT_TERMINAL_PROMPT: "0"', tap_job)
        self.assertIn(
            'python3 packaging/homebrew/publish_tap.py publish --tag "$RELEASE_TAG" --formula dist/agentdocker.rb',
            tap_job,
        )
        # release.yml remains tag-triggered only.
        on_block = release.split("\njobs:\n", 1)[0]
        self.assertNotIn("workflow_dispatch", on_block)

        tap_check = (ROOT / ".github/workflows/tap-check.yml").read_text(encoding="utf-8")
        self.assertIn("workflow_dispatch:", tap_check)
        self.assertIn("if: github.ref == 'refs/heads/main'", tap_check)
        self.assertIn("contents: read", tap_check)
        self.assertNotIn("contents: write", tap_check)
        self.assertIn("timeout-minutes:", tap_check)
        self.assertRegex(tap_check, r"uses: actions/checkout@[a-f0-9]{40}\b")
        self.assertIn("persist-credentials: false", tap_check)
        self.assertIn('GIT_TERMINAL_PROMPT: "0"', tap_check)
        self.assertIn("python3 packaging/homebrew/publish_tap.py check", tap_check)
        self.assertNotIn("continue-on-error", tap_check)


if __name__ == "__main__":
    unittest.main()
