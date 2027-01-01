"""Every test and fixture script in the tree that commits, tags or merges in
a scratch repository isolates git from the person's global and system
configuration and turns commit and tag signing off, while commits and merges
in a real checkout keep following the person's git configuration. And
scripts/verify.sh closes standard input on every step so an unexpected prompt
fails at once with its text in the log rather than waiting."""
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SELF_REL = "tests/test_git_isolation.py"

# Every test and script file in the repository whose scratch-repository
# fixtures run mutating git commands (`commit`, `commit-tree`, `tag`, `merge`).
# Adding a new scratch mutator anywhere in the tree requires isolating its
# global/system git configuration and signing and listing it here.
SCRATCH_GIT_MUTATORS = (
    "crates/agentd/src/daemon/authorship/tests.rs",
    "crates/agentd/src/daemon/brief.rs",
    "crates/agentd/src/daemon/panes.rs",
    "crates/agentd/src/daemon/repo_clean.rs",
    "crates/agentd/src/daemon/review.rs",
    "crates/agentd/src/daemon/tasks/board_tests.rs",
    "crates/agentd/src/daemon/tasks/verdicts.rs",
    "crates/agentd/src/daemon/tasks/work.rs",
    "crates/agentd/src/daemon/tests.rs",
    "crates/agentd/src/daemon/worktrees.rs",
    "crates/cli/src/agentfile.rs",
    "crates/cli/src/gate.rs",
    "crates/cli/src/hooks.rs",
    "crates/cli/src/mcp.rs",
    "crates/cli/tests/pull_request_reads.rs",
    "crates/cli/tests/repo_clean.rs",
    "crates/cli/tests/runtime_conformance.rs",
    "crates/host/src/project.rs",
    "crates/host/src/repo.rs",
    "crates/host/src/vcs.rs",
    "scripts/iced_workflow_smoke.py",
    "scripts/retention_sustained.py",
    "tests/containers/workspace.py",
    "tests/test_build_storage.py",
    "tests/test_gate_record.py",
    "tests/test_homebrew_tap.py",
    "tests/test_touched_crates.py",
    "tests/test_verify_campaign.py",
)

# Production files that run mutating git commands in the person's real
# checkout or in CI publication: these must never override global/system
# config or force signing off.
PRODUCTION_GIT_MUTATORS = (
    "crates/agentd/src/daemon/review.rs",
    "crates/agentd/src/daemon/worktrees.rs",
    "packaging/homebrew/publish_tap.py",
)

ISOLATION_MARKERS = (
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "commit.gpgsign=false",
    "tag.gpgsign=false",
)

# Array/list/vec/tuple argument lists containing a quoted mutating git
# subcommand (`commit`, `commit-tree`, `tag`, `merge`), or direct calls to a
# git helper with one, or shell `git ... (commit|commit-tree|tag|merge)`.
LIST_MUTATION = re.compile(
    r"(?<![A-Za-z0-9_)\]])\[[^\[\]]{0,240}?(?<!:)(?<!:\s)([\"'])(commit|commit-tree|tag|merge)\1(?:\.into\(\))?\s*(?:,|])",
    re.DOTALL,
)
HELPER_CALL_MUTATION = re.compile(
    r"\b(?:git|git_ok|git_in|run_git|isolated_test_git|run)\s*\([^;()\n]{0,160}?([\"'])(commit|commit-tree|tag|merge)\1"
)
SHELL_GIT_MUTATION = re.compile(
    r"(?:^|[;&|()\n`])\s*git(?:\s+-[^\s;&|]+|\s+\"[^\"]*\"|\s+'[^']*')*\s+(commit|commit-tree|tag|merge)(?=\s|$|[;&|)`])"
)
SUPER_GIT_MUTATION = re.compile(
    r"\b(?:super::)?git\s*\([^;]{0,200}?\.into_iter\(\)|"
    r"\bsuper::git\s*\("
)


