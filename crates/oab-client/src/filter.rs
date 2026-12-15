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
        {
            bail!(
                "fail-closed: at least one --allowed-author (or --trusted-bot) is required unless --allow-all-authors is explicitly set"
            );
        }
        Ok(())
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
        {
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
    fn fail_closed_when_no_allowed_author_unless_allow_all_authors() {
        let mut filter = sample_filter();
        filter.allowed_authors.clear();
        assert!(filter.validate().is_err());
        assert!(!filter.matches(&sample_msg()));

        filter.allow_all_authors = true;
        assert!(filter.validate().is_ok());
        assert!(filter.matches(&sample_msg()));
    }
}
