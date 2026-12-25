//! Discord task controls are independent of normal bot admission.
use super::{timestamp_ms_to_snowflake, ChannelRef, Message, MessageType, UserId};
use crate::config::TaskGrant;
use crate::directives::{task_ingress, TaskOptions};
use std::collections::BTreeSet;
use std::sync::Mutex;

pub struct TaskPolicy {
    grants: Vec<TaskGrant>,
    seen: Mutex<BTreeSet<u64>>,
    minimum_id: u64,
}

impl TaskPolicy {
    pub fn new(grants: Vec<TaskGrant>) -> anyhow::Result<Self> {
        for (i, g) in grants.iter().enumerate() {
            for (field, id) in [
                ("coordinator", Some(&g.coordinator)),
                ("guild", Some(&g.guild)),
                ("channel", Some(&g.channel)),
                ("worker", Some(&g.worker)),
                ("thread", g.thread.as_ref()),
            ] {
                if let Some(id) = id {
                    anyhow::ensure!(
                        id.parse::<u64>()
                            .is_ok_and(|n| n != 0 && n.to_string() == *id),
                        "discord.task_grants[{i}].{field} requires a canonical positive Discord ID"
                    );
                }
            }
            anyhow::ensure!(
                g.coordinator != g.worker,
                "discord.task_grants[{i}].coordinator must differ from worker"
            );
            anyhow::ensure!(
                g.thread.as_ref() != Some(&g.channel),
                "discord.task_grants[{i}].thread must differ from channel"
            );
            // Scope alone is not a request. Match the task_ingress value grammar.
            anyhow::ensure!(
                g.model.is_some() || g.effort.is_some(),
                "discord.task_grants[{i}] requires model or effort"
            );
            for v in [&g.model, &g.effort].into_iter().flatten() {
                anyhow::ensure!(
                    !v.is_empty() && v.trim() == v && !v.contains(['[', ']', '\r', '\n']),
                    "discord.task_grants[{i}] has an invalid model or effort"
                );
            }
        }
        // Reject events predating this handler, including replay after restart.
        let now = chrono::Utc::now().timestamp_millis() as u64;
        Ok(Self {
            grants,
            seen: Mutex::default(),
            minimum_id: timestamp_ms_to_snowflake(now + 1).get(),
        })
    }

    pub(super) fn enabled(&self) -> bool {
        !self.grants.is_empty()
    }

    /// Do not allow old events back in when the bounded replay window fills.
    fn claim(&self, id: u64) -> bool {
        const WINDOW: usize = 4096;
        let Ok(mut seen) = self.seen.lock() else {
            return false;
        };
        if id < self.minimum_id
            || (seen.len() == WINDOW && seen.first().is_some_and(|first| id <= *first))
        {
            return false;
        }
        let fresh = seen.insert(id);
        if seen.len() > WINDOW {
            seen.pop_first();
        }
        fresh
    }