def strip_line_comments(text: str, suffix: str) -> str:
    """Keep line numbers intact while blanking pure comment lines so doc
    prose never masks or triggers code checks."""
    out = []
    prefix = "//" if suffix == ".rs" else "#"
    for line in text.splitlines():
        if line.lstrip().startswith(prefix):
            out.append("")
        else:
            out.append(line)
    return "\n".join(out)


def is_pure_test_or_script(rel: str) -> bool:
    if rel.startswith(("tests/", "scripts/")):
        return True
    if "/tests/" in rel or rel.endswith(("/tests.rs", "_tests.rs")):
        return True
    return False


def split_rust_prod_and_test(rel: str, text: str) -> tuple[str, str]:
    """Return `(production_section, test_section)` for a tracked file."""
    if not rel.endswith(".rs"):
        return ("", text) if is_pure_test_or_script(rel) else (text, "")
    if is_pure_test_or_script(rel):
        return ("", text)
    match = re.search(r"(?m)^#\[cfg\(test\)\]\s*$", text)
    if not match:
        return (text, "")
    at = match.start()
    return (text[:at], text[at:])


def is_non_git_list_literal(context_before: str, matched: str) -> bool:
    """Exclude static data literals that are not command argument lists:
    JSON schema enums, display subcommand allowlists, or non-git test loops."""
    tail = context_before[-80:]
    if '"enum"' in tail or "'enum'" in tail or "SUBCOMMANDS" in context_before[-240:]:
        return True
    if "for action in" in tail:
        return True
    # The display-only subcommand allowlist in crates/core/src/wait.rs.
    if '"status"' in matched and '"diff"' in matched and '"log"' in matched:
        return True
    return False


def has_git_mutation(text: str, suffix: str) -> list[str]:
    """Return human-readable locations of mutating git subcommand invocations."""
    cleaned = strip_line_comments(text, suffix)
    hits = []
    if suffix in (".rs", ".py"):
        for match in LIST_MUTATION.finditer(cleaned):
            before = cleaned[max(0, match.start() - 240):match.start()]
            if is_non_git_list_literal(before, match.group(0)):
                continue
            line = cleaned.count("\n", 0, match.start()) + 1
            hits.append(f"L{line} ({match.group(2)})")
        for match in HELPER_CALL_MUTATION.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            hits.append(f"L{line} ({match.group(2)})")
    if suffix == ".sh":
        for match in SHELL_GIT_MUTATION.finditer(cleaned):
            line = cleaned.count("\n", 0, match.start()) + 1
            hits.append(f"L{line} ({match.group(1)})")
    return hits


def check_scratch_section(rel: str, section: str, base_line: int = 0) -> list[str]:
    """Verify a scratch mutator section carries every isolation marker and has
    no unisolated direct mutating git spawn or `super::git` delegation."""
    problems = []
    missing = [marker for marker in ISOLATION_MARKERS if marker not in section]
    if missing:
        problems.append(f"{rel}: missing isolation markers {', '.join(missing)}")
    if rel.endswith(".rs"):
        for match in SUPER_GIT_MUTATION.finditer(section):
            line = base_line + section.count("\n", 0, match.start()) + 1
            problems.append(f"{rel}:{line}: test section delegates to production git helper")
        for match in re.finditer(r'Command::new\("git"\)', section):
            window = section[match.start():match.start() + 900]
            statement = window.split(";\n", 1)[0]
            if LIST_MUTATION.search(statement):
                missing_local = [m for m in ISOLATION_MARKERS if m not in window]
                if missing_local:
                    line = base_line + section.count("\n", 0, match.start()) + 1
                    problems.append(
                        f"{rel}:{line}: direct mutating Command::new(\"git\") missing {', '.join(missing_local)}"
                    )
    elif rel.endswith(".py"):
        for match in re.finditer(r"subprocess\.\w+\(", section):
            window = section[match.start():match.start() + 650]
            if '"git"' not in window[:120] and "'git'" not in window[:120]:
                continue
            if LIST_MUTATION.search(window[:450]):
                for flag in ("commit.gpgsign=false", "tag.gpgsign=false"):
                    if flag not in window[:500]:
                        line = base_line + section.count("\n", 0, match.start()) + 1
                        problems.append(f"{rel}:{line}: direct mutating subprocess git call missing {flag}")
                if "env=" not in window[:550]:
                    line = base_line + section.count("\n", 0, match.start()) + 1
                    problems.append(f"{rel}:{line}: direct mutating subprocess git call passes no isolated env=")
    return problems


