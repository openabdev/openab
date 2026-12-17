use anyhow::{bail, Result};
use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct MentionFilter {
    pub bot_id: String,
    pub guild_id: Option<String>,
    pub channel_id: Option<String>,
    pub role_id: Option<String>,
    pub allow_dm: bool,
    pub allow_all_scopes: bool,
    pub allow_all_authors: bool,
    pub allowed_authors: Vec<String>,
    pub trusted_bots: Vec<String>,
    /// Trusted *human* senders (#1663). When non-empty, a human mention
    /// passes only if its author is on this list — every other human
    /// mention is discarded before it reaches the inbox, regardless of
    /// the broader author allowlist above (which governs attention, this
    /// one governs authority). Empty = gate disabled (previous behavior).
    pub trusted_senders: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiscordUser {
    pub id: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub bot: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiscordMessage {
    pub id: String,
    pub channel_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    pub author: DiscordUser,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub timestamp: String,
    #[serde(default)]
    pub mentions: Vec<DiscordUser>,
    #[serde(default)]
    pub mention_roles: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiscordEmoji {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

impl DiscordEmoji {
    /// Human-readable summary for inbox `content` (e.g. `"✅"` or `":custom:"`).
    pub fn display(&self) -> String {
        match (&self.name, &self.id) {
            (Some(name), Some(_)) => format!(":{name}:"),
            (Some(name), None) => name.clone(),
            (None, Some(id)) => format!(":{id}:"),
            (None, None) => String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiscordReactionMember {
    #[serde(default)]
    pub user: Option<DiscordUser>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiscordReactionAdd {
    pub user_id: String,
    pub channel_id: String,
    pub message_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub member: Option<DiscordReactionMember>,
    pub emoji: DiscordEmoji,
}

impl DiscordReactionAdd {
    pub fn is_bot(&self) -> bool {
        self.member
            .as_ref()
            .and_then(|m| m.user.as_ref())
            .is_some_and(|u| u.bot)
    }

    pub fn username(&self) -> Option<&str> {
        self.member
            .as_ref()
            .and_then(|m| m.user.as_ref())
            .and_then(|u| u.username.as_deref())
    }
}

impl MentionFilter {
    /// Fail-closed startup validation:
    /// - Requires explicit `--guild-id` and `--channel-id` unless `--allow-all-scopes`
    ///   is explicitly set (note: `--allow-dm` / `--allow-all-scopes` are intentional
    ///   overrides for DMs and multi-channel scopes).
    /// - Requires at least one `--allowed-author` (or `--trusted-bot`) unless
    ///   `--allow-all-authors` is explicitly set (R2-F2).
    pub fn validate(&self) -> Result<()> {
        if !self.allow_all_scopes && (self.guild_id.is_none() || self.channel_id.is_none()) {
            bail!(
                "fail-closed: --guild-id and --channel-id are required unless --allow-all-scopes is explicitly set"
            );
        }
        if !self.allow_all_authors
            && self.allowed_authors.is_empty()
            && self.trusted_bots.is_empty()
            && self.trusted_senders.is_empty()
        {
            bail!(
                "fail-closed: at least one --allowed-author (or --trusted-bot / --trusted-sender) is required unless --allow-all-authors is explicitly set"
            );
        }
        Ok(())
    }

    /// Does this message structurally mention the bot (or a watched role)?
    /// Used only to log discards of real mention attempts, not chatter.
    pub fn structurally_mentions_bot(&self, msg: &DiscordMessage) -> bool {
        msg.mentions.iter().any(|u| u.id == self.bot_id)
            || self
                .role_id
                .as_ref()
                .is_some_and(|rid| msg.mention_roles.iter().any(|r| r == rid))
    }

    /// True when the trusted-sender gate (#1663) is the reason this human
    /// mention is dropped: the gate is configured and the author is not
    /// on it. Gateway logs these as discards; other rejections stay quiet.
    pub fn discarded_by_trust_gate(&self, msg: &DiscordMessage) -> bool {
        !msg.author.bot
            && msg.author.id != self.bot_id
            && !self.trusted_senders.is_empty()
            && !self.trusted_senders.iter().any(|id| id == &msg.author.id)
    }

    pub fn matches(&self, msg: &DiscordMessage) -> bool {
        // Defense-in-depth: fail closed if scope is unconfigured without allow_all_scopes.
        if !self.allow_all_scopes && (self.guild_id.is_none() || self.channel_id.is_none()) {
            return false;
        }

        // Never trigger on messages sent by the bot itself.
        if msg.author.id == self.bot_id {
            return false;
        }

        // Bot-author and human-author trust gates (fail-closed by default).
        if msg.author.bot {
            if !self.trusted_bots.iter().any(|id| id == &msg.author.id) {
                return false;
            }
        } else if !self.allow_all_authors
            && !self.allowed_authors.iter().any(|id| id == &msg.author.id)
            && !self.trusted_senders.iter().any(|id| id == &msg.author.id)
        {
            // Trusted senders satisfy the author gate on their own: the
            // trust list is the stronger, narrower configuration, so an
            // operator who sets only --trusted-sender gets a working
            // daemon whose trust gate below does the discarding.
            return false;
        }

        // Trusted-sender gate (#1663): when configured, only listed human
        // senders' mentions survive; all others are discarded here, before
        // the inbox. This applies on top of the author allowlist — being
        // allowed to wake the agent is not being trusted to be answered.
        if self.discarded_by_trust_gate(msg) {
            return false;
        }

        match &msg.guild_id {
            None => {
                // Direct message
                self.allow_dm
            }
            Some(gid) => {
                if let Some(allowed_guild) = &self.guild_id {
                    if gid != allowed_guild {
                        return false;
                    }
                }
                if let Some(allowed_channel) = &self.channel_id {
                    if &msg.channel_id != allowed_channel {
                        return false;
                    }
                }

                // Match ONLY structured Discord `mentions` / `mention_roles`.
                // Never match raw text substrings (e.g., `<@bot>` in code blocks).
                let bot_mentioned = msg.mentions.iter().any(|u| u.id == self.bot_id);

                let role_mentioned = self
                    .role_id
                    .as_ref()
                    .is_some_and(|rid| msg.mention_roles.iter().any(|r| r == rid));

                bot_mentioned || role_mentioned
            }
        }
    }

    /// Filter `MESSAGE_REACTION_ADD` events (#1680):
    /// - Same scope checks (`guild_id` / `channel_id` / `allow_dm` / `allow_all_scopes`).
    /// - Ignore reactions from the bot itself.
    /// - Bot reactors pass only if listed in `trusted_bots`.
    /// - Human reactors pass only if listed in `trusted_senders` (fail-closed when empty).
    pub fn matches_reaction(&self, reaction: &DiscordReactionAdd) -> bool {
        if !self.allow_all_scopes && (self.guild_id.is_none() || self.channel_id.is_none()) {
            return false;
        }
        if reaction.user_id == self.bot_id {
            return false;
        }
        if reaction.is_bot() {
            if !self.trusted_bots.iter().any(|id| id == &reaction.user_id) {
                return false;
            }
        } else if !self
            .trusted_senders
            .iter()
            .any(|id| id == &reaction.user_id)
            && !(reaction.member.is_none()
                && self.trusted_bots.iter().any(|id| id == &reaction.user_id))
        {
            return false;
        }
        match &reaction.guild_id {
            None => self.allow_dm,
            Some(gid) => {
                if let Some(allowed_guild) = &self.guild_id {
                    if gid != allowed_guild {
                        return false;
                    }
                }
                if let Some(allowed_channel) = &self.channel_id {
                    if &reaction.channel_id != allowed_channel {
                        return false;
                    }
                }
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_filter() -> MentionFilter {
        MentionFilter {
            bot_id: "bot-123".to_string(),
            guild_id: Some("guild-1".to_string()),
            channel_id: Some("chan-1".to_string()),
            role_id: Some("role-9".to_string()),
            allow_dm: false,
            allow_all_scopes: false,
            allow_all_authors: false,
            allowed_authors: vec!["user-42".to_string()],
            trusted_bots: vec![],
            trusted_senders: vec![],
        }
    }

    fn sample_msg() -> DiscordMessage {
        DiscordMessage {
            id: "msg-1".to_string(),
            channel_id: "chan-1".to_string(),
            guild_id: Some("guild-1".to_string()),
            author: DiscordUser {
                id: "user-42".to_string(),
                username: Some("alice".to_string()),
                bot: false,
            },
            content: "hello <@bot-123>".to_string(),
            timestamp: "2026-12-14T00:00:00Z".to_string(),
            mentions: vec![DiscordUser {
                id: "bot-123".to_string(),
                username: Some("muse".to_string()),
                bot: true,
            }],
            mention_roles: vec![],
        }
    }

    #[test]
    fn matches_allowed_guild_channel_and_bot_mention() {
        let filter = sample_filter();
        let msg = sample_msg();
        assert!(filter.matches(&msg));
    }

    #[test]
    fn rejects_wrong_guild() {
        let filter = sample_filter();
        let mut msg = sample_msg();
        msg.guild_id = Some("guild-other".to_string());
        assert!(!filter.matches(&msg));
    }

    #[test]
    fn rejects_wrong_channel() {
        let filter = sample_filter();
        let mut msg = sample_msg();
        msg.channel_id = "chan-other".to_string();
        assert!(!filter.matches(&msg));
    }

    #[test]
    fn rejects_self_message() {
        let filter = sample_filter();
        let mut msg = sample_msg();
        msg.author.id = "bot-123".to_string();
        assert!(!filter.matches(&msg));
    }

    #[test]
    fn rejects_unmentioned_message() {
        let filter = sample_filter();
        let mut msg = sample_msg();
        msg.content = "just chatting".to_string();
        msg.mentions.clear();
        assert!(!filter.matches(&msg));
    }

    #[test]
    fn matches_allowed_role_mention() {
        let filter = sample_filter();
        let mut msg = sample_msg();
        msg.content = "hey <@&role-9>".to_string();
        msg.mentions.clear();
        msg.mention_roles = vec!["role-9".to_string()];
        assert!(filter.matches(&msg));
    }

    #[test]
    fn dm_respects_allow_dm_flag() {
        let mut filter = sample_filter();
        let mut msg = sample_msg();
        msg.guild_id = None;
        msg.mentions.clear();
        msg.content = "hi in dm".to_string();

        assert!(!filter.matches(&msg));
        filter.allow_dm = true;
        assert!(filter.matches(&msg));
    }

    #[test]
    fn fail_closed_when_scope_unconfigured_unless_allow_all() {
        let mut filter = sample_filter();
        filter.guild_id = None;
        assert!(filter.validate().is_err());
        assert!(!filter.matches(&sample_msg()));

        filter.allow_all_scopes = true;
        assert!(filter.validate().is_ok());
        assert!(filter.matches(&sample_msg()));
    }

    #[test]
    fn untrusted_bot_rejected_and_trusted_bot_accepted() {
        let mut filter = sample_filter();
        let mut msg = sample_msg();
        msg.author.id = "other-bot".to_string();
        msg.author.bot = true;

        assert!(!filter.matches(&msg));

        filter.trusted_bots = vec!["other-bot".to_string()];
        assert!(filter.matches(&msg));
    }

    #[test]
    fn non_allowlisted_human_rejected() {
        let mut filter = sample_filter();
        filter.allowed_authors = vec!["user-42".to_string()];

        let mut msg = sample_msg();
        assert!(filter.matches(&msg));

        msg.author.id = "user-99".to_string();
        assert!(!filter.matches(&msg));
    }

    #[test]
    fn allowed_authors_gate_role_mentions_and_dms_too() {
        // The author gate runs before mention matching, so a role mention or a
        // DM from a non-allowlisted human is rejected like a direct mention.
        let mut filter = sample_filter();
        filter.allow_dm = true;

        let mut role = sample_msg();
        role.mentions.clear();
        role.mention_roles = vec!["role-9".to_string()];
        assert!(filter.matches(&role));
        role.author.id = "user-99".to_string();
        assert!(!filter.matches(&role));

        let mut dm = sample_msg();
        dm.guild_id = None;
        dm.mentions.clear();
        assert!(filter.matches(&dm));
        dm.author.id = "user-99".to_string();
        assert!(!filter.matches(&dm));
    }

    #[test]
    fn code_block_literal_without_structured_mention_is_rejected() {
        let filter = sample_filter();
        let mut msg = sample_msg();
        msg.content = "```<@bot-123>```".to_string();
        msg.mentions.clear();
        assert!(!filter.matches(&msg));
    }

    #[test]
    fn trusted_sender_gate_discards_unlisted_humans() {
        let mut filter = sample_filter();
        filter.allow_all_authors = true;
        filter.allowed_authors.clear();
        filter.trusted_senders = vec!["user-42".to_string()];

        // The trusted sender still matches.
        assert!(filter.matches(&sample_msg()));
        assert!(!filter.discarded_by_trust_gate(&sample_msg()));

        // Any other human is discarded by the trust gate, even though
        // --allow-all-authors would otherwise let them through.
        let mut msg = sample_msg();
        msg.author.id = "user-99".to_string();
        assert!(!filter.matches(&msg));
        assert!(filter.discarded_by_trust_gate(&msg));
    }

    #[test]
    fn trusted_sender_gate_disabled_when_list_empty() {
        let mut filter = sample_filter();
        filter.allow_all_authors = true;
        filter.allowed_authors.clear();
        let mut msg = sample_msg();
        msg.author.id = "user-99".to_string();
        assert!(filter.trusted_senders.is_empty());
        assert!(filter.matches(&msg));
        assert!(!filter.discarded_by_trust_gate(&msg));
    }

    #[test]
    fn trusted_senders_alone_satisfy_startup_validation() {
        let mut filter = sample_filter();
        filter.allowed_authors.clear();
        filter.trusted_senders = vec!["user-42".to_string()];
        assert!(filter.validate().is_ok());
        assert!(filter.matches(&sample_msg()));
    }

    #[test]
    fn fail_closed_when_no_allowed_author_unless_allow_all_authors() {
        let mut filter = sample_filter();
        filter.allowed_authors.clear();
        assert!(filter.validate().is_err());
        assert!(!filter.matches(&sample_msg()));

        filter.allow_all_authors = true;
        assert!(filter.validate().is_ok());
        assert!(filter.matches(&sample_msg()));
    }

    #[test]
    fn reaction_filter_accepts_trusted_sender_and_rejects_untrusted() {
        let mut filter = sample_filter();
        filter.trusted_senders = vec!["owner-1".to_string()];

        let trusted = DiscordReactionAdd {
            user_id: "owner-1".to_string(),
            channel_id: "chan-1".to_string(),
            message_id: "msg-99".to_string(),
            guild_id: Some("guild-1".to_string()),
            member: Some(DiscordReactionMember {
                user: Some(DiscordUser {
                    id: "owner-1".to_string(),
                    username: Some("owner".to_string()),
                    bot: false,
                }),
            }),
            emoji: DiscordEmoji {
                id: None,
                name: Some("✅".to_string()),
            },
        };
        assert!(filter.matches_reaction(&trusted));

        let untrusted = DiscordReactionAdd {
            user_id: "stranger-2".to_string(),
            ..trusted.clone()
        };
        assert!(!filter.matches_reaction(&untrusted));

        let wrong_channel = DiscordReactionAdd {
            channel_id: "chan-other".to_string(),
            ..trusted
        };
        assert!(!filter.matches_reaction(&wrong_channel));
    }

    #[test]
    fn reaction_filter_covers_dm_trusted_bots_self_ignore_and_empty_fail_closed() {
        // 1. DM reaction (guild_id: None, member: None) for trusted_senders and trusted_bots
        let mut filter = sample_filter();
        filter.allow_dm = true;
        filter.trusted_senders = vec!["owner-1".to_string()];
        filter.trusted_bots = vec!["bot-trusted".to_string()];

        let dm_human = DiscordReactionAdd {
            user_id: "owner-1".to_string(),
            channel_id: "dm-1".to_string(),
            message_id: "msg-1".to_string(),
            guild_id: None,
            member: None,
            emoji: DiscordEmoji {
                id: None,
                name: Some("👍".to_string()),
            },
        };
        assert!(filter.matches_reaction(&dm_human));

        let dm_trusted_bot = DiscordReactionAdd {
            user_id: "bot-trusted".to_string(),
            ..dm_human.clone()
        };
        assert!(
            filter.matches_reaction(&dm_trusted_bot),
            "trusted_bots DM reaction with member: None must not be dropped"
        );

        let dm_untrusted = DiscordReactionAdd {
            user_id: "stranger".to_string(),
            ..dm_human.clone()
        };
        assert!(!filter.matches_reaction(&dm_untrusted));

        filter.allow_dm = false;
        assert!(!filter.matches_reaction(&dm_human));
        assert!(!filter.matches_reaction(&dm_trusted_bot));

        // 2. Self-ignore (user_id == bot_id) even if listed in trusted_senders/trusted_bots
        filter.trusted_senders.push("bot-123".to_string());
        filter.trusted_bots.push("bot-123".to_string());
        let self_reaction = DiscordReactionAdd {
            user_id: "bot-123".to_string(),
            guild_id: Some("guild-1".to_string()),
            channel_id: "chan-1".to_string(),
            ..dm_human.clone()
        };
        assert!(!filter.matches_reaction(&self_reaction));

        // 3. Guild trusted_bots vs untrusted bot
        let guild_trusted_bot = DiscordReactionAdd {
            user_id: "bot-trusted".to_string(),
            guild_id: Some("guild-1".to_string()),
            channel_id: "chan-1".to_string(),
            member: Some(DiscordReactionMember {
                user: Some(DiscordUser {
                    id: "bot-trusted".to_string(),
                    username: Some("helper".to_string()),
                    bot: true,
                }),
            }),
            ..dm_human.clone()
        };
        assert!(filter.matches_reaction(&guild_trusted_bot));

        let guild_untrusted_bot = DiscordReactionAdd {
            user_id: "bot-other".to_string(),
            ..guild_trusted_bot
        };
        assert!(!filter.matches_reaction(&guild_untrusted_bot));

        // 4. Empty trusted_senders and trusted_bots fail closed
        filter.trusted_senders.clear();
        filter.trusted_bots.clear();
        let guild_human = DiscordReactionAdd {
            user_id: "owner-1".to_string(),
            guild_id: Some("guild-1".to_string()),
            channel_id: "chan-1".to_string(),
            ..dm_human
        };
        assert!(!filter.matches_reaction(&guild_human));
    }
}
