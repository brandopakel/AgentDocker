#!/usr/bin/env python3
"""Publish the generated Homebrew formula to the configured tap, or verify
write access to that tap with a dry-run push that changes nothing.

Two subcommands:
- `check`: prove `HOMEBREW_TAP_TOKEN` can write to `HOMEBREW_TAP_REPOSITORY`
  before a release tag is pushed, using `git push --dry-run` against the tap's
  default branch without modifying any remote ref.
- `publish`: update `Formula/agentdocker.rb` after the release's download
  assets are published. Preview releases and non-latest stable releases leave
  the tap unchanged (exiting 0). On the newest stable release, any configured
  tap read/push failure or missing token fails the job (exiting 1) while the
  GitHub release and its formula asset remain published.
"""
import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

TAG_PATTERN = re.compile(
    r"v(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)(?:-[A-Za-z0-9.-]+)?"
)
REPO_PATTERN = re.compile(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+")
BOT_NAME = "github-actions[bot]"
BOT_EMAIL = "41898282+github-actions[bot]@users.noreply.github.com"

# Expand the token only inside Git's helper, and clear any inherited helper
# first (`-c credential.helper=`) so no runner-level credential helper answers
# ahead of the configured tap token.
CREDENTIAL_HELPER = (
    '!f() { if [ "$1" = get ]; then '
    'printf "username=x-access-token\\npassword=%s\\n" "$TAP_TOKEN"; '
    "fi; }; f"
)


def is_preview(tag: str) -> bool:
    if not TAG_PATTERN.fullmatch(tag):
        raise ValueError(
            "release tag must be v followed by a semantic version without build metadata"
        )
    return "-" in tag[1:]


def validate_tap_repository(repo: str) -> str:
    if not REPO_PATTERN.fullmatch(repo) or ".." in repo.split("/"):
        raise ValueError(f"invalid HOMEBREW_TAP_REPOSITORY: {repo!r}")
    return repo


def validate_token(token: str) -> str:
    if "\n" in token or "\r" in token:
        raise ValueError("HOMEBREW_TAP_TOKEN must not contain newline characters")
    return token


def _redact(text: str, token: str) -> str:
    if not token:
        return text
    return text.replace(token, "***")


def _git_env(base_env: dict[str, str], token: str) -> dict[str, str]:
    env = dict(base_env)
    env["GIT_TERMINAL_PROMPT"] = "0"
    env["TAP_TOKEN"] = token
    return env


def _tap_git(
    args: list[str],
    *,
    token: str,
    cwd: Path | None = None,
    base_env: dict[str, str],
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [
            "git",
            "-c",
            "credential.helper=",
            "-c",
            f"credential.helper={CREDENTIAL_HELPER}",
            *args,
        ],
        cwd=cwd,
        env=_git_env(base_env, token),
        capture_output=True,
        text=True,
    )


def _commit_git(
    args: list[str],
    *,
    cwd: Path,
    base_env: dict[str, str],
) -> subprocess.CompletedProcess[str]:
    env = dict(base_env)
    env["GIT_TERMINAL_PROMPT"] = "0"
    return subprocess.run(
        [
            "git",
            "-c",
            f"user.name={BOT_NAME}",
            "-c",
            f"user.email={BOT_EMAIL}",
            *args,
        ],
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
    )


def _emit_git_output(result: subprocess.CompletedProcess[str], token: str) -> None:
    if result.stdout:
        print(_redact(result.stdout, token), end="", file=sys.stderr)
    if result.stderr:
        print(_redact(result.stderr, token), end="", file=sys.stderr)


def _default_branch(tap_dir: Path, base_env: dict[str, str]) -> str:
    result = subprocess.run(
        ["git", "symbolic-ref", "--short", "HEAD"],
        cwd=tap_dir,
        env={**base_env, "GIT_TERMINAL_PROMPT": "0"},
        capture_output=True,
        text=True,
    )
    if result.returncode != 0 or not result.stdout.strip():
        raise RuntimeError("could not determine default branch of Homebrew tap")
    return result.stdout.strip()


def _remote_branch_oid(
    tap_dir: Path,
    branch: str,
    *,
    token: str,
    base_env: dict[str, str],
) -> str:
    ref = f"refs/heads/{branch}"
    result = _tap_git(
        ["ls-remote", "origin", ref],
        token=token,
        cwd=tap_dir,
        base_env=base_env,
    )
    if result.returncode != 0:
        _emit_git_output(result, token)
        raise RuntimeError(f"could not read remote ref {ref}")
    for line in result.stdout.splitlines():
        parts = line.split("\t", 1)
        if len(parts) == 2 and parts[1].strip() == ref:
            return parts[0].strip()
    return ""


def _resolve_latest_tag(github_repository: str, base_env: dict[str, str]) -> str:
    if not github_repository:
        raise RuntimeError("GITHUB_REPOSITORY is required to query the latest release")
    result = subprocess.run(
        ["gh", "api", f"repos/{github_repository}/releases/latest", "--jq", ".tag_name"],
        env=base_env,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        if result.stderr:
            print(result.stderr, end="", file=sys.stderr)
        raise RuntimeError(
            f"cannot determine latest release for {github_repository} (exit {result.returncode})"
        )
    latest = result.stdout.strip()
    if not latest:
        raise RuntimeError(f"empty latest release tag for {github_repository}")
    return latest


def check_tap(
    *,
    tap_repo: str,
    tap_token: str,
    remote_url: str | None = None,
    base_env: dict[str, str] | None = None,
) -> int:
    env = dict(os.environ if base_env is None else base_env)
    if not tap_repo:
        print(
            "::error::HOMEBREW_TAP_REPOSITORY is not configured; cannot verify tap write access.",
            file=sys.stderr,
        )
        return 1
    try:
        tap_repo = validate_tap_repository(tap_repo)
    except ValueError as err:
        print(f"::error::{err}", file=sys.stderr)
        return 1
    if not tap_token:
        print(
            f"::error::HOMEBREW_TAP_TOKEN is not configured for {tap_repo}; cannot verify tap write access.",
            file=sys.stderr,
        )
        return 1
    try:
        tap_token = validate_token(tap_token)
    except ValueError as err:
        print(f"::error::{err}", file=sys.stderr)
        return 1

    url = remote_url or f"https://github.com/{tap_repo}.git"
    with tempfile.TemporaryDirectory(prefix="agentdocker-tap-check-") as tmp:
        tap_dir = Path(tmp) / "tap"
        cloned = _tap_git(
            ["clone", "--depth", "1", url, str(tap_dir)],
            token=tap_token,
            base_env=env,
        )
        if cloned.returncode != 0:
            _emit_git_output(cloned, tap_token)
            print(
                f"::error::cannot read {tap_repo}; is HOMEBREW_TAP_TOKEN still valid?",
                file=sys.stderr,
            )
            return 1
        try:
            branch = _default_branch(tap_dir, env)
            before_oid = _remote_branch_oid(tap_dir, branch, token=tap_token, base_env=env)
        except RuntimeError as err:
            print(f"::error::{err}", file=sys.stderr)
            return 1

        committed = _commit_git(
            ["commit", "--allow-empty", "-m", "agentdocker tap write dry-run"],
            cwd=tap_dir,
            base_env=env,
        )
        if committed.returncode != 0:
            _emit_git_output(committed, tap_token)
            print("::error::failed to create local dry-run commit", file=sys.stderr)
            return 1

        pushed = _tap_git(
            ["push", "--dry-run", "origin", f"HEAD:refs/heads/{branch}"],
            token=tap_token,
            cwd=tap_dir,
            base_env=env,
        )
        if pushed.returncode != 0:
            _emit_git_output(pushed, tap_token)
            print(
                f"::error::cannot write to {tap_repo}; does HOMEBREW_TAP_TOKEN still have Contents: read and write?",
                file=sys.stderr,
            )
            return 1

        try:
            after_oid = _remote_branch_oid(tap_dir, branch, token=tap_token, base_env=env)
        except RuntimeError as err:
            print(f"::error::{err}", file=sys.stderr)
            return 1
        if after_oid != before_oid:
            print(
                f"::error::dry-run check unexpectedly observed remote ref {branch} change ({before_oid} -> {after_oid})",
                file=sys.stderr,
            )
            return 1

    print(f"Verified write access to {tap_repo} ({branch}) via dry-run push; tap unchanged.")
    return 0


def publish_tap(
    *,
    tag: str,
    formula: Path,
    tap_repo: str,
    tap_token: str,
    github_repository: str = "",
    latest_tag: str | None = None,
    remote_url: str | None = None,
    base_env: dict[str, str] | None = None,
) -> int:
    env = dict(os.environ if base_env is None else base_env)
    try:
        preview = is_preview(tag)
    except ValueError as err:
        print(f"::error::{err}", file=sys.stderr)
        return 1

    # Maintenance and preview releases retain their downloadable formula
    # artifacts, but never move the tap backwards or onto a prerelease.
    if preview:
        print("Preview release; leaving the Homebrew tap unchanged.")
        return 0

    if latest_tag is None:
        try:
            latest_tag = _resolve_latest_tag(github_repository, env)
        except RuntimeError as err:
            print(f"::error::{err}", file=sys.stderr)
            return 1

    if latest_tag != tag:
        print("Release is not latest; leaving the Homebrew tap unchanged.")
        return 0

    if not tap_repo:
        print(
            "No tap configured. Set the HOMEBREW_TAP_REPOSITORY variable "
            "(owner/homebrew-tap) and the HOMEBREW_TAP_TOKEN secret to "
            "publish; the formula is attached to this run either way."
        )
        return 0

    try:
        tap_repo = validate_tap_repository(tap_repo)
    except ValueError as err:
        print(f"::error::{err}", file=sys.stderr)
        return 1

    if not tap_token:
        print(
            f"::error::HOMEBREW_TAP_REPOSITORY is set ({tap_repo}), but HOMEBREW_TAP_TOKEN "
            "is not configured; cannot publish Formula/agentdocker.rb. The release assets "
            "remain published and agentdocker.rb is attached to the release for manual update.",
            file=sys.stderr,
        )
        return 1

    try:
        tap_token = validate_token(tap_token)
    except ValueError as err:
        print(f"::error::{err}", file=sys.stderr)
        return 1

    if formula.is_symlink() or not formula.is_file() or formula.stat().st_size == 0:
        print(f"::error::formula file is missing or empty: {formula}", file=sys.stderr)
        return 1

    url = remote_url or f"https://github.com/{tap_repo}.git"
    with tempfile.TemporaryDirectory(prefix="agentdocker-tap-publish-") as tmp:
        tap_dir = Path(tmp) / "tap"
        cloned = _tap_git(
            ["clone", "--depth", "1", url, str(tap_dir)],
            token=tap_token,
            base_env=env,
        )
        if cloned.returncode != 0:
            _emit_git_output(cloned, tap_token)
            print(
                f"::error::cannot read {tap_repo}; is HOMEBREW_TAP_TOKEN still valid? "
                "The release assets remain published and agentdocker.rb is attached to the "
                "release for manual update.",
                file=sys.stderr,
            )
            return 1

        target = tap_dir / "Formula" / "agentdocker.rb"
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(formula, target)

        added = _commit_git(["add", "Formula/agentdocker.rb"], cwd=tap_dir, base_env=env)
        if added.returncode != 0:
            _emit_git_output(added, tap_token)
            print("::error::failed to stage Formula/agentdocker.rb", file=sys.stderr)
            return 1

        diff = _commit_git(["diff", "--cached", "--quiet"], cwd=tap_dir, base_env=env)
        if diff.returncode == 0:
            print("tap already current")
            return 0
        if diff.returncode != 1:
            _emit_git_output(diff, tap_token)
            print("::error::failed to inspect staged tap diff", file=sys.stderr)
            return 1

        committed = _commit_git(
            ["commit", "-m", f"agentdocker {tag}"],
            cwd=tap_dir,
            base_env=env,
        )
        if committed.returncode != 0:
            _emit_git_output(committed, tap_token)
            print("::error::failed to commit Formula/agentdocker.rb", file=sys.stderr)
            return 1

        pushed = _tap_git(["push"], token=tap_token, cwd=tap_dir, base_env=env)
        if pushed.returncode != 0:
            _emit_git_output(pushed, tap_token)
            print(
                f"::error::cannot write to {tap_repo}; does HOMEBREW_TAP_TOKEN still have "
                "Contents: read and write? The release assets remain published and "
                "agentdocker.rb is attached to the release for manual update.",
                file=sys.stderr,
            )
            return 1

    print(f"Published Formula/agentdocker.rb for {tag} to {tap_repo}.")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    check_cmd = sub.add_parser("check", help="dry-run push to prove tap write access")
    check_cmd.add_argument(
        "--remote-url",
        default=None,
        help="override git remote URL (for local tests)",
    )

    pub_cmd = sub.add_parser("publish", help="publish Formula/agentdocker.rb to the tap")
    pub_cmd.add_argument("--tag", required=True, help="release tag, e.g. v0.2.0")
    pub_cmd.add_argument("--formula", type=Path, required=True, help="path to agentdocker.rb")
    pub_cmd.add_argument(
        "--latest-tag",
        default=None,
        help="override latest published stable tag (defaults to GitHub API)",
    )
    pub_cmd.add_argument(
        "--remote-url",
        default=None,
        help="override git remote URL (for local tests)",
    )

    args = parser.parse_args(argv)
    tap_repo = os.environ.get("TAP_REPOSITORY", "").strip()
    tap_token = os.environ.get("TAP_TOKEN", "")

    if args.command == "check":
        return check_tap(
            tap_repo=tap_repo,
            tap_token=tap_token,
            remote_url=args.remote_url,
        )
    return publish_tap(
        tag=args.tag,
        formula=args.formula,
        tap_repo=tap_repo,
        tap_token=tap_token,
        github_repository=os.environ.get("GITHUB_REPOSITORY", "").strip(),
        latest_tag=args.latest_tag,
        remote_url=args.remote_url,
    )


if __name__ == "__main__":
    raise SystemExit(main())