def audit_files(files: dict[str, str]) -> list[str]:
    """Audit `{rel_path: contents}` against the scratch and production git
    mutation contracts; return one problem string per violation."""
    problems = []
    discovered_scratch: dict[str, list[str]] = {}
    discovered_prod: dict[str, list[str]] = {}

    for rel, text in sorted(files.items()):
        if rel == SELF_REL:
            continue
        suffix = Path(rel).suffix
        if suffix not in (".rs", ".py", ".sh"):
            continue
        prod_text, test_text = split_rust_prod_and_test(rel, text)
        if prod_text:
            prod_hits = has_git_mutation(prod_text, suffix)
            if prod_hits:
                discovered_prod[rel] = prod_hits
            for marker in ("GIT_CONFIG_GLOBAL", "commit.gpgsign=false", "tag.gpgsign=false"):
                if marker in strip_line_comments(prod_text, suffix):
                    problems.append(
                        f"{rel}: production code contains {marker}, which would alter real checkout git behaviour"
                    )
        if test_text:
            test_hits = has_git_mutation(test_text, suffix)
            if test_hits:
                discovered_scratch[rel] = test_hits

    expected_scratch = set(SCRATCH_GIT_MUTATORS)
    actual_scratch = set(discovered_scratch)
    for unlisted in sorted(actual_scratch - expected_scratch):
        where = ", ".join(discovered_scratch[unlisted][:5])
        problems.append(
            f"{unlisted}: mutates a scratch git repository ({where}) without being isolated and listed in {SELF_REL}"
        )
    for stale in sorted(expected_scratch - actual_scratch):
        problems.append(f"{stale}: listed in SCRATCH_GIT_MUTATORS in {SELF_REL}, but no git mutation was found")

    expected_prod = set(PRODUCTION_GIT_MUTATORS)
    actual_prod = set(discovered_prod)
    for unlisted in sorted(actual_prod - expected_prod):
        where = ", ".join(discovered_prod[unlisted][:5])
        problems.append(f"{unlisted}: unexpected production git mutation ({where}); audit against {SELF_REL}")
    for stale in sorted(expected_prod - actual_prod):
        problems.append(f"{stale}: listed in PRODUCTION_GIT_MUTATORS in {SELF_REL}, but no git mutation was found")

    for rel in sorted(expected_scratch & actual_scratch):
        text = files[rel]
        prod_text, test_text = split_rust_prod_and_test(rel, text)
        base_line = text.count("\n", 0, len(prod_text))
        problems.extend(check_scratch_section(rel, test_text, base_line))

    return problems


def tracked_sources() -> dict[str, str]:
    paths = subprocess.check_output(
        ["git", "ls-files"], cwd=ROOT, stdin=subprocess.DEVNULL, text=True
    ).splitlines()
    loaded = {}
    for rel in paths:
        if Path(rel).suffix in (".rs", ".py", ".sh"):
            path = ROOT / rel
            if path.is_file():
                loaded[rel] = path.read_text(encoding="utf-8", errors="replace")
    return loaded