    pub(super) fn inspect(
        &self,
        msg: &Message,
        worker: UserId,
        prompt: String,
    ) -> Result<(String, Option<TaskOptions>), &'static str> {
        if !self.enabled() {
            return Ok((prompt, None));
        }
        let text = prompt.trim_start();
        let unquoted = text.trim_start_matches(['>', ' ', '\t']);
        // This first-line check relies on PR1 task_ingress honoring only leading directives.
        if unquoted != text
            && !matches!(
                task_ingress(unquoted.lines().next().unwrap_or_default().into(), true),
                Ok((_, None))
            )
        {
            return Err("quoted_task");
        }
        let (body, options) = task_ingress(prompt, true).map_err(|_| "invalid_header")?;
        if options.is_some()
            && (!msg.author.bot
                || msg.webhook_id.is_some()
                || msg.kind != MessageType::Regular
                || msg.message_reference.is_some()
                || msg.referenced_message.is_some()
                || !msg.message_snapshots.is_empty()
                || msg.guild_id.is_none()
                || msg.mention_everyone
                || !msg.mention_roles.is_empty()
                || msg.mentions.len() != 1
                || msg.mentions[0].id != worker
                || !msg.mentions[0].bot)
        {
            return Err("invalid_origin_or_target");
        }
        Ok((body, options))
    }

    pub(super) fn authorize(
        &self,
        msg: &Message,
        worker: UserId,
        parent: Option<u64>,
        options: &TaskOptions,
    ) -> bool {
        let Some(guild) = msg.guild_id else {
            return false;
        };
        let source = msg.channel_id.get();
        let channel = parent.unwrap_or(source);
        let thread = parent.map(|_| source.to_string());
        // One exact grant, never a cross-product of separate policies.
        self.grants.iter().any(|g| {
            g.coordinator == msg.author.id.to_string()
                && g.worker == worker.to_string()
                && g.guild == guild.to_string()
                && g.channel == channel.to_string()
                && g.thread == thread
                && g.model == options.model
                && g.effort == options.effort
        }) && self.claim(msg.id.get())
    }
}

/// Log only stable fingerprints, including for untrusted or rejected values.
pub(super) fn audit(
    msg: &Message,
    worker: UserId,
    route: Option<&ChannelRef>,
    requested: Option<&TaskOptions>,
    decision: &str,
) {
    use crate::acp::task::tag;
    let key = route
        .map(ChannelRef::pool_key)
        .unwrap_or_else(|| format!("discord:{}", msg.channel_id));
    tracing::info!(
        correlation = %tag(&msg.id.to_string()),
        channel = %tag(&msg.channel_id.to_string()),
        coordinator = %tag(&msg.author.id.to_string()),
        worker = %tag(&worker.to_string()),
        session = %tag(&key),
        model = ?requested.and_then(|o| o.model.as_deref()).map(tag),
        effort = ?requested.and_then(|o| o.effort.as_deref()).map(tag),
        authorization = decision,
        "task authorization"
    );
}

