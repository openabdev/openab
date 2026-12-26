# Control Directives

## Overview

For a single Discord dispatch, see [Task-scoped directives](#task-scoped-directives-discord).

Users can configure session-level parameters by adding `[[key:value]]` directives to their first message. These are parsed and stripped before the prompt reaches the agent.

## Session format

```
@Bot [[ws:@openab]] [[title:Fix CI workflow]]
help me debug the smoke test failures
```

Rules:
- Session directives are only processed on the **first message** of a session
- Consecutive `[[key:value]]` tokens at the start = directive header
- First non-directive token/line = prompt content begins
- Later `[[key:value]]` text in the message body is preserved verbatim
- Duplicate keys: last value wins
- Unknown keys: silently ignored (forward compatible)
- Directives may span multiple lines:
  ```
  [[ws:@openab]]
  [[title:Review PR]]
  please review this change
  ```

## Available Directives

### `ws` — Workspace

Set the session's working directory. The agent starts with this path as cwd, loading steering files and skills from it.

```
[[ws:~/projects/myapp]]
[[ws:@openab]]
```

**Alias syntax:** Use `@name` to reference a configured alias (see [Workspaces](workspaces.md)).

**Security:**
- Path must be absolute (`~` or `/` prefix)
- `~` expands to bot home directory (`$HOME`)
- Path must exist and be a directory
- Path must be within bot home subtree (symlink escapes caught by canonicalization)
- Invalid paths abort the session with a user-visible error

### `title` — Thread Title

Set the initial thread/channel title (max 100 characters, truncated silently).

```
[[title:Bug triage #42]]
```

- Empty value (`[[title:]]`) = use auto-generated title
- The agent may override this later per its own workflow

## Session behavior

- Session directives are **immutable** — once a session starts, parameters cannot be changed mid-conversation
- To change workspace or title, start a new session
- If no `[[ws:...]]` is specified, the session uses the bot's default working directory
- If workspace resolution fails on a new session, the session is not created. However, `[[title:...]]` is applied independently before workspace validation — the thread title may already be set even if the session aborts.

## Task-scoped directives (Discord)

A coordinator bot can request a model, reasoning effort, or both for one prompt on the first or any later message. Use a real Discord mention of the worker and put the header before the prompt.

```text
@Worker [[scope:task]][[model:gemini-4-carbon]][[effort:low]]
Summarize the changes in this thread.
```

The example values are adapter-specific. Use the exact IDs reported by the worker. `[[scope:task]][[model:MODEL_ID]]` and `[[scope:task]][[effort:EFFORT_ID]]` each require a separate matching grant. An omitted setting must retain its baseline value. If that is impossible, the task fails.

### Configure one route

Recognition is **off by default**. An absent or empty `discord.task_grants` list leaves messages on the legacy path, where header text may reach the agent literally. There is no separate environment switch. Before testing, configure ordinary bot admission and verify the worker can receive the mention. Membership in `trusted_bot_ids` alone grants no control over settings.

**Before enabling grants:** Scoped turns are refused when Kiro workflows are enabled because workflow output may arrive after `end_turn`.

Append the following table after the existing Discord settings. Replace all placeholder IDs with positive decimal strings without leading zeros. Restart the worker to load the configuration.

```toml
[[discord.task_grants]]
coordinator = "<COORDINATOR_BOT_ID>"
worker = "<WORKER_BOT_ID>"
guild = "<GUILD_ID>"
channel = "<PARENT_CHANNEL_ID>"
thread = "<EXISTING_THREAD_ID>"
model = "gemini-4-carbon"
effort = "low"
```

- One grant must match every field. A request specifying both model and effort requires one grant containing that exact pair. Two single-option grants cannot be combined. Omitted options match only when omitted on both sides. Omitting `thread` permits a top-level message starting its own thread. It never grants access to every existing thread in that channel.
- A nonempty valid list enables recognition. One invalid entry fails startup. Coordinator and worker must differ, as must parent and thread. Supply at least one setting. Empty, untrimmed or unrepresentable values are invalid. Local validation cannot establish that an ID exists.
- Use a direct guild bot message mentioning only the intended worker. Webhooks, replies, forwards, quoted headers, mass or role mentions and ambiguous targets cannot authorize an override. Reaction mappings cannot initiate one either.
- A recognized task needs a nonempty prompt. Duplicate keys, unknown keys, malformed headers, scope alone and mixing `ws` or `title` with task controls are rejected. The header is removed before dispatch. Later examples in the body remain literal. Without task scope, session rules above still apply.
- The worker verifies the resolved route and rejects replays, including events before startup and IDs outside the retained 4,096-ID window. Use one active handler per worker and an accurate clock. A later routing failure can consume the message ID. Check the audit before sending a fresh request.

### Execution and verification

Each task runs alone. Other turns sharing the session wait. Human model and effort controls may report busy. Reopen the menu after the turn. Other sessions can continue independently.

The adapter must report both current values and support strict, idempotent setting confirmation. The worker confirms the baseline, sets and verifies the model, refreshes the effort choices, then verifies effort and the effective pair. Unsupported or unconfirmed settings never trigger a fallback prompt. After one prompt, a confirmed terminal result (including an error or cancellation) allows restoration and verification. A cancellation request alone does not establish termination.

Test in an isolated thread with a normal message, a scoped request, then another normal message. Compare the same session before and after. Match the SHA-256 fingerprint of the decimal Discord message ID to `correlation`. Look for `allowed`, `baseline_verified`, verified apply, stopped execution with delivery, then verified restore. Check the final audit even if a reply appeared. Fingerprints permit correlation and are not anonymous. Keep raw identifiers, prompts and credentials out of shared evidence.

### Recover a quarantined session

Use one pool owner and a persistent mapping directory. Before the first setter, the worker creates `task-<session-key-sha256>.pending` beside `thread_map.json` in the worker’s `$HOME/.openab/` by default (`/tmp/.openab/` if `HOME` is unset). It records the correlation fingerprint and UTC creation time. A marker can represent a live task. Never delete it based on age. The fence covers process restarts. It does not guarantee durability after power loss.

Uncertain termination, connection loss or failed restoration can leave the fence in place. Prompt and usage requests are blocked, menus withhold settings and cancellation remains available. Match the marker filename and correlation to the audit reason.

1. Pause incoming work. While the worker is running, use Discord `/reset` in the affected thread. It drops buffered messages, cancels the turn, clears the workspace association and removes the resumable session mapping. Look for “Session reset” or the worker’s `session reset` log. The internal `SessionPool::discard_session` rollback path also removes the mapping but preserves the workspace. Neither operation clears the fence.
2. Stop the worker and prevent automatic restart. Check the process supervisor for termination of the old ACP child and verify that `thread_map.json` no longer contains the affected `discord:<thread-id>` key. A reset acknowledgment can precede process exit. If the worker was already stopped, verify prior reset or discard using the logs and mapping. A restart or “No active session” alone is insufficient. If any check is inconclusive, leave the marker in place and investigate.
3. Remove only the matching marker from the mapping directory. Never clear all pending files.
4. Restart the worker and verify normal settings with an ordinary message before resuming tasks.

## Relationship to Output Directives

| Aspect | Output Directives | Control Directives |
|--------|-------------------|-------------------|
| Direction | Agent → Platform | User → Bot |
| Timing | Every response | First message for session settings, any eligible Discord message for a task |
| Syntax | `[[key:value]]` | `[[key:value]]` |

## Future Directives (Phase 2+)

| Directive | Purpose |
|-----------|---------|
| `[[model:...]]` | Select a persistent session model |
| `[[repo:owner/repo]]` | Bind GitHub repository context |
| `[[timeout:300]]` | Session timeout in seconds |

## See Also

- [Workspaces](workspaces.md) — configuring workspace aliases
- [Output Directives](output-directives.md) — agent → platform directives
- [ADR: Control Directives](adr/control-directives.md) — design rationale
