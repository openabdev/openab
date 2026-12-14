use crate::inbox::{
    now_ms, read_in_flight, read_unread, read_unread_after, read_watermark,
    DEFAULT_READ_UNREAD_LIMIT,
};
use crate::lock::is_waiter_alive;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum HookDecision {
    Silent {
        reason: String,
    },
    WakeDelivery {
        count: usize,
        from_offset: u64,
        to_offset: u64,
    },
    WakeRearm {
        reason: String,
    },
}

pub fn evaluate_hook(state_dir: &Path, grace_secs: u64) -> Result<HookDecision> {
    evaluate_hook_at(state_dir, grace_secs, now_ms())
}

pub fn evaluate_hook_at(
    state_dir: &Path,
    grace_secs: u64,
    current_ms: u64,
) -> Result<HookDecision> {
    if is_waiter_alive(state_dir)? {
        return Ok(HookDecision::Silent {
            reason: "waiter_alive".to_string(),
        });
    }

    let watermark = read_watermark(state_dir)?;
    let grace_ms = grace_secs.saturating_mul(1000);
    let in_flight = read_in_flight(state_dir)?;

    let within_grace = in_flight
        .as_ref()
        .is_some_and(|inf| current_ms.saturating_sub(inf.started_at_ms) < grace_ms);

    if within_grace {
        if let Some(inf) = &in_flight {
            // Probe strictly after `in_flight.to_offset` so >= 1,000 older unread
            // events never hide newer offsets beyond DEFAULT_READ_UNREAD_LIMIT (R2-F3).
            let newer = read_unread_after(
                state_dir,
                inf.to_offset.max(watermark),
                DEFAULT_READ_UNREAD_LIMIT,
            )?;
            if let (Some(first), Some(last)) = (newer.first(), newer.last()) {
                return Ok(HookDecision::WakeDelivery {
                    count: newer.len(),
                    from_offset: first.offset,
                    to_offset: last.offset,
                });
            }
            return Ok(HookDecision::Silent {
                reason: "in_flight_grace".to_string(),
            });
        }
    }

    let unread = read_unread(state_dir, watermark)?;
    if let (Some(first), Some(last)) = (unread.first(), unread.last()) {
        return Ok(HookDecision::WakeDelivery {
            count: unread.len(),
            from_offset: first.offset,
            to_offset: last.offset,
        });
    }

    if within_grace {
        return Ok(HookDecision::Silent {
            reason: "in_flight_grace".to_string(),
        });
    }

    Ok(HookDecision::WakeRearm {
        reason: "waiter_gone_empty_inbox".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::{DiscordMessage, DiscordUser};
    use crate::inbox::{set_in_flight, write_watermark, InboxWriter};
    use crate::lock::WaiterLock;
    use tempfile::TempDir;

    fn msg(id: &str) -> DiscordMessage {
        DiscordMessage {
            id: id.to_string(),
            channel_id: "c1".to_string(),
            guild_id: Some("g1".to_string()),
            author: DiscordUser {
                id: "u1".to_string(),
                username: None,
                bot: false,
            },
            content: "hi".to_string(),
            timestamp: "2026-12-14T00:00:00Z".to_string(),
            mentions: vec![],
            mention_roles: vec![],
        }
    }

    #[test]
    fn waiter_alive_is_silent() {
        let dir = TempDir::new().unwrap();
        let _lock = WaiterLock::acquire(dir.path()).unwrap();
        let dec = evaluate_hook_at(dir.path(), 120, 5000).unwrap();
        assert_eq!(
            dec,
            HookDecision::Silent {
                reason: "waiter_alive".to_string()
            }
        );
    }

    #[test]
    fn waiter_gone_with_in_flight_within_grace_is_silent() {
        let dir = TempDir::new().unwrap();
        let mut writer = InboxWriter::open(dir.path()).unwrap();
        writer.append_message(&msg("m1")).unwrap();
        set_in_flight(dir.path(), 1, 1, 10_000).unwrap();

        // 30s later (< 120s grace): silent, no duplicate delivery
        let dec = evaluate_hook_at(dir.path(), 120, 40_000).unwrap();
        assert_eq!(
            dec,
            HookDecision::Silent {
                reason: "in_flight_grace".to_string()
            }
        );

        // 121s later (>= 120s grace): wake with delivery
        let dec = evaluate_hook_at(dir.path(), 120, 131_000).unwrap();
        assert_eq!(
            dec,
            HookDecision::WakeDelivery {
                count: 1,
                from_offset: 1,
                to_offset: 1,
            }
        );
    }

    #[test]
    fn waiter_gone_empty_inbox_after_grace_wakes_for_rearm() {
        let dir = TempDir::new().unwrap();
        write_watermark(dir.path(), 0).unwrap();
        let dec = evaluate_hook_at(dir.path(), 120, 5000).unwrap();
        assert_eq!(
            dec,
            HookDecision::WakeRearm {
                reason: "waiter_gone_empty_inbox".to_string()
            }
        );
    }

    #[test]
    fn hook_check_within_grace_surfaces_only_new_offsets_after_in_flight() {
        let dir = TempDir::new().unwrap();
        let mut writer = InboxWriter::open(dir.path()).unwrap();
        writer.append_message(&msg("m1")).unwrap();
        writer.append_message(&msg("m2")).unwrap();
        set_in_flight(dir.path(), 1, 2, 10_000).unwrap();

        // Append offset 3 while offsets 1..2 are in-flight within grace
        writer.append_message(&msg("m3")).unwrap();

        let dec = evaluate_hook_at(dir.path(), 120, 40_000).unwrap();
        assert_eq!(
            dec,
            HookDecision::WakeDelivery {
                count: 1,
                from_offset: 3,
                to_offset: 3,
            }
        );

        // After grace expires, full un-acked range 1..3 is surfaced
        let dec_after = evaluate_hook_at(dir.path(), 120, 140_000).unwrap();
        assert_eq!(
            dec_after,
            HookDecision::WakeDelivery {
                count: 3,
                from_offset: 1,
                to_offset: 3,
            }
        );
    }

    #[test]
    fn hook_check_detects_new_offset_beyond_1000_read_cap_during_grace() {
        let dir = TempDir::new().unwrap();
        let mut writer = InboxWriter::open(dir.path()).unwrap();
        for i in 1..=1000 {
            writer.append_message(&msg(&format!("m-{i}"))).unwrap();
        }
        set_in_flight(dir.path(), 1, 1000, 10_000).unwrap();

        // Append offset 1001 beyond DEFAULT_READ_UNREAD_LIMIT (1000)
        writer.append_message(&msg("m-1001")).unwrap();

        let dec = evaluate_hook_at(dir.path(), 120, 40_000).unwrap();
        assert_eq!(
            dec,
            HookDecision::WakeDelivery {
                count: 1,
                from_offset: 1001,
                to_offset: 1001,
            }
        );
    }
}
