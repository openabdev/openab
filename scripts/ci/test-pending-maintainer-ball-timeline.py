#!/usr/bin/env python3
"""Replay tests for pending-maintainer.yml humanEvents ball-ownership logic (issue #1841).

Validates YAML syntax, verifies the live workflow script contains the expected
non-author APPROVED review guard, and replays ordering/edge-case fixtures
mirroring the exact github-script decision logic.
"""

from __future__ import annotations

import datetime as dt
import sys
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github" / "workflows" / "pending-maintainer.yml"
EXCLUDED_BOTS = {"shaun-agent"}
MAINTAINER = "pending-maintainer"
CONTRIBUTOR = "pending-contributor"


def is_human(user: dict | None) -> bool:
    return bool(user and user.get("type") != "Bot" and user.get("login") not in EXCLUDED_BOTS)


def parse_ts(iso: str) -> float:
    return dt.datetime.fromisoformat(iso.replace("Z", "+00:00")).timestamp()


def decide_labels(
    author_login: str,
    labels: list[str],
    comments: list[dict],
    reviews: list[dict],
    review_comments: list[dict],
    *,
    ci_red: bool = False,
) -> tuple[str, list[str]]:
    """Mirror pending-maintainer.yml CI-red + humanEvents + label-flip logic."""
    labels = list(labels)

    if ci_red:
        if MAINTAINER in labels:
            labels.remove(MAINTAINER)
        if CONTRIBUTOR not in labels:
            labels.append(CONTRIBUTOR)
        return "ci-red", labels

    human_events: list[dict] = []
    for c in comments:
        if is_human(c.get("user")):
            human_events.append({
                "at": parse_ts(c["created_at"]),
                "login": c["user"]["login"],
                "kind": "comment",
            })
    for r in reviews:
        if is_human(r.get("user")) and r.get("state") != "PENDING" and r.get("submitted_at"):
            human_events.append({
                "at": parse_ts(r["submitted_at"]),
                "login": r["user"]["login"],
                "kind": "review",
                "state": r["state"],
            })
    for rc in review_comments:
        if is_human(rc.get("user")):
            human_events.append({
                "at": parse_ts(rc["created_at"]),
                "login": rc["user"]["login"],
                "kind": "review-comment",
            })
    # Python sort is stable, matching JS Array.prototype.sort.
    human_events.sort(key=lambda e: e["at"])

    if human_events:
        last_event = human_events[-1]
        is_non_author_approval = (
            last_event.get("kind") == "review"
            and last_event.get("state") == "APPROVED"
            and last_event["login"] != author_login
        )
        if last_event["login"] != author_login and not is_non_author_approval:
            return f"contributor-ball:{last_event['kind']}:{last_event.get('state', '')}", labels

    if MAINTAINER not in labels:
        labels.append(MAINTAINER)
    if CONTRIBUTOR in labels:
        labels.remove(CONTRIBUTOR)
    return f"set:{MAINTAINER}", labels


def verify_workflow_script() -> None:
    data = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    assert "check-pending" in data.get("jobs", {}), "missing check-pending job"
    steps = data["jobs"]["check-pending"]["steps"]
    script = steps[0]["with"]["script"]

    required_snippets = [
        "const isNonAuthorApproval =",
        "lastEvent.kind === \x27review\x27 &&",
        "lastEvent.state === \x27APPROVED\x27 &&",
        "lastEvent.login !== pr.user.login;",
        "if (lastEvent.login !== pr.user.login && !isNonAuthorApproval) continue;",
        "r.state !== \x27PENDING\x27 && r.submitted_at",
    ]
    for snippet in required_snippets:
        assert snippet in script, f"Missing expected snippet in {WORKFLOW}: {snippet!r}"