/// A top-level grant covers only the thread created from this message.
/// An existing thread requires its own grant and its verified parent.
pub(super) fn route_matches(msg: &Message, parent: Option<u64>, route: &ChannelRef) -> bool {
    let source = msg.channel_id.get();
    route.platform == "discord"
        && route.thread_id.is_none()
        && route.parent_id.as_deref() == Some(parent.unwrap_or(source).to_string().as_str())
        && route.channel_id == parent.map_or(msg.id.get(), |_| source).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DiscordConfig;
    use serenity::all::{ChannelId, GuildId, MessageId, WebhookId};

    const HEADER: &str = "[[scope:task]][[model:m]][[effort:low]] run";

    fn fixture() -> (TaskPolicy, Message, UserId) {
        let config: DiscordConfig = toml::from_str(
            r#"
            bot_token = "dummy"
            [[task_grants]]
            coordinator = "1"
            guild = "2"
            channel = "3"
            thread = "4"
            worker = "5"
            model = "m"
            effort = "low"
        "#,
        )
        .unwrap();
        let mut policy = TaskPolicy::new(config.task_grants).unwrap();
        policy.minimum_id = 10;
        let mut msg = Message::default();
        msg.author.bot = true;
        msg.author.id = UserId::new(1);
        msg.guild_id = Some(GuildId::new(2));
        msg.channel_id = ChannelId::new(4);
        msg.id = MessageId::new(11);
        let mut target = msg.author.clone();
        target.id = UserId::new(5);
        let worker = target.id;
        msg.mentions.push(target);
        (policy, msg, worker)
    }

    #[test]
    fn invalid_grants_fail_at_construction() {
        let cases: &[fn(&mut TaskGrant)] = &[
            |g| g.coordinator.clear(),
            |g| g.guild = "x".into(),
            |g| g.channel = "03".into(),
            |g| g.worker = "0".into(),
            |g| g.thread = Some("18446744073709551616".into()),
            |g| g.model = Some(" m".into()),
            |g| g.effort = Some("bad]".into()),
            |g| {
                g.model = None;
                g.effort = None;
            },
        ];
        for mutate in cases {
            let mut grants = fixture().0.grants;
            let mut bad = fixture().0.grants.remove(0);
            mutate(&mut bad);
            grants.push(bad);
            assert!(TaskPolicy::new(grants).is_err());
        }
        for (same_user, reason) in [
            (true, "coordinator must differ from worker"),
            (false, "thread must differ from channel"),
        ] {
            let mut grants = fixture().0.grants;
            let mut bad = fixture().0.grants.remove(0);
            if same_user {
                bad.coordinator = bad.worker.clone();
            } else {
                bad.thread = Some(bad.channel.clone());
            }
            grants.push(bad);
            let error = TaskPolicy::new(grants).err().unwrap();
            assert_eq!(
                error.to_string(),
                format!("discord.task_grants[1].{reason}")
            );
        }
        for model_only in [true, false] {
            let mut grants = fixture().0.grants;
            if model_only {
                grants[0].effort = None;
            } else {
                grants[0].model = None;
            }
            assert!(TaskPolicy::new(grants).is_ok());
        }
    }

    #[test]
    fn scope_only_is_rejected_and_later_examples_are_literal() {
        let (p, msg, w) = fixture();
        assert!(p.inspect(&msg, w, "[[scope:task]] run".into()).is_err());
        assert!(p
            .inspect(&msg, w, "> [[model:m]][[scope:task]] run".into())
            .is_err());
        for text in [
            "> [[title:note]] example [[scope:task]]",
            "> [[title:note]]\n[[scope:task]]",
        ] {
            assert_eq!(
                p.inspect(&msg, w, text.into()).unwrap(),
                (text.into(), None)
            );
        }
    }

    #[test]
    fn trusted_bot_alone_has_no_grant_and_preserves_legacy_input() {
        let cfg: DiscordConfig =
            toml::from_str("bot_token='dummy'\ntrusted_bot_ids=['1']").unwrap();
        let (_, msg, worker) = fixture();
        let policy = TaskPolicy::new(cfg.task_grants).unwrap();
        assert!(policy.grants.is_empty());
        assert_eq!(
            policy.inspect(&msg, worker, HEADER.into()).unwrap(),
            (HEADER.into(), None)
        );
    }

    #[test]
    fn reject_invalid_origins_targets_quotes_and_headers() {
        let (p, msg, w) = fixture();
        let mutations: &[fn(&mut Message)] = &[
            |m| m.author.bot = false,
            |m| m.webhook_id = Some(WebhookId::new(7)),
            |m| m.guild_id = None,
            |m| m.mentions.clear(),
            |m| m.mentions.push(m.author.clone()),
            |m| m.mentions[0].id = UserId::new(6),
            |m| m.mention_everyone = true,
            |m| m.referenced_message = Some(Box::default()),
            |m| {
                m.message_reference = Some(serenity::all::MessageReference::new(
                    serenity::all::MessageReferenceKind::Forward,
                    m.channel_id,
                ))
            },
        ];
        for mutate in mutations {
            let mut bad = msg.clone();
            mutate(&mut bad);
            assert!(p.inspect(&bad, w, HEADER.into()).is_err());
        }
        for text in [
            "> [[scope:task]][[model:m]] run",
            "[[scope:task]][[model:m]][[model:n]] run",
            "[[scope:task]][[effort:",
        ] {
            assert!(p.inspect(&msg, w, text.into()).is_err());
        }
        assert_eq!(p.inspect(&msg, w, "ordinary".into()).unwrap().1, None);
    }

    #[test]
    fn exact_grant_and_replay_protection() {
        let (mut p, msg, w) = fixture();
        let (body, options) = p.inspect(&msg, w, HEADER.into()).unwrap();
        assert_eq!(body, "run");
        let o = options.unwrap();
        let mut second = fixture().0.grants.remove(0);
        second.model = Some("other".into());
        second.effort = Some("high".into());
        p.grants.push(second);
        for (model, effort) in [
            (Some("m"), Some("high")),
            (Some("other"), Some("low")),
            (None, Some("low")),
            (Some("m"), None),
            (Some("bad"), Some("bad")),
        ] {
            let bad = TaskOptions {
                model: model.map(String::from),
                effort: effort.map(String::from),
            };
            assert!(!p.authorize(&msg, w, Some(3), &bad));
        }
        for grant_field in ["coordinator", "guild", "channel", "thread", "worker"] {
            let mut denied = msg.clone();
            let mut target = w;
            let mut parent = Some(3);
            match grant_field {
                "coordinator" => denied.author.id = UserId::new(9),
                "guild" => denied.guild_id = Some(GuildId::new(9)),
                "channel" => parent = Some(9),
                "thread" => denied.channel_id = ChannelId::new(9),
                _ => target = UserId::new(9),
            }
            assert!(!p.authorize(&denied, target, parent, &o));
        }
        assert!(!p.authorize(&msg, w, None, &o));
        assert!(p.authorize(&msg, w, Some(3), &o));
        assert!(!p.authorize(&msg, w, Some(3), &o));
        assert!(!p.claim(9));
        for id in 12..4110 {
            assert!(p.claim(id));
        }
        assert!(!p.claim(11));
    }

    #[test]
    fn resolved_thread_cannot_escape_grant() {
        let (mut p, mut msg, w) = fixture();
        let mut route = ChannelRef {
            platform: "discord".into(),
            channel_id: "4".into(),
            parent_id: Some("3".into()),
            thread_id: None,
            origin_event_id: None,
        };
        assert!(route_matches(&msg, Some(3), &route));
        route.channel_id = "9".into();
        assert!(!route_matches(&msg, Some(3), &route));
        msg.channel_id = ChannelId::new(3);
        p.grants[0].thread = None;
        let o = p.inspect(&msg, w, HEADER.into()).unwrap().1.unwrap();
        assert!(p.authorize(&msg, w, None, &o));
        assert!(!route_matches(&msg, None, &route));
        route.channel_id = msg.id.to_string();
        assert!(route_matches(&msg, None, &route));
        route.parent_id = None;
        assert!(!route_matches(&msg, None, &route));
    }

    #[test]
    fn authorization_audit_correlates_allow_and_replay_without_raw_values() {
        let (mut policy, mut msg, worker) = fixture();
        msg.content = "private-fixture-body".into();
        msg.id = MessageId::new(987654321);
        policy.grants[0].effort = Some("private-effort".into());
        let (_, options) = policy
            .inspect(&msg, worker, HEADER.replace("low", "private-effort"))
            .unwrap();
        let options = options.unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(Mutex::new(file.reopen().unwrap()))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        for expected in [true, false] {
            let allowed = policy.authorize(&msg, worker, Some(3), &options);
            assert_eq!(allowed, expected);
            audit(
                &msg,
                worker,
                None,
                Some(&options),
                if allowed {
                    "allowed"
                } else {
                    "denied_or_replayed"
                },
            );
        }
        let logs = std::fs::read_to_string(file.path()).unwrap();
        let correlation = crate::acp::task::tag(&msg.id.to_string());
        for decision in ["allowed", "denied_or_replayed"] {
            assert!(logs
                .lines()
                .any(|line| line.contains(decision) && line.contains(&correlation)));
        }
        for field in [
            "coordinator",
            "worker",
            "channel",
            "session",
            "model",
            "effort",
        ] {
            assert!(logs.contains(&format!("{field}=")));
        }
        for raw in [
            "private-fixture-body",
            "987654321",
            "private-effort",
            "[[scope:",
        ] {
            assert!(!logs.contains(raw));
        }
    }
}
