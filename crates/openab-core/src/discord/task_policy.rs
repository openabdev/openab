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
    pub fn new(grants: Vec<TaskGrant>) -> Self {
        // Reject events predating this handler, including replay after restart.
        let now = chrono::Utc::now().timestamp_millis() as u64;
        Self {
            grants,
            seen: Mutex::default(),
            minimum_id: timestamp_ms_to_snowflake(now + 1).get(),
        }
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
        if self.grants.is_empty() {
            return Ok((prompt, None));
        }
        let text = prompt.trim_start();
        let unquoted = text.trim_start_matches(['>', ' ', '\t', '\n', '\r']);
        if unquoted != text && unquoted.starts_with("[[") && unquoted.contains("[[scope:task") {
            return Err("quoted task");
        }
        let (body, options) = task_ingress(prompt, true)?;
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
            return Err("invalid task origin or target");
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
                && (g.model.is_some() || g.effort.is_some())
        }) && self.claim(msg.id.get())
    }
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
        let mut policy = TaskPolicy::new(config.task_grants);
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
    fn trusted_bot_alone_has_no_grant_and_preserves_legacy_input() {
        let cfg: DiscordConfig =
            toml::from_str("bot_token='dummy'\ntrusted_bot_ids=['1']").unwrap();
        let (_, msg, worker) = fixture();
        let policy = TaskPolicy::new(cfg.task_grants);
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
}