def run_fixtures() -> None:
    author = {"login": "alice", "type": "User"}
    maintainer = {"login": "bob", "type": "User"}
    bot = {"login": "dependabot[bot]", "type": "Bot"}
    excluded_bot = {"login": "shaun-agent", "type": "User"}

    fixtures = [
        (
            "non-author APPROVED review moves ball to pending-maintainer",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[],
                reviews=[{"user": maintainer, "state": "APPROVED", "submitted_at": "2026-12-27T01:00:00Z"}],
                review_comments=[],
            ),
            f"set:{MAINTAINER}",
            [MAINTAINER],
        ),
        (
            "non-author CHANGES_REQUESTED keeps ball with contributor",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[],
                reviews=[{"user": maintainer, "state": "CHANGES_REQUESTED", "submitted_at": "2026-12-27T01:00:00Z"}],
                review_comments=[],
            ),
            "contributor-ball:review:CHANGES_REQUESTED",
            [CONTRIBUTOR],
        ),
        (
            "non-author COMMENTED review keeps ball with contributor",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[],
                reviews=[{"user": maintainer, "state": "COMMENTED", "submitted_at": "2026-12-27T01:00:00Z"}],
                review_comments=[],
            ),
            "contributor-ball:review:COMMENTED",
            [CONTRIBUTOR],
        ),
        (
            "non-author issue comment keeps ball with contributor",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[{"user": maintainer, "created_at": "2026-12-27T01:00:00Z"}],
                reviews=[],
                review_comments=[],
            ),
            "contributor-ball:comment:",
            [CONTRIBUTOR],
        ),
        (
            "non-author review-thread comment keeps ball with contributor",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[],
                reviews=[],
                review_comments=[{"user": maintainer, "created_at": "2026-12-27T01:00:00Z"}],
            ),
            "contributor-ball:review-comment:",
            [CONTRIBUTOR],
        ),
        (
            "later CHANGES_REQUESTED overrides earlier APPROVED",
            dict(
                author_login="alice",
                labels=[MAINTAINER],
                comments=[],
                reviews=[
                    {"user": maintainer, "state": "APPROVED", "submitted_at": "2026-12-27T01:00:00Z"},
                    {"user": maintainer, "state": "CHANGES_REQUESTED", "submitted_at": "2026-12-27T02:00:00Z"},
                ],
                review_comments=[],
            ),
            "contributor-ball:review:CHANGES_REQUESTED",
            [MAINTAINER],
        ),
        (
            "later non-author comment after APPROVED keeps ball with contributor",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[{"user": maintainer, "created_at": "2026-12-27T02:00:00Z"}],
                reviews=[{"user": maintainer, "state": "APPROVED", "submitted_at": "2026-12-27T01:00:00Z"}],
                review_comments=[],
            ),
            "contributor-ball:comment:",
            [CONTRIBUTOR],
        ),
        (
            "DISMISSED approval keeps ball with contributor",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[],
                reviews=[{"user": maintainer, "state": "DISMISSED", "submitted_at": "2026-12-27T01:00:00Z"}],
                review_comments=[],
            ),
            "contributor-ball:review:DISMISSED",
            [CONTRIBUTOR],
        ),
        (
            "PENDING review after APPROVED is skipped",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[],
                reviews=[
                    {"user": maintainer, "state": "APPROVED", "submitted_at": "2026-12-27T01:00:00Z"},
                    {"user": maintainer, "state": "PENDING", "submitted_at": "2026-12-27T02:00:00Z"},
                ],
                review_comments=[],
            ),
            f"set:{MAINTAINER}",
            [MAINTAINER],
        ),
        (
            "author comment after CHANGES_REQUESTED moves ball to pending-maintainer",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[{"user": author, "created_at": "2026-12-27T02:00:00Z"}],
                reviews=[{"user": maintainer, "state": "CHANGES_REQUESTED", "submitted_at": "2026-12-27T01:00:00Z"}],
                review_comments=[],
            ),
            f"set:{MAINTAINER}",
            [MAINTAINER],
        ),
        (
            "APPROVED with CI red flips to pending-contributor",
            dict(
                author_login="alice",
                labels=[MAINTAINER],
                comments=[],
                reviews=[{"user": maintainer, "state": "APPROVED", "submitted_at": "2026-12-27T01:00:00Z"}],
                review_comments=[],
                ci_red=True,
            ),
            "ci-red",
            [CONTRIBUTOR],
        ),
        (
            "bot and excluded-bot APPROVED reviews are ignored after CHANGES_REQUESTED",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[],
                reviews=[
                    {"user": maintainer, "state": "CHANGES_REQUESTED", "submitted_at": "2026-12-27T01:00:00Z"},
                    {"user": bot, "state": "APPROVED", "submitted_at": "2026-12-27T02:00:00Z"},
                    {"user": excluded_bot, "state": "APPROVED", "submitted_at": "2026-12-27T03:00:00Z"},
                ],
                review_comments=[],
            ),
            "contributor-ball:review:CHANGES_REQUESTED",
            [CONTRIBUTOR],
        ),
        (
            "no human events falls through to pending-maintainer",
            dict(
                author_login="alice",
                labels=[],
                comments=[],
                reviews=[],
                review_comments=[],
            ),
            f"set:{MAINTAINER}",
            [MAINTAINER],
        ),
    ]

    for name, kwargs, expected_action, expected_labels in fixtures:
        action, labels = decide_labels(**kwargs)
        assert action == expected_action, f"{name}: expected action {expected_action!r}, got {action!r}"
        assert labels == expected_labels, f"{name}: expected labels {expected_labels!r}, got {labels!r}"
        print(f"PASS {name}: {action} | labels={labels}")


def main() -> int:
    verify_workflow_script()
    print(f"YAML + script guard OK: {WORKFLOW.relative_to(ROOT)}")
    run_fixtures()
    print("ALL 13/13 FIXTURES PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
