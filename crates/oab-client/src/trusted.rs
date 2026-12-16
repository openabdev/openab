//! Trusted-sender list (openab #1663).
//!
//! `trusted_sender_uids` names the human Discord users whose mentions the
//! agent is allowed to *act on*: the daemon discards every other human's
//! mention before it reaches the inbox, and the `reply` command refuses to
//! answer an event whose stored author is not on the list. Mentions from
//! anyone else are discarded, not drafted — there is no approval queue.
//!
//! The list is deployment configuration, never a per-call choice: it is
//! read from `<state_dir>/trusted_senders.json` (a JSON array of user-ID
//! strings). The daemon additionally accepts `--trusted-sender` flags,
//! which are unioned with the file. The `reply` command reads the file
//! only, so the list in force at send time is the one the operator wrote
//! to disk — the caller cannot widen it by passing a flag.
//!
//! An absent file or an empty list means the trusted-sender gate is
//! disabled (previous behavior), EXCEPT for the reply path, which fails
//! closed: with no trusted senders configured, `reply` sends nothing.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::inbox::InboxEvent;

pub const TRUSTED_SENDERS_FILE: &str = "trusted_senders.json";

pub fn trusted_senders_path(state_dir: &Path) -> PathBuf {
    state_dir.join(TRUSTED_SENDERS_FILE)
}

/// Load the trusted-sender list: the state-dir file unioned with any
/// operator-supplied extras (daemon CLI flags). A missing file is an empty
/// list, not an error; a malformed file fails closed at startup rather
/// than silently disabling the gate.
pub fn load_trusted_senders(state_dir: &Path, extra: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    let path = trusted_senders_path(state_dir);
    if path.exists() {
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        for id in parse_trusted(&raw, &path)? {
            push_unique(&mut out, id);
        }
    }
    for id in extra {
        push_unique(&mut out, id.clone());
    }
    Ok(out)
}

fn parse_trusted(raw: &str, path: &Path) -> Result<Vec<String>> {
    serde_json::from_str(raw)
        .with_context(|| format!("{} is not a JSON array of user-ID strings", path.display()))
}

/// Load the trusted list for the **send path** (`reply`). The file is the
/// trust anchor for a send decision, so it is read with the secret-file
/// discipline the crate applies to token files — owner must match the
/// effective uid, mode must be 0600/0400, symlinks and FIFOs are refused
/// (see `token::read_secret_file`). The daemon's own load stays lenient
/// (it unions operator CLI flags and only *filters* with the list); the
/// send path is where a widened list would do damage, so it is strict.
pub fn load_trusted_senders_strict(state_dir: &Path) -> Result<Vec<String>> {
    let path = trusted_senders_path(state_dir);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = crate::token::read_secret_file(&path, "trusted senders file")?;
    let mut out: Vec<String> = Vec::new();
    for id in parse_trusted(&raw, &path)? {
        push_unique(&mut out, id);
    }
    Ok(out)
}

fn push_unique(list: &mut Vec<String>, id: String) {
    let id = id.trim().to_string();
    if !id.is_empty() && !list.iter().any(|x| x == &id) {
        list.push(id);
    }
}

/// Is `author_id` on the trusted list? An empty list trusts nobody when
/// the caller is enforcing the gate (the daemon checks `is_empty` itself
/// to decide whether the gate is active; the reply path always enforces).
pub fn is_trusted_sender(trusted: &[String], author_id: &str) -> bool {
    trusted.iter().any(|id| id == author_id)
}

/// Reply gate: the author binding comes from the daemon-written inbox
/// record, never from caller input. Fail-closed on an empty list.
pub fn reply_allowed(event: &InboxEvent, trusted: &[String]) -> bool {
    !trusted.is_empty() && is_trusted_sender(trusted, &event.author_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp_state(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oab-client-trusted-test-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn event(author: &str) -> InboxEvent {
        InboxEvent {
            offset: 1,
            timestamp: "2026-12-15T00:00:00Z".to_string(),
            kind: None,
            guild_id: Some("g1".to_string()),
            channel_id: "c1".to_string(),
            author_id: author.to_string(),
            author_username: Some("someone".to_string()),
            message_id: "m1".to_string(),
            content: "hi".to_string(),
            reconciled: false,
            emoji_name: None,
            emoji_id: None,
        }
    }

    #[test]
    fn missing_file_is_empty_list() {
        let dir = tmp_state("missing");
        assert!(load_trusted_senders(&dir, &[]).unwrap().is_empty());
    }

    #[test]
    fn file_and_extras_are_unioned_and_deduped() {
        let dir = tmp_state("union");
        fs::write(trusted_senders_path(&dir), "[\"111\", \"222\", \"111\"]").unwrap();
        let list = load_trusted_senders(&dir, &["222".to_string(), "333".to_string()]).unwrap();
        assert_eq!(list, vec!["111", "222", "333"]);
    }

    #[test]
    fn malformed_file_fails_closed() {
        let dir = tmp_state("bad");
        fs::write(trusted_senders_path(&dir), "{\"not\": \"an array\"}").unwrap();
        assert!(load_trusted_senders(&dir, &[]).is_err());
    }

    #[test]
    fn reply_gate_binds_to_stored_author() {
        let trusted = vec!["845835116920307722".to_string()];
        assert!(reply_allowed(&event("845835116920307722"), &trusted));
        assert!(!reply_allowed(&event("999"), &trusted));
        // Empty list: nobody may be replied to (fail-closed).
        assert!(!reply_allowed(&event("845835116920307722"), &[]));
    }
}
