#!/usr/bin/env python3
"""Replay tests for pending-maintainer.yml humanEvents ball-ownership logic (issues #1841, #1882).

Validates YAML syntax and triggers, verifies the live workflow script matches
the mirrored constants, filtering, ordering, approval guards, closing-soon
approval handling, and symmetric label transitions, and replays edge-case fixtures.
"""

from __future__ import annotations

import datetime as dt
import sys
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github" / "workflows" / "pending-maintainer.yml"
EXCLUDED_BOTS = {"shaun-agent"}
TRUSTED_APPROVER_ASSOCIATIONS = {"OWNER", "MEMBER", "COLLABORATOR"}
MAINTAINER = "pending-maintainer"
CONTRIBUTOR = "pending-contributor"
CLOSING = "closing-soon"
HEAD_SHA = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
OLD_SHA = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"


def is_human(user: dict | None) -> bool:
    return bool(user and user.get("type") != "Bot" and user.get("login") not in EXCLUDED_BOTS)


def parse_ts(iso: str) -> float:
    return dt.datetime.fromisoformat(iso.replace("Z", "+00:00")).timestamp()


def evaluate_ball_ownership(
    author_login: str,
    comments: list[dict],
    reviews: list[dict],
    review_comments: list[dict],
    *,
    head_sha: str = HEAD_SHA,
    timeline_events: list[dict] | None = None,
) -> tuple[list[dict], dict | None, bool]:
    dismissed_at_by_review_id: dict[int, str] = {}
    if any(r.get("state") == "DISMISSED" for r in reviews) and timeline_events:
        for e in timeline_events:
            if e.get("event") != "review_dismissed":
                continue
            dr = e.get("dismissed_review") or {}
            review_id = dr.get("review_id")
            created_at = e.get("created_at")
            if review_id and created_at:
                prev = dismissed_at_by_review_id.get(review_id)
                if not prev or parse_ts(created_at) > parse_ts(prev):
                    dismissed_at_by_review_id[review_id] = created_at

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
            effective_at = (
                dismissed_at_by_review_id.get(r["id"])
                if r.get("state") == "DISMISSED" and r.get("id") in dismissed_at_by_review_id
                else r["submitted_at"]
            )
            human_events.append({
                "at": parse_ts(effective_at),
                "login": r["user"]["login"],
                "kind": "review",
                "state": r["state"],
                "author_association": r.get("author_association"),
                "commit_id": r.get("commit_id"),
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

    last_event = human_events[-1] if human_events else None
    is_non_author_approval = bool(
        last_event
        and last_event.get("kind") == "review"
        and last_event.get("state") == "APPROVED"
        and last_event["login"] != author_login
        and last_event.get("author_association") in TRUSTED_APPROVER_ASSOCIATIONS
        and bool(last_event.get("commit_id"))
        and last_event.get("commit_id") == head_sha
    )
    return human_events, last_event, is_non_author_approval


def decide_labels(
    author_login: str,
    labels: list[str],
    comments: list[dict],
    reviews: list[dict],
    review_comments: list[dict],
    *,
    head_sha: str = HEAD_SHA,
    timeline_events: list[dict] | None = None,
    draft: bool = False,
    mergeable: bool | None = True,
    ci_red: bool = False,
    closing_event_found: bool = True,
    author_activity_after_closing: bool = False,
) -> tuple[str, list[str], list[tuple[str, str]]]:
    """Mirror pending-maintainer.yml closing-soon + readiness gates + humanEvents + shared transition."""
    labels = list(labels)
    ops: list[tuple[str, str]] = []

    def remove_label(name: str) -> None:
        if name in labels:
            labels.remove(name)
            ops.append(("remove", name))

    def add_label(name: str) -> None:
        if name not in labels:
            labels.append(name)
            ops.append(("add", name))

    def transition_to_maintainer() -> None:
        # Add MAINTAINER first so a partial API failure cannot strand the PR
        # with neither ownership label.
        add_label(MAINTAINER)
        remove_label(CLOSING)
        remove_label(CONTRIBUTOR)

    if CLOSING in labels:
        cleared_by_author_activity = False
        if closing_event_found and author_activity_after_closing:
            remove_label(CLOSING)
            if CONTRIBUTOR in labels:
                remove_label(CONTRIBUTOR)
                add_label(CONTRIBUTOR)
            cleared_by_author_activity = True

        if not cleared_by_author_activity:
            _, _, is_non_author_approval = evaluate_ball_ownership(
                author_login,
                comments,
                reviews,
                review_comments,
                head_sha=head_sha,
                timeline_events=timeline_events,
            )
            if not is_non_author_approval:
                if closing_event_found:
                    return "closing-soon:skip-no-author-response", labels, ops
                return "closing-soon:skip-no-label-event", labels, ops

    if draft:
        return "draft:skip", labels, ops

    if mergeable is False or "needs-rebase" in labels:
        return "conflict:skip", labels, ops

    if ci_red:
        remove_label(MAINTAINER)
        add_label(CONTRIBUTOR)
        return "ci-red", labels, ops

    human_events, last_event, is_non_author_approval = evaluate_ball_ownership(
        author_login,
        comments,
        reviews,
        review_comments,
        head_sha=head_sha,
        timeline_events=timeline_events,
    )

    if human_events and last_event and last_event["login"] != author_login and not is_non_author_approval:
        remove_label(MAINTAINER)
        add_label(CONTRIBUTOR)
        return f"contributor-ball:{last_event['kind']}:{last_event.get('state', '')}", labels, ops

    transition_to_maintainer()
    return f"set:{MAINTAINER}", labels, ops


def extract_block(source: str, header: str) -> str:
    """Extract the brace-balanced block starting at `header`."""
    start = source.index(header)
    brace_open = source.index("{", start)
    depth = 0
    for idx in range(brace_open, len(source)):
        ch = source[idx]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return source[start : idx + 1]
    raise AssertionError(f"Unclosed block for {header!r}")


def verify_workflow_script() -> None:
    data = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    # PyYAML parses top-level YAML `on` as boolean True.
    triggers = data.get("on", data.get(True, {}))
    pr_review_types = triggers.get("pull_request_review", {}).get("types", [])
    assert "submitted" in pr_review_types, f"missing submitted trigger: {pr_review_types}"
    assert "dismissed" in pr_review_types, f"missing dismissed trigger: {pr_review_types}"

    assert "check-pending" in data.get("jobs", {}), "missing check-pending job"
    steps = data["jobs"]["check-pending"]["steps"]
    script = steps[0]["with"]["script"]

    required_snippets = [
        # Bot / actor filtering & trusted approver associations
        "const TRUSTED_APPROVER_ASSOCIATIONS = ['OWNER', 'MEMBER', 'COLLABORATOR'];",
        "const EXCLUDED_BOTS = ['shaun-agent'];",
        "const isHuman = u => Boolean(u && u.type !== 'Bot' && !EXCLUDED_BOTS.includes(u.login));",
        # Lazy timeline fetch for DISMISSED reviews
        "github.rest.issues.listEventsForTimeline",
        "const dismissedAtByReviewId = new Map();",
        "if (reviews.some(r => r.state === 'DISMISSED')) {",
        "if (e.event === 'review_dismissed' && e.dismissed_review?.review_id && e.created_at) {",
        "const effectiveAt = (r.state === 'DISMISSED' && dismissedAtByReviewId.get(r.id)) || r.submitted_at;",
        # Event construction and stable ascending sort
        "r.state !== 'PENDING' && r.submitted_at",
        "authorAssociation: r.author_association || null,",
        "commitId: r.commit_id || null",
        ".sort((a, b) => a.at - b.at);",
        # Shared ball-ownership helper (reused by closing-soon & normal paths)
        "const evaluateBallOwnership = async () => {",
        "if (ballOwnership) return ballOwnership;",
        "ballOwnership = { humanEvents, lastEvent, isNonAuthorApproval };",
        # Approval guard (kind, state, non-author, trusted association, head SHA binding)
        "const isNonAuthorApproval = Boolean(",
        "lastEvent &&",
        "lastEvent.kind === 'review' &&",
        "lastEvent.state === 'APPROVED' &&",
        "lastEvent.login !== pr.user.login &&",
        "TRUSTED_APPROVER_ASSOCIATIONS.includes(lastEvent.authorAssociation) &&",
        "Boolean(lastEvent.commitId) &&",
        "lastEvent.commitId === pr.head.sha",
        # closing-soon non-author approval guard (issue #1882)
        "let clearedByAuthorActivity = false;",
        # Shared maintainer transition helper
        "const transitionToMaintainer = async () => {",
        "await transitionToMaintainer();",
        # Symmetric contributor-ball label transition (no stale-clock reset when already labeled)
        "const { humanEvents, lastEvent, isNonAuthorApproval } = await evaluateBallOwnership();",
        "if (humanEvents.length > 0 && lastEvent.login !== pr.user.login && !isNonAuthorApproval) {",
        "if (labels.includes(MAINTAINER)) {",
        "name: MAINTAINER",
        "if (!labels.includes(CONTRIBUTOR)) {",
        "labels: [CONTRIBUTOR]",
    ]
    for snippet in required_snippets:
        assert snippet in script, f"Missing expected snippet in {WORKFLOW}: {snippet!r}"

    # Block-scoped assertions for transitionToMaintainer (F2: add MAINTAINER before removals)
    transition_block = extract_block(script, "const transitionToMaintainer = async () => {")
    add_maint_pos = transition_block.index("labels: [MAINTAINER]")
    rm_closing_pos = transition_block.index("name: CLOSING")
    rm_contrib_pos = transition_block.index("name: CONTRIBUTOR")
    assert add_maint_pos < rm_closing_pos < rm_contrib_pos, (
        "transitionToMaintainer must add MAINTAINER before removing CLOSING and CONTRIBUTOR"
    )

    # Block-scoped assertions for closing-soon non-author approval fall-through (F1 + F3)
    rescue_block = extract_block(script, "if (!clearedByAuthorActivity) {")
    assert "const ball = await evaluateBallOwnership();" in rescue_block
    assert "if (!ball.isNonAuthorApproval) {" in rescue_block
    assert "with no author response yet, skipping" in rescue_block
    assert "(no label event found), skipping" in rescue_block
    assert "falling through to readiness gates" in rescue_block
    assert "removeLabel" not in rescue_block, "rescue block must not bypass readiness gates by mutating labels directly"
    assert "addLabels" not in rescue_block, "rescue block must not bypass readiness gates by mutating labels directly"

    # Verify overall ordering: helpers before closing-soon; closing-soon before
    # readiness gates; readiness gates before await transitionToMaintainer().
    helper_pos = script.index("const evaluateBallOwnership = async () => {")
    transition_pos = script.index("const transitionToMaintainer = async () => {")
    closing_pos = script.index("if (labels.includes(CLOSING)) {")
    draft_pos = script.index("if (pr.draft) {")
    conflict_pos = script.index("if (pr.mergeable === false || labels.includes('needs-rebase')) {")
    ci_pos = script.index("if (ciRed && pr.user?.type !== 'Bot') {")
    call_transition_pos = script.index("await transitionToMaintainer();")
    assert helper_pos < transition_pos < closing_pos < draft_pos < conflict_pos < ci_pos < call_transition_pos, (
        "workflow ordering must be: helpers -> closing-soon -> draft -> conflict -> ciRed -> transitionToMaintainer"
    )


def run_fixtures() -> None:
    author = {"login": "alice", "type": "User"}
    maintainer = {"login": "bob", "type": "User"}
    outsider = {"login": "carol", "type": "User"}
    bot = {"login": "dependabot[bot]", "type": "Bot"}
    excluded_bot = {"login": "shaun-agent", "type": "User"}

    def approved(user: dict, at: str, *, assoc: str = "MEMBER", commit_id: str = HEAD_SHA, review_id: int = 1) -> dict:
        return {
            "id": review_id,
            "user": user,
            "state": "APPROVED",
            "submitted_at": at,
            "author_association": assoc,
            "commit_id": commit_id,
        }

    fixtures = [
        (
            "trusted non-author APPROVED on current head moves ball to pending-maintainer",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z")],
                review_comments=[],
            ),
            f"set:{MAINTAINER}",
            [MAINTAINER],
            [("add", MAINTAINER), ("remove", CONTRIBUTOR)],
        ),
        (
            "non-author CHANGES_REQUESTED keeps ball with contributor (no clock reset)",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[],
                reviews=[{"user": maintainer, "state": "CHANGES_REQUESTED", "submitted_at": "2026-12-27T01:00:00Z"}],
                review_comments=[],
            ),
            "contributor-ball:review:CHANGES_REQUESTED",
            [CONTRIBUTOR],
            [],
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
            [],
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
            [],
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
            [],
        ),
        (
            "later CHANGES_REQUESTED overrides earlier APPROVED and flips labels symmetrically",
            dict(
                author_login="alice",
                labels=[MAINTAINER],
                comments=[],
                reviews=[
                    approved(maintainer, "2026-12-27T01:00:00Z"),
                    {"user": maintainer, "state": "CHANGES_REQUESTED", "submitted_at": "2026-12-27T02:00:00Z"},
                ],
                review_comments=[],
            ),
            "contributor-ball:review:CHANGES_REQUESTED",
            [CONTRIBUTOR],
            [("remove", MAINTAINER), ("add", CONTRIBUTOR)],
        ),
        (
            "APPROVED -> COMMENTED review sequence overrides approval and flips labels",
            dict(
                author_login="alice",
                labels=[MAINTAINER],
                comments=[],
                reviews=[
                    approved(maintainer, "2026-12-27T01:00:00Z"),
                    {"user": maintainer, "state": "COMMENTED", "submitted_at": "2026-12-27T02:00:00Z"},
                ],
                review_comments=[],
            ),
            "contributor-ball:review:COMMENTED",
            [CONTRIBUTOR],
            [("remove", MAINTAINER), ("add", CONTRIBUTOR)],
        ),
        (
            "later non-author comment after APPROVED flips labels to contributor",
            dict(
                author_login="alice",
                labels=[MAINTAINER],
                comments=[{"user": maintainer, "created_at": "2026-12-27T02:00:00Z"}],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z")],
                review_comments=[],
            ),
            "contributor-ball:comment:",
            [CONTRIBUTOR],
            [("remove", MAINTAINER), ("add", CONTRIBUTOR)],
        ),
        (
            "DISMISSED approval flips labels to contributor",
            dict(
                author_login="alice",
                labels=[MAINTAINER],
                comments=[],
                reviews=[{"id": 10, "user": maintainer, "state": "DISMISSED", "submitted_at": "2026-12-27T01:00:00Z"}],
                review_comments=[],
            ),
            "contributor-ball:review:DISMISSED",
            [CONTRIBUTOR],
            [("remove", MAINTAINER), ("add", CONTRIBUTOR)],
        ),
        (
            "approve(T1) -> author comment(T2) -> dismiss(T3) uses review_dismissed timestamp",
            dict(
                author_login="alice",
                labels=[MAINTAINER],
                comments=[{"user": author, "created_at": "2026-12-27T02:00:00Z"}],
                reviews=[
                    {
                        "id": 99,
                        "user": maintainer,
                        "state": "DISMISSED",
                        "submitted_at": "2026-12-27T01:00:00Z",
                        "author_association": "MEMBER",
                        "commit_id": HEAD_SHA,
                    }
                ],
                review_comments=[],
                timeline_events=[
                    {
                        "event": "review_dismissed",
                        "created_at": "2026-12-27T03:00:00Z",
                        "dismissed_review": {"review_id": 99, "state": "approved"},
                    }
                ],
            ),
            "contributor-ball:review:DISMISSED",
            [CONTRIBUTOR],
            [("remove", MAINTAINER), ("add", CONTRIBUTOR)],
        ),
        (
            "untrusted non-author APPROVED (NONE) flips back to contributor",
            dict(
                author_login="alice",
                labels=[MAINTAINER],
                comments=[],
                reviews=[approved(outsider, "2026-12-27T01:00:00Z", assoc="NONE")],
                review_comments=[],
            ),
            "contributor-ball:review:APPROVED",
            [CONTRIBUTOR],
            [("remove", MAINTAINER), ("add", CONTRIBUTOR)],
        ),
        (
            "stale APPROVED commit_id after push flips back to contributor",
            dict(
                author_login="alice",
                labels=[MAINTAINER],
                comments=[],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z", commit_id=OLD_SHA)],
                review_comments=[],
                head_sha=HEAD_SHA,
            ),
            "contributor-ball:review:APPROVED",
            [CONTRIBUTOR],
            [("remove", MAINTAINER), ("add", CONTRIBUTOR)],
        ),
        (
            "PENDING review after APPROVED is skipped",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[],
                reviews=[
                    approved(maintainer, "2026-12-27T01:00:00Z"),
                    {"user": maintainer, "state": "PENDING", "submitted_at": "2026-12-27T02:00:00Z"},
                ],
                review_comments=[],
            ),
            f"set:{MAINTAINER}",
            [MAINTAINER],
            [("add", MAINTAINER), ("remove", CONTRIBUTOR)],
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
            [("add", MAINTAINER), ("remove", CONTRIBUTOR)],
        ),
        (
            "APPROVED with CI red flips to pending-contributor",
            dict(
                author_login="alice",
                labels=[MAINTAINER],
                comments=[],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z")],
                review_comments=[],
                ci_red=True,
            ),
            "ci-red",
            [CONTRIBUTOR],
            [("remove", MAINTAINER), ("add", CONTRIBUTOR)],
        ),
        (
            "bot and excluded-bot APPROVED reviews are ignored after CHANGES_REQUESTED",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR],
                comments=[],
                reviews=[
                    {"user": maintainer, "state": "CHANGES_REQUESTED", "submitted_at": "2026-12-27T01:00:00Z"},
                    approved(bot, "2026-12-27T02:00:00Z"),
                    approved(excluded_bot, "2026-12-27T03:00:00Z"),
                ],
                review_comments=[],
            ),
            "contributor-ball:review:CHANGES_REQUESTED",
            [CONTRIBUTOR],
            [],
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
            [("add", MAINTAINER)],
        ),
        # Issue #1882: closing-soon + non-author APPROVED review replay fixtures
        (
            "closing-soon + trusted non-author APPROVED on current head clears closing-soon and flips to pending-maintainer (add MAINTAINER first)",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z")],
                review_comments=[],
            ),
            f"set:{MAINTAINER}",
            [MAINTAINER],
            [("add", MAINTAINER), ("remove", CLOSING), ("remove", CONTRIBUTOR)],
        ),
        (
            "closing-soon (without pending-contributor) + trusted non-author APPROVED adds pending-maintainer first then clears closing-soon",
            dict(
                author_login="alice",
                labels=[CLOSING],
                comments=[],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z", assoc="COLLABORATOR")],
                review_comments=[],
            ),
            f"set:{MAINTAINER}",
            [MAINTAINER],
            [("add", MAINTAINER), ("remove", CLOSING)],
        ),
        (
            "closing-soon (no label event found) + trusted non-author APPROVED clears closing-soon and flips to pending-maintainer",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z", assoc="OWNER")],
                review_comments=[],
                closing_event_found=False,
            ),
            f"set:{MAINTAINER}",
            [MAINTAINER],
            [("add", MAINTAINER), ("remove", CLOSING), ("remove", CONTRIBUTOR)],
        ),
        (
            "closing-soon (no label event found) without valid approval skips",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[],
                reviews=[],
                review_comments=[],
                closing_event_found=False,
            ),
            "closing-soon:skip-no-label-event",
            [CONTRIBUTOR, CLOSING],
            [],
        ),
        (
            "closing-soon + trusted non-author APPROVED + draft does not clear closing-soon",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z")],
                review_comments=[],
                draft=True,
            ),
            "draft:skip",
            [CONTRIBUTOR, CLOSING],
            [],
        ),
        (
            "closing-soon + trusted non-author APPROVED + merge conflict does not clear closing-soon",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z")],
                review_comments=[],
                mergeable=False,
            ),
            "conflict:skip",
            [CONTRIBUTOR, CLOSING],
            [],
        ),
        (
            "closing-soon + trusted non-author APPROVED + needs-rebase does not clear closing-soon",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING, "needs-rebase"],
                comments=[],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z")],
                review_comments=[],
            ),
            "conflict:skip",
            [CONTRIBUTOR, CLOSING, "needs-rebase"],
            [],
        ),
        (
            "closing-soon + trusted non-author APPROVED + CI red does not clear closing-soon",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z")],
                review_comments=[],
                ci_red=True,
            ),
            "ci-red",
            [CONTRIBUTOR, CLOSING],
            [],
        ),
        (
            "closing-soon + trusted self-approval does not clear closing-soon",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[],
                reviews=[approved(author, "2026-12-27T01:00:00Z", assoc="OWNER")],
                review_comments=[],
            ),
            "closing-soon:skip-no-author-response",
            [CONTRIBUTOR, CLOSING],
            [],
        ),
        (
            "closing-soon + APPROVED with missing commit_id (None) does not clear closing-soon",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z", commit_id=None)],
                review_comments=[],
            ),
            "closing-soon:skip-no-author-response",
            [CONTRIBUTOR, CLOSING],
            [],
        ),
        (
            "closing-soon + author activity after closing-soon takes precedence over approval and restarts pending-contributor",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[{"user": author, "created_at": "2026-12-27T02:00:00Z"}],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z")],
                review_comments=[],
                author_activity_after_closing=True,
            ),
            f"set:{MAINTAINER}",
            [MAINTAINER],
            [("remove", CLOSING), ("remove", CONTRIBUTOR), ("add", CONTRIBUTOR), ("add", MAINTAINER), ("remove", CONTRIBUTOR)],
        ),
        (
            "closing-soon + APPROVED followed by non-author comment does not clear closing-soon",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[{"user": maintainer, "created_at": "2026-12-27T02:00:00Z"}],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z")],
                review_comments=[],
            ),
            "closing-soon:skip-no-author-response",
            [CONTRIBUTOR, CLOSING],
            [],
        ),
        (
            "closing-soon + APPROVED followed by non-author review-thread reply does not clear closing-soon",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z")],
                review_comments=[{"user": maintainer, "created_at": "2026-12-27T02:00:00Z"}],
            ),
            "closing-soon:skip-no-author-response",
            [CONTRIBUTOR, CLOSING],
            [],
        ),
        (
            "closing-soon + author activity after closing-soon still clears closing-soon and restarts pending-contributor",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[{"user": author, "created_at": "2026-12-27T02:00:00Z"}],
                reviews=[{"user": maintainer, "state": "CHANGES_REQUESTED", "submitted_at": "2026-12-27T01:00:00Z"}],
                review_comments=[],
                author_activity_after_closing=True,
            ),
            f"set:{MAINTAINER}",
            [MAINTAINER],
            [("remove", CLOSING), ("remove", CONTRIBUTOR), ("add", CONTRIBUTOR), ("add", MAINTAINER), ("remove", CONTRIBUTOR)],
        ),
        (
            "closing-soon + untrusted non-author APPROVED (NONE) does not clear closing-soon",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[],
                reviews=[approved(outsider, "2026-12-27T01:00:00Z", assoc="NONE")],
                review_comments=[],
            ),
            "closing-soon:skip-no-author-response",
            [CONTRIBUTOR, CLOSING],
            [],
        ),
        (
            "closing-soon + stale APPROVED commit_id does not clear closing-soon",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[],
                reviews=[approved(maintainer, "2026-12-27T01:00:00Z", commit_id=OLD_SHA)],
                review_comments=[],
                head_sha=HEAD_SHA,
            ),
            "closing-soon:skip-no-author-response",
            [CONTRIBUTOR, CLOSING],
            [],
        ),
        (
            "closing-soon + APPROVED -> DISMISSED (with review_dismissed timeline) does not clear closing-soon",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[{"user": author, "created_at": "2026-12-27T02:00:00Z"}],
                reviews=[
                    {
                        "id": 105,
                        "user": maintainer,
                        "state": "DISMISSED",
                        "submitted_at": "2026-12-27T01:00:00Z",
                        "author_association": "MEMBER",
                        "commit_id": HEAD_SHA,
                    }
                ],
                review_comments=[],
                timeline_events=[
                    {
                        "event": "review_dismissed",
                        "created_at": "2026-12-27T03:00:00Z",
                        "dismissed_review": {"review_id": 105, "state": "approved"},
                    }
                ],
            ),
            "closing-soon:skip-no-author-response",
            [CONTRIBUTOR, CLOSING],
            [],
        ),
        (
            "closing-soon + APPROVED -> CHANGES_REQUESTED does not clear closing-soon",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[],
                reviews=[
                    approved(maintainer, "2026-12-27T01:00:00Z"),
                    {"user": maintainer, "state": "CHANGES_REQUESTED", "submitted_at": "2026-12-27T02:00:00Z"},
                ],
                review_comments=[],
            ),
            "closing-soon:skip-no-author-response",
            [CONTRIBUTOR, CLOSING],
            [],
        ),
        (
            "closing-soon + bot and excluded-bot APPROVED reviews do not clear closing-soon",
            dict(
                author_login="alice",
                labels=[CONTRIBUTOR, CLOSING],
                comments=[],
                reviews=[
                    approved(bot, "2026-12-27T02:00:00Z"),
                    approved(excluded_bot, "2026-12-27T03:00:00Z"),
                ],
                review_comments=[],
            ),
            "closing-soon:skip-no-author-response",
            [CONTRIBUTOR, CLOSING],
            [],
        ),
    ]

    for name, kwargs, expected_action, expected_labels, expected_ops in fixtures:
        action, labels, ops = decide_labels(**kwargs)
        assert action == expected_action, f"{name}: expected action {expected_action!r}, got {action!r}"
        assert labels == expected_labels, f"{name}: expected labels {expected_labels!r}, got {labels!r}"
        assert ops == expected_ops, f"{name}: expected ops {expected_ops!r}, got {ops!r}"
        print(f"PASS {name}: {action} | labels={labels} | ops={ops}")
    print(f"ALL {len(fixtures)}/{len(fixtures)} FIXTURES PASSED")


def main() -> int:
    verify_workflow_script()
    print(f"YAML + script guard OK: {WORKFLOW.relative_to(ROOT)}")
    run_fixtures()
    return 0


if __name__ == "__main__":
    sys.exit(main())
