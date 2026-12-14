use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct MentionFilter {
    pub bot_id: String,
    pub guild_id: Option<String>,
    pub channel_id: Option<String>,
    pub role_id: Option<String>,
    pub allow_dm: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiscordUser {
    pub id: String,
    #[serde(default)]
    pub username: Option<String>,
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
    pub fn matches(&self, msg: &DiscordMessage) -> bool {
        // Never trigger on messages sent by the bot itself.
        if msg.author.id == self.bot_id {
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

                let bot_mentioned = msg.mentions.iter().any(|u| u.id == self.bot_id)
                    || msg.content.contains(&format!("<@{}>", self.bot_id))
                    || msg.content.contains(&format!("<@!{}>", self.bot_id));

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
            },
            content: "hello <@bot-123>".to_string(),
            timestamp: "2026-12-14T00:00:00Z".to_string(),
            mentions: vec![DiscordUser {
                id: "bot-123".to_string(),
                username: Some("muse".to_string()),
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
}
