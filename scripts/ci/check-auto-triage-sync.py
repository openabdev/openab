#!/usr/bin/env python3
"""Verify .github/workflows/auto-triage.yml stays byte-identical across openabdev repos.

Stdlib Python 3 only. Reads the local canonical copy and fetches each target repo's
copy via the GitHub Contents API, comparing SHA-256 digests byte-for-byte.

Uses GITHUB_TOKEN or GH_TOKEN if set; public repos also work anonymously.
"""

from __future__ import annotations

import argparse
import base64
import difflib
import hashlib
import http.server
import io
import json
import os
import sys
import tempfile
import threading
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

DEFAULT_ORG = "openabdev"
# openab itself is the local canonical source and must not be compared against openab@main.
DEFAULT_REPOS = (
    "openab-computer",
    "openab-sb",
    "openab-pty",
    "openab-shepherd",
    "openab-sentinel",
    "octobroker",
)
DEFAULT_WORKFLOW_PATH = ".github/workflows/auto-triage.yml"
DEFAULT_REF = "main"
DEFAULT_API_BASE = "https://api.github.com"


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def normalize_repo(repo: str, org: str) -> str:
    repo = repo.strip()
    if "/" in repo:
        return repo
    return f"{org}/{repo}"


def fetch_remote_file(
    api_base: str,
    full_repo: str,
    workflow_path: str,
    ref: str,
    token: str | None,
    timeout: float = 20.0,
) -> bytes:
    encoded_path = urllib.parse.quote(workflow_path.lstrip("/"), safe="/")
    encoded_ref = urllib.parse.quote(ref, safe="")
    url = f"{api_base.rstrip('/')}/repos/{full_repo}/contents/{encoded_path}?ref={encoded_ref}"

    headers = {
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "openab-auto-triage-sync-check",
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"

    req = urllib.request.Request(url, headers=headers, method="GET")
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        payload = json.loads(resp.read().decode("utf-8"))

    if not isinstance(payload, dict) or payload.get("encoding") != "base64":
        raise ValueError(f"unexpected GitHub Contents API response for {full_repo}:{workflow_path}")

    return base64.b64decode(payload["content"])


def format_unified_diff(
    canonical_bytes: bytes,
    remote_bytes: bytes,
    canonical_label: str,
    remote_label: str,
) -> str:
    canonical_lines = canonical_bytes.decode("utf-8", errors="replace").splitlines(keepends=True)
    remote_lines = remote_bytes.decode("utf-8", errors="replace").splitlines(keepends=True)
    diff = list(
        difflib.unified_diff(
            canonical_lines,
            remote_lines,
            fromfile=canonical_label,
            tofile=remote_label,
        )
    )
    if not diff:
        return (
            f"--- {canonical_label}\n"
            f"+++ {remote_label}\n"
            f"(binary or non-UTF-8 difference: {len(canonical_bytes)} vs {len(remote_bytes)} bytes)\n"
        )
    return "".join(line if line.endswith("\n") else line + "\n\\ No newline at end of file\n" for line in diff)


def check_repos(
    canonical_path: Path,
    repos: list[str],
    org: str,
    workflow_path: str,
    ref: str,
    api_base: str,
    token: str | None,
    out: io.TextIOBase = sys.stdout,
) -> int:
    canonical_bytes = canonical_path.read_bytes()
    canonical_sha = sha256_hex(canonical_bytes)

    print(f"canonical: {canonical_path} (sha256: {canonical_sha})", file=out)
    print(file=out)

    rows: list[tuple[str, str, str, str]] = []
    diffs: list[str] = []
    has_failure = False

    for raw_repo in repos:
        full_repo = normalize_repo(raw_repo, org)
        try:
            remote_bytes = fetch_remote_file(
                api_base=api_base,
                full_repo=full_repo,
                workflow_path=workflow_path,
                ref=ref,
                token=token,
            )
        except urllib.error.HTTPError as exc:
            rows.append((full_repo, ref, "-", f"ERROR (HTTP {exc.code})"))
            has_failure = True
            continue
        except (urllib.error.URLError, ValueError, KeyError, json.JSONDecodeError) as exc:
            rows.append((full_repo, ref, "-", f"ERROR ({exc})"))
            has_failure = True
            continue

        remote_sha = sha256_hex(remote_bytes)
        if remote_sha == canonical_sha:
            rows.append((full_repo, ref, remote_sha, "OK"))
        else:
            rows.append((full_repo, ref, remote_sha, "DRIFT"))
            diffs.append(
                format_unified_diff(
                    canonical_bytes,
                    remote_bytes,
                    canonical_label=f"canonical/{workflow_path}",
                    remote_label=f"{full_repo}@{ref}/{workflow_path}",
                )
            )
            has_failure = True

    repo_w = max(len("repo"), *(len(r[0]) for r in rows)) if rows else len("repo")
    ref_w = max(len("ref"), *(len(r[1]) for r in rows)) if rows else len("ref")
    sha_w = max(len("sha256"), *(len(r[2]) for r in rows)) if rows else len("sha256")

    header = f"{'repo':<{repo_w}} | {'ref':<{ref_w}} | {'sha256':<{sha_w}} | status"
    sep = f"{'-' * repo_w}-+-{'-' * ref_w}-+-{'-' * sha_w}-+-{'-' * 6}"
    print(header, file=out)
    print(sep, file=out)
    for full_repo, r_ref, r_sha, status in rows:
        print(f"{full_repo:<{repo_w}} | {r_ref:<{ref_w}} | {r_sha:<{sha_w}} | {status}", file=out)

    if diffs:
        print(file=out)
        print("Unified diffs for drifted repos:", file=out)
        for diff in diffs:
            print(file=out)
            print(diff, end="", file=out)

    return 1 if has_failure else 0


def run_self_test() -> int:
    """Offline self-test verifying byte-identical passes and 1-byte drift fails with diff."""
    canonical_content = b"name: auto-triage\non: [issues]\n"
    drifted_content = b"name: auto-triage\non: [issue]\n"  # 1-byte shorter

    files = {
        "/repos/openabdev/ok-repo/contents/.github/workflows/auto-triage.yml": canonical_content,
        "/repos/openabdev/drift-repo/contents/.github/workflows/auto-triage.yml": drifted_content,
    }
    for repo in DEFAULT_REPOS:
        files[f"/repos/{DEFAULT_ORG}/{repo}/contents/.github/workflows/auto-triage.yml"] = canonical_content
    # Set after the loop so a stale openab@main fixture is never overwritten even if openab is listed.
    files["/repos/openabdev/openab/contents/.github/workflows/auto-triage.yml"] = drifted_content
    requested_paths: list[str] = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802
            parsed = urllib.parse.urlparse(self.path)
            requested_paths.append(parsed.path)
            content = files.get(parsed.path)
            if content is None:
                self.send_response(404)
                self.end_headers()
                return
            body = json.dumps(
                {
                    "encoding": "base64",
                    "content": base64.b64encode(content).decode("ascii"),
                }
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: object) -> None:
            return

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()

    try:
        api_base = f"http://127.0.0.1:{port}"
        with tempfile.TemporaryDirectory() as tmp:
            canonical_path = Path(tmp) / "auto-triage.yml"
            canonical_path.write_bytes(canonical_content)

            ok_buf = io.StringIO()
            ok_rc = check_repos(
                canonical_path=canonical_path,
                repos=["ok-repo"],
                org=DEFAULT_ORG,
                workflow_path=DEFAULT_WORKFLOW_PATH,
                ref=DEFAULT_REF,
                api_base=api_base,
                token=None,
                out=ok_buf,
            )
            assert ok_rc == 0, f"expected exit 0 for identical file, got {ok_rc}:\n{ok_buf.getvalue()}"
            assert "| OK" in ok_buf.getvalue(), ok_buf.getvalue()

            drift_buf = io.StringIO()
            drift_rc = check_repos(
                canonical_path=canonical_path,
                repos=["ok-repo", "drift-repo"],
                org=DEFAULT_ORG,
                workflow_path=DEFAULT_WORKFLOW_PATH,
                ref=DEFAULT_REF,
                api_base=api_base,
                token=None,
                out=drift_buf,
            )
            assert drift_rc == 1, f"expected exit 1 for drifted file, got {drift_rc}:\n{drift_buf.getvalue()}"
            drift_out = drift_buf.getvalue()
            assert "| DRIFT" in drift_out, drift_out
            assert "-on: [issues]" in drift_out and "+on: [issue]" in drift_out, drift_out

            err_buf = io.StringIO()
            err_rc = check_repos(
                canonical_path=canonical_path,
                repos=["missing-repo"],
                org=DEFAULT_ORG,
                workflow_path=DEFAULT_WORKFLOW_PATH,
                ref=DEFAULT_REF,
                api_base=api_base,
                token=None,
                out=err_buf,
            )
            assert err_rc == 1, f"expected exit 1 for missing file, got {err_rc}:\n{err_buf.getvalue()}"
            assert "ERROR (HTTP 404)" in err_buf.getvalue(), err_buf.getvalue()

            # Canonical-update PR scenario: openab@main still holds old bytes while
            # downstream repos already match the proposed local canonical file.
            # DEFAULT_REPOS must omit openab so no tautological self-comparison occurs.
            assert "openab" not in DEFAULT_REPOS and f"{DEFAULT_ORG}/openab" not in DEFAULT_REPOS
            requested_paths.clear()
            canon_buf = io.StringIO()
            canon_rc = check_repos(
                canonical_path=canonical_path,
                repos=list(DEFAULT_REPOS),
                org=DEFAULT_ORG,
                workflow_path=DEFAULT_WORKFLOW_PATH,
                ref=DEFAULT_REF,
                api_base=api_base,
                token=None,
                out=canon_buf,
            )
            assert canon_rc == 0, f"expected exit 0 for canonical-update scenario, got {canon_rc}:\n{canon_buf.getvalue()}"
            canon_path = f"/repos/{DEFAULT_ORG}/openab/contents/.github/workflows/auto-triage.yml"
            assert canon_path not in requested_paths, f"unexpected self-comparison request to {canon_path}"
            assert f"{DEFAULT_ORG}/openab " not in canon_buf.getvalue(), canon_buf.getvalue()
    finally:
        server.shutdown()
        server.server_close()

    print(
        "self-test PASSED: identical -> exit 0, 1-byte drift -> exit 1 with diff, "
        "HTTP 404 -> exit 1, canonical-update PR omits openab self-comparison -> exit 0"
    )
    return 0


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Check that .github/workflows/auto-triage.yml is byte-identical across openabdev repos."
    )
    parser.add_argument(
        "--canonical",
        type=Path,
        default=Path(DEFAULT_WORKFLOW_PATH),
        help=f"Path to the local canonical workflow file (default: {DEFAULT_WORKFLOW_PATH})",
    )
    parser.add_argument(
        "--workflow-path",
        default=DEFAULT_WORKFLOW_PATH,
        help=f"Repo-relative workflow path to fetch (default: {DEFAULT_WORKFLOW_PATH})",
    )
    parser.add_argument(
        "--org",
        default=DEFAULT_ORG,
        help=f"Default GitHub org for unqualified repo names (default: {DEFAULT_ORG})",
    )
    parser.add_argument(
        "--repos",
        nargs="+",
        default=list(DEFAULT_REPOS),
        help="Target repos (name or owner/name). Defaults to the 6 downstream openabdev repos (openab is the local canonical source).",
    )
    parser.add_argument(
        "--ref",
        default=DEFAULT_REF,
        help=f"Git ref to inspect in each target repo (default: {DEFAULT_REF})",
    )
    parser.add_argument(
        "--api-base",
        default=DEFAULT_API_BASE,
        help=f"GitHub API base URL (default: {DEFAULT_API_BASE})",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline self-test (identical, 1-byte drift, HTTP 404, and canonical-update cases).",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()

    if not args.canonical.is_file():
        print(f"error: canonical file not found: {args.canonical}", file=sys.stderr)
        return 1

    token = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN") or None
    return check_repos(
        canonical_path=args.canonical,
        repos=args.repos,
        org=args.org,
        workflow_path=args.workflow_path,
        ref=args.ref,
        api_base=args.api_base,
        token=token,
    )


if __name__ == "__main__":
    raise SystemExit(main())