class GitIsolationAudit(unittest.TestCase):
    def test_every_scratch_git_mutator_is_listed_and_isolated_and_production_checkouts_stay_untouched(self):
        self.assertEqual(
            list(SCRATCH_GIT_MUTATORS),
            sorted(set(SCRATCH_GIT_MUTATORS)),
            "keep SCRATCH_GIT_MUTATORS sorted and deduplicated",
        )
        problems = audit_files(tracked_sources())
        self.assertEqual(problems, [], "\n".join(problems))

    def test_audit_catches_new_unlisted_sites_missing_markers_and_production_overrides(self):
        baseline = tracked_sources()

        with_new_py = dict(baseline)
        with_new_py["tests/test_unisolated_new.py"] = (
            'import subprocess\n'
            'subprocess.run(["git", "commit", "-m", "boom"], check=True)\n'
        )
        problems = audit_files(with_new_py)
        self.assertTrue(
            any("tests/test_unisolated_new.py" in p and "without being isolated and listed" in p for p in problems),
            problems,
        )

        with_new_rs = dict(baseline)
        with_new_rs["crates/host/src/unlisted.rs"] = (
            "pub fn clean() -> usize { 1 }\n"
            "#[cfg(test)]\nmod tests {\n"
            '    fn bad() { let _ = std::process::Command::new("git").args(["tag", "v1"]).status(); }\n'
            "}\n"
        )
        problems = audit_files(with_new_rs)
        self.assertTrue(
            any("crates/host/src/unlisted.rs" in p and "without being isolated and listed" in p for p in problems),
            problems,
        )

        with_new_sh = dict(baseline)
        with_new_sh["scripts/unlisted_fixture.sh"] = "#!/usr/bin/env bash\ngit merge --no-ff topic\n"
        problems = audit_files(with_new_sh)
        self.assertTrue(
            any("scripts/unlisted_fixture.sh" in p and "without being isolated and listed" in p for p in problems),
            problems,
        )

        stripped_marker = dict(baseline)
        stripped_marker["tests/test_touched_crates.py"] = baseline["tests/test_touched_crates.py"].replace(
            "GIT_CONFIG_GLOBAL", "UNUSED_VAR"
        )
        problems = audit_files(stripped_marker)
        self.assertTrue(
            any("tests/test_touched_crates.py: missing isolation markers GIT_CONFIG_GLOBAL" in p for p in problems),
            problems,
        )

        bypassed_helper = dict(baseline)
        bypassed_helper["crates/host/src/repo.rs"] = (
            baseline["crates/host/src/repo.rs"]
            + '\n#[cfg(test)]\nfn extra() { let _ = std::process::Command::new("git").args(["commit", "-m", "x"]).status(); }\n'
        )
        problems = audit_files(bypassed_helper)
        self.assertTrue(
            any("crates/host/src/repo.rs" in p and "direct mutating Command::new" in p for p in problems),
            problems,
        )

        prod_override = dict(baseline)
        prod_override["crates/agentd/src/daemon/worktrees.rs"] = (
            '// check\nconst BAD: &str = "commit.gpgsign=false";\n'
            + baseline["crates/agentd/src/daemon/worktrees.rs"]
        )
        problems = audit_files(prod_override)
        self.assertTrue(
            any("production code contains commit.gpgsign=false" in p for p in problems),
            problems,
        )

    def test_isolated_scratch_commit_tag_and_merge_never_invoke_global_ssh_signing(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            home = root / "home"
            home.mkdir()
            marker = root / "signer-invoked"
            signer = root / "fake-ssh-keygen"
            signer.write_text(
                "#!/bin/sh\n"
                f"echo invoked > '{marker}'\n"
                "echo 'Enter passphrase for key: ' >&2\n"
                "exit 99\n",
                encoding="utf-8",
            )
            signer.chmod(0o700)
            (home / ".gitconfig").write_text(
                "[user]\n"
                "    name = Global Signer\n"
                "    email = global@example.invalid\n"
                "    signingkey = /nonexistent/id_ed25519.pub\n"
                "[gpg]\n"
                "    format = ssh\n"
                "[gpg \"ssh\"]\n"
                f"    program = {signer}\n"
                "[commit]\n"
                "    gpgsign = true\n"
                "[tag]\n"
                "    gpgsign = true\n",
                encoding="utf-8",
            )

            # Control: without isolation, git reads HOME/.gitconfig and
            # invokes the SSH signing program when SSH_AUTH_SOCK is empty.
            unisolated_repo = root / "unisolated"
            unisolated_repo.mkdir()
            unisolated_env = dict(os.environ, HOME=str(home), SSH_AUTH_SOCK="")
            unisolated_env.pop("GIT_CONFIG_GLOBAL", None)
            unisolated_env.pop("GIT_CONFIG_SYSTEM", None)
            unisolated_env.pop("GIT_CONFIG_NOSYSTEM", None)
            subprocess.run(
                ["git", "init", "-q", "-b", "main"],
                cwd=unisolated_repo,
                env=unisolated_env,
                stdin=subprocess.DEVNULL,
                check=True,
            )
            failed = subprocess.run(
                ["git", "commit", "--allow-empty", "-m", "signed"],
                cwd=unisolated_repo,
                env=unisolated_env,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(failed.returncode, 0)
            self.assertTrue(marker.exists(), f"expected global signer to run: {failed.stderr}")
            marker.unlink()

            # Isolated scratch pattern: global/system config pointed at
            # os.devnull, signing off, empty SSH_AUTH_SOCK — commits, tags
            # and merges succeed without ever invoking the signer.
            scratch = root / "scratch"
            scratch.mkdir()
            isolated_env = dict(
                os.environ,
                HOME=str(home),
                SSH_AUTH_SOCK="",
                GIT_CONFIG_GLOBAL=os.devnull,
                GIT_CONFIG_SYSTEM=os.devnull,
                GIT_CONFIG_NOSYSTEM="1",
            )

            def git(*args: str) -> None:
                subprocess.run(
                    [
                        "git",
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.invalid",
                        "-c",
                        "commit.gpgsign=false",
                        "-c",
                        "tag.gpgsign=false",
                        *args,
                    ],
                    cwd=scratch,
                    env=isolated_env,
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    text=True,
                    check=True,
                )

            git("init", "-q", "-b", "main")
            git("commit", "-q", "--allow-empty", "-m", "initial")
            git("tag", "-a", "v0.0.1", "-m", "annotated unsigned tag")
            git("checkout", "-q", "-b", "topic")
            (scratch / "note.txt").write_text("topic\n", encoding="utf-8")
            git("add", "note.txt")
            git("commit", "-q", "-m", "topic work")
            git("checkout", "-q", "main")
            git("merge", "-q", "--no-ff", "-m", "merge topic", "topic")
            self.assertFalse(marker.exists(), "isolated scratch git must never invoke global signing")

    def test_verify_sh_closes_step_stdin_so_a_prompt_fails_at_once_with_its_text(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder).resolve()
            (root / "scripts").mkdir()
            shutil.copy2(ROOT / "scripts/verify.sh", root / "scripts/verify.sh")
            (root / "scripts/build_storage.py").write_text("print('{}')\n", encoding="utf-8")
            binary = root / "bin"
            binary.mkdir()
            nextest = binary / "cargo-nextest"
            nextest.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            nextest.chmod(0o700)
            cargo = binary / "cargo"
            cargo.write_text(
                "#!/bin/sh\n"
                "printf 'Enter passphrase for key /nonexistent/id_ed25519: ' >&2\n"
                "if IFS= read -r answer; then\n"
                "  exit 0\n"
                "fi\n"
                "echo 'prompt aborted on closed stdin' >&2\n"
                "exit 1\n",
                encoding="utf-8",
            )
            cargo.chmod(0o700)

            env = {k: v for k, v in os.environ.items() if not k.startswith("AGENTDOCKER_") and k != "CI"}
            env.update(
                AGENTDOCKER_CAMPAIGN_LEASE="off",
                HOME=str(root),
                PATH=str(binary) + os.pathsep + os.environ["PATH"],
            )
            # Hold the parent write end of stdin open while verify.sh runs:
            # if verify.sh left stdin open to its steps, `read -r` would
            # block until timeout instead of failing immediately on EOF.
            read_fd, write_fd = os.pipe()
            try:
                proc = subprocess.Popen(
                    ["bash", "scripts/verify.sh", "test"],
                    cwd=root,
                    env=env,
                    stdin=read_fd,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                )
                os.close(read_fd)
                read_fd = -1
                _, stderr = proc.communicate(timeout=10)
            finally:
                if read_fd >= 0:
                    os.close(read_fd)
                os.close(write_fd)

            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("Enter passphrase for key /nonexistent/id_ed25519:", stderr)
            self.assertIn("prompt aborted on closed stdin", stderr)


if __name__ == "__main__":
    unittest.main()
