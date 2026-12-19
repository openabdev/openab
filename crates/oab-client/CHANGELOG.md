# Changelog

All notable changes to `oab-client` are documented in this file.

## 0.3.0 (unreleased)

### Breaking Changes
- Removed the in-product supervisor (`oab-client supervise-daemon`, `supervisor_status.json`, `supervisor-daemon.lock`), the `supervised` verdict, and the `supervision.supervisor_alive` JSON field (#1745).
- Removed `contrib/supervision/oab-client-daemon.service` and `contrib/supervision/oab-client-supervise-daemon.sh`.
- Detached `hook-only` spawning no longer captures per-exit `stderr_tail` or `exit_code` in `daemon_spawn_log.jsonl`.

### Added
- Bounded startup ownership (`STARTUP_GRACE_SECS = 150`) via `(pid, pid_start_time)` recorded in `daemon_spawn_log.jsonl`: while a recently spawned daemon is still alive within the grace window (covering slow token vending), `hook-check` returns `healthy` with `reason: "daemon_starting"` without spawning a duplicate or burning breaker budget.
- `--tick-cadence-secs` forwarding and unswallowed `hook-check` JSON stdout in `contrib/supervision/oab-client-guard.sh`.
- Upgrade runbook in `README.md` for migrating from v0.2.x supervisor deployments.

### Changed
- `oab-client hook-check` is now the sole, stateless supervision entry point: when the daemon is unhealthy and not starting, it directly relaunches `oab-client daemon` detached, freshly re-reading `client_config.json` on every relaunch and logging `(pid, pid_start_time, start_ts)` to `daemon_spawn_log.jsonl` (#1745).
- `detect_churn` / `detect_churn_with_window` now evaluate distinct PIDs started (`start_ts`) within the cadence-scaled window (`effective_breaker_window_secs`), without relying on `exit_ts` or lifetime fields, and healthy daemons are never masked by churn.
- Cadence-scaled circuit breaker (`max(600, 4 * cadence + 1)`), fixed 600 s churn-escalation dedupe, and unmasked `{ supervision, wake }` JSON output are preserved (#1736, #1745).
