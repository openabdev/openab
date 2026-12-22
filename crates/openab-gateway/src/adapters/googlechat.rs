use crate::media::format_bytes;
use crate::schema::*;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{Mutex, RwLock};
use tracing::{error, info, warn};

pub const GOOGLE_CHAT_API_BASE: &str = "https://chat.googleapis.com/v1";
const GOOGLE_CHAT_MESSAGE_LIMIT: usize = 4096;

const IMAGE_MAX_DIMENSION_PX: u32 = 1200;
const IMAGE_JPEG_QUALITY: u8 = 75;
const IMAGE_MAX_DOWNLOAD: u64 = 10 * 1024 * 1024; // 10 MB
const FILE_MAX_DOWNLOAD: u64 = 512 * 1024; // 512 KB
const AUDIO_MAX_DOWNLOAD: u64 = 25 * 1024 * 1024; // 25 MB
/// Per-request timeout for Google Chat Media API downloads. Prevents a hung
/// connection from blocking the spawned download task indefinitely.
const MEDIA_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Bound every token-mint request (SA-key exchange, metadata, IAM Credentials)
/// so a hung connection cannot stall senders queued behind the token cache's
/// write lock (the refresh runs while holding it) or prevent the ADC → static
/// token degradation path from engaging.
const TOKEN_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Bound each Google Chat API mutation independently. The enclosing delivery
/// deadline below is stricter than core's 35-second acknowledgement window and
/// covers serialization queue wait, token resolution, and every sequential chunk.
const CHAT_API_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// End-to-end budget for one outbound Google Chat reply. Core waits 35 seconds
/// for an acknowledged gateway reply; finishing within 30 seconds leaves room
/// for response serialization and WebSocket/broadcast scheduling.
const GOOGLE_CHAT_DELIVERY_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(30);
/// Cap on text file attachments per message (matches Discord/Slack).
const TEXT_FILE_COUNT_CAP: usize = 5;
/// Cap on aggregate text file bytes per message (matches Discord/Slack 1 MB).
const TEXT_TOTAL_CAP: u64 = 1024 * 1024;

// --- Google Chat types ---
//
// Google Chat delivers webhooks in two shapes depending on the App's
// Connection settings in the Cloud Console:
//   - HTTP endpoint URL mode: top-level fields (message, user, space, ...)
//   - Pub/Sub mode:           wrapped under `chat.messagePayload`
// Both are supported via the optional fields below; the handler prefers
// the wrapped form and falls back to top-level when `chat` is absent.

#[derive(Debug, Deserialize)]
pub struct GoogleChatEnvelope {
    pub chat: Option<ChatPayload>,
    // HTTP endpoint URL top-level fields (used when `chat` is None)
    pub message: Option<GoogleChatMessage>,
    pub user: Option<GoogleChatUser>,
    pub space: Option<GoogleChatSpace>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatPayload {
    pub user: Option<GoogleChatUser>,
    pub message_payload: Option<MessagePayload>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagePayload {
    pub message: Option<GoogleChatMessage>,
    pub space: Option<GoogleChatSpace>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleChatMessage {
    pub name: String,
    pub text: Option<String>,
    pub argument_text: Option<String>,
    pub sender: Option<GoogleChatUser>,
    pub thread: Option<GoogleChatThread>,
    pub space: Option<GoogleChatSpace>,
    #[serde(default)]
    pub attachment: Vec<GoogleChatAttachment>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleChatAttachment {
    #[allow(dead_code)]
    pub name: Option<String>,
    pub content_name: Option<String>,
    pub content_type: Option<String>,
    pub source: Option<String>,
    pub attachment_data_ref: Option<AttachmentDataRef>,
    #[allow(dead_code)]
    pub drive_data_ref: Option<DriveDataRef>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentDataRef {
    pub resource_name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct DriveDataRef {
    pub drive_file_id: Option<String>,
}

/// Reference to media that needs async download after webhook parse.
#[derive(Debug, Clone)]
pub enum GoogleChatMediaRef {
    Image {
        resource_name: String,
        content_name: String,
    },
    File {
        resource_name: String,
        content_name: String,
    },
    Audio {
        resource_name: String,
        content_name: String,
        content_type: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleChatUser {
    pub name: String,
    pub display_name: String,
    #[serde(rename = "type")]
    pub user_type: String,
}

#[derive(Debug, Deserialize)]
pub struct GoogleChatThread {
    pub name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleChatSpace {
    pub name: String,
    #[serde(rename = "type")]
    pub space_type: Option<String>,
    // Parsed by serde, not consumed in current code paths.
    #[allow(dead_code)]
    pub space_type_renamed: Option<String>,
}

// --- Webhook JWT verification ---

const GOOGLE_CHAT_ISSUER: &str = "https://accounts.google.com";
const GOOGLE_CHAT_JWKS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
const GOOGLE_CHAT_SIGNER_EMAIL: &str = "chat@system.gserviceaccount.com";
const JWKS_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(3600);

/// Verify the JWT's `email` claim belongs to Google Chat.
/// HTTP endpoint URL webhooks are signed by `chat@system.gserviceaccount.com`.
/// Without this check, any Google-issued ID token would be accepted.
fn verify_email_claim(claims: &serde_json::Value) -> Result<(), String> {
    let email = claims
        .get("email")
        .and_then(|v| v.as_str())
        .ok_or("missing email claim")?;
    if email != GOOGLE_CHAT_SIGNER_EMAIL {
        return Err(format!(
            "email claim mismatch: expected {GOOGLE_CHAT_SIGNER_EMAIL}, got {email}"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
struct JwkKey {
    kid: Option<String>,
    n: String,
    e: String,
    kty: String,
}

#[derive(Debug, Deserialize)]
struct JwksResponse {
    keys: Vec<JwkKey>,
}

pub struct GoogleChatJwtVerifier {
    audience: String,
    client: reqwest::Client,
    jwks_cache: RwLock<Option<(Vec<JwkKey>, Instant)>>,
}

impl GoogleChatJwtVerifier {
    pub fn new(audience: String) -> Self {
        Self {
            audience,
            client: reqwest::Client::new(),
            jwks_cache: RwLock::new(None),
        }
    }

    async fn get_jwks(&self) -> Result<Vec<JwkKey>, String> {
        {
            let cache = self.jwks_cache.read().await;
            if let Some((ref keys, fetched_at)) = *cache {
                if fetched_at.elapsed() < JWKS_CACHE_TTL {
                    return Ok(keys.clone());
                }
            }
        }
        let jwks: JwksResponse = self
            .client
            .get(GOOGLE_CHAT_JWKS_URL)
            .send()
            .await
            .map_err(|e| format!("JWKS fetch error: {e}"))?
            .json()
            .await
            .map_err(|e| format!("JWKS parse error: {e}"))?;

        let keys = jwks.keys;
        *self.jwks_cache.write().await = Some((keys.clone(), Instant::now()));
        Ok(keys)
    }

    pub async fn verify(&self, auth_header: &str) -> Result<(), String> {
        let token = auth_header
            .strip_prefix("Bearer ")
            .ok_or("missing Bearer prefix")?;

        let header =
            jsonwebtoken::decode_header(token).map_err(|e| format!("invalid JWT header: {e}"))?;
        let kid = header.kid.ok_or("no kid in JWT header")?;

        let keys = self.get_jwks().await?;
        let key = match keys.iter().find(|k| k.kid.as_deref() == Some(&kid)) {
            Some(k) => k.clone(),
            None => {
                // Key rotation: invalidate cache and retry
                *self.jwks_cache.write().await = None;
                let refreshed = self.get_jwks().await?;
                refreshed
                    .into_iter()
                    .find(|k| k.kid.as_deref() == Some(&kid))
                    .ok_or_else(|| format!("no matching JWK for kid={kid}"))?
            }
        };

        if key.kty != "RSA" {
            return Err(format!("unsupported key type: {}", key.kty));
        }

        let decoding_key = DecodingKey::from_rsa_components(&key.n, &key.e)
            .map_err(|e| format!("RSA key decode error: {e}"))?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[&self.audience]);
        validation.set_issuer(&[GOOGLE_CHAT_ISSUER]);
        validation.validate_exp = true;
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);

        let token_data = decode::<serde_json::Value>(token, &decoding_key, &validation)
            .map_err(|e| format!("JWT validation failed: {e}"))?;

        verify_email_claim(&token_data.claims)?;

        Ok(())
    }
}

/// Accept an external token value only when it contains non-whitespace bytes.
/// All three OAuth boundaries (SA-key exchange, metadata base token, IAM
/// Credentials mint) share this validator so their failure semantics cannot
/// drift independently.
fn non_empty_token(value: &str) -> Option<&str> {
    (!value.trim().is_empty()).then_some(value)
}

/// Normalize and validate the dedicated ADC target identity before it can be
/// interpolated into an IAM Credentials resource path. Only user-managed
/// service-account emails are accepted: this intentionally rejects numeric
/// unique IDs (which could alias the runtime SA and bypass the equality guard),
/// trailing-dot aliases, and URL/path metacharacters.
fn normalize_adc_target_service_account(value: Option<String>) -> Result<Option<String>, String> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let email = raw.trim().to_ascii_lowercase();
    if email.is_empty() {
        return Ok(None);
    }

    const SUFFIX: &str = ".iam.gserviceaccount.com";
    let (account, domain) = email.split_once('@').ok_or_else(|| {
        "adc_target_service_account must be a service-account email, not an ID".to_string()
    })?;
    let project = domain.strip_suffix(SUFFIX).ok_or_else(|| {
        format!("adc_target_service_account must end with {SUFFIX}")
    })?;
    let valid_label = |label: &str| {
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && label
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && label
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
    };
    if !valid_label(account) || !valid_label(project) {
        return Err(
            "adc_target_service_account must use account@project.iam.gserviceaccount.com with only lowercase letters, digits, and interior hyphens"
                .into(),
        );
    }

    Ok(Some(email))
}

/// Google Chat edit targets must be full `spaces/{space}/messages/{message}`
/// resource names. Reject synthetic ids and incomplete `spaces/` prefixes
/// before token resolution or network I/O.
fn is_google_chat_message_name(name: &str) -> bool {
    let safe_segment = |segment: &str| {
        !segment.is_empty()
            && !segment
                .bytes()
                .any(|b| matches!(b, b'?' | b'#' | b'&' | b'=' | b'%'))
    };
    let mut parts = name.split('/');
    matches!(
        (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ),
        (Some("spaces"), Some(space), Some("messages"), Some(message), None)
            if safe_segment(space) && safe_segment(message)
    )
}

// --- Adapter (encapsulates all Google Chat state) ---

pub struct GoogleChatAdapter {
    pub token_cache: Option<GoogleChatTokenCache>,
    pub(crate) metadata_source: Option<MetadataTokenSource>,
    pub(crate) access_token: Option<String>,
    pub jwt_verifier: Option<GoogleChatJwtVerifier>,
    /// Conservatively serializes normal sends across the adapter. Google Chat's
    /// quota is per-space; every caller starts its deadline before waiting on
    /// this lock so the current coarse queue cannot outlive core's ack window.
    delivery_lock: Mutex<()>,
    pub client: reqwest::Client,
    pub api_base: String,
}

/// Named construction parts for [`GoogleChatAdapter::from_parts`], so call
/// sites name each field instead of counting five positional arguments.
#[derive(Default)]
pub(crate) struct GoogleChatParts {
    pub sa_key_json: Option<String>,
    pub sa_key_file: Option<String>,
    pub access_token: Option<String>,
    pub audience: Option<String>,
    pub use_adc: bool,
    /// Dedicated Google Chat service account impersonated by the attached
    /// workload identity. It MUST differ from the metadata server's default SA;
    /// Google prohibits access-token self-impersonation.
    pub adc_target_service_account: Option<String>,
}

impl GoogleChatParts {
    /// Read the env-only credential contract once so standalone constructors
    /// cannot drift on ADC parsing or target trimming.
    pub(crate) fn from_env() -> Self {
        Self {
            sa_key_json: std::env::var("GOOGLE_CHAT_SA_KEY_JSON").ok(),
            sa_key_file: std::env::var("GOOGLE_CHAT_SA_KEY_FILE").ok(),
            access_token: std::env::var("GOOGLE_CHAT_ACCESS_TOKEN").ok(),
            audience: std::env::var("GOOGLE_CHAT_AUDIENCE").ok(),
            use_adc: std::env::var("GOOGLE_CHAT_USE_ADC")
                .map(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"))
                .unwrap_or(false),
            adc_target_service_account: std::env::var(
                "GOOGLE_CHAT_ADC_TARGET_SERVICE_ACCOUNT",
            )
            .ok()
            .filter(|s| !s.trim().is_empty()),
        }
    }
}

/// Emit one correlated normal-reply result when core supplied a request id.
/// Missing-adapter paths use the same contract as configured delivery failures,
/// so core never waits for an acknowledgement that cannot arrive.
pub(crate) fn emit_delivery_response(
    event_tx: &tokio::sync::broadcast::Sender<String>,
    request_id: &Option<String>,
    result: Result<String, String>,
) {
    let Some(request_id) = request_id else {
        return;
    };
    let (success, message_id, error) = match result {
        Ok(name) => (true, Some(name), None),
        Err(error) => (false, None, Some(error)),
    };
    let response = crate::schema::GatewayResponse {
        schema: "openab.gateway.response.v1".into(),
        request_id: request_id.clone(),
        success,
        thread_id: None,
        message_id,
        error,
    };
    if let Ok(json) = serde_json::to_string(&response) {
        let _ = event_tx.send(json);
    }
}

impl GoogleChatAdapter {
    /// Build an adapter from resolved parts (#1379): SA key JSON (inline wins
    /// over file path), optional static access token, optional JWT audience,
    /// and keyless ADC via GCE metadata + IAM Credentials for a distinct
    /// `adc_target_service_account`. Auth precedence at send time:
    /// SA key > ADC target > static token.
    /// Shared by env-derived construction and `apply_googlechat_config`.
    pub(crate) fn from_parts(parts: GoogleChatParts) -> Self {
        use tracing::{info, warn};
        let GoogleChatParts {
            sa_key_json,
            sa_key_file,
            access_token,
            audience,
            use_adc,
            adc_target_service_account,
        } = parts;
        let key_configured = sa_key_json.is_some() || sa_key_file.is_some();
        let token_cache = sa_key_json
            .or_else(|| {
                sa_key_file.and_then(|path| {
                    std::fs::read_to_string(&path)
                        .map_err(|e| {
                            warn!("failed to read Google Chat SA key file '{}': {e}", path);
                        })
                        .ok()
                })
            })
            .and_then(|json| {
                GoogleChatTokenCache::new(&json)
                    .map_err(|e| warn!("googlechat SA key error: {e}"))
                    .ok()
            });
        let jwt_verifier = audience.map(|aud| {
            info!("googlechat webhook JWT verification enabled (audience={aud})");
            GoogleChatJwtVerifier::new(aud)
        });
        // Precedence at send time (see `get_token`): SA key > ADC > static token.
        // Validate at the adapter boundary so env-only/config-first construction
        // and every future caller share the same IAM resource-path invariant.
        let adc_target = if use_adc && token_cache.is_none() {
            match normalize_adc_target_service_account(adc_target_service_account) {
                Ok(target) => target,
                Err(e) => {
                    error!("googlechat ADC target is invalid: {e}; ADC is disabled");
                    None
                }
            }
        } else {
            None
        };
        if use_adc && token_cache.is_none() {
            if key_configured {
                // A key WAS configured but failed to load. Don't switch identity
                // silently: name the distinct target identity selected instead.
                match adc_target.as_deref() {
                    Some(target) => warn!(
                        target_service_account = %target,
                        "Google Chat SA key was configured but could not be loaded; \
                         falling back to keyless ADC impersonation of the configured \
                         target — this is NOT the failed key identity"
                    ),
                    None => error!(
                        "Google Chat SA key was configured but could not be loaded, and \
                         use_adc=true has no adc_target_service_account; ADC is disabled"
                    ),
                }
            } else if let Some(target) = adc_target.as_deref() {
                info!(
                    target_service_account = %target,
                    "googlechat keyless ADC enabled (distinct target, chat.bot via IAM Credentials)"
                );
            } else {
                error!(
                    "googlechat use_adc=true has no adc_target_service_account; ADC is disabled"
                );
            }
        }
        let mut adapter = Self::new(token_cache, access_token, jwt_verifier);
        // Install ADC only when it can actually be consulted and a distinct
        // target is configured. A loaded SA key wins outright; use_adc without
        // a target fails closed instead of attempting prohibited self-impersonation.
        if use_adc && adapter.token_cache.is_none() {
            adapter.metadata_source = adc_target.map(MetadataTokenSource::new);
        }
        adapter
    }

    pub fn new(
        token_cache: Option<GoogleChatTokenCache>,
        access_token: Option<String>,
        jwt_verifier: Option<GoogleChatJwtVerifier>,
    ) -> Self {
        // Static credentials enter through config and env construction paths.
        // Reject whitespace-only values here so every caller shares the same
        // outbound bearer boundary without altering valid token bytes.
        let access_token = access_token.filter(|token| non_empty_token(token).is_some());
        Self {
            token_cache,
            metadata_source: None,
            access_token,
            jwt_verifier,
            delivery_lock: Mutex::new(()),
            client: reqwest::Client::new(),
            api_base: GOOGLE_CHAT_API_BASE.into(),
        }
    }

    /// Resolve the outbound bearer token. Precedence: SA key (`token_cache`)
    /// > ADC (`metadata_source`) > static `access_token`.
    ///
    /// Failure behavior is asymmetric by design: an SA-key exchange error
    /// hard-fails (`None` — the operator explicitly configured that identity),
    /// while an ADC mint error can fall through to an explicitly configured
    /// static token. The static token is opaque and may represent a different
    /// principal, so that degradation is logged as a possible identity switch.
    async fn get_token(&self) -> Option<String> {
        if let Some(ref cache) = self.token_cache {
            match cache.get_token(&self.client).await {
                Ok(t) => return Some(t),
                Err(e) => {
                    error!("googlechat token refresh failed: {e}");
                    return None;
                }
            }
        }
        if let Some(ref src) = self.metadata_source {
            match src.get_token().await {
                Ok(t) => return Some(t),
                Err(e) => {
                    // A configured static token is an explicit fallback, but it
                    // is opaque: the adapter cannot prove it represents the same
                    // principal as the ADC target. Name the possible identity
                    // switch rather than claiming equivalence.
                    if self.access_token.is_some() {
                        error!(
                            "googlechat ADC token mint failed ({e}); falling back to \
                             configured static access_token (possible identity switch)"
                        );
                    } else {
                        error!("googlechat ADC token mint failed: {e}");
                    }
                }
            }
        }
        self.access_token
            .as_deref()
            .and_then(non_empty_token)
            .map(str::to_owned)
    }

    async fn edit_message(&self, message_name: &str, text: &str) {
        let Some(token) = self.get_token().await else {
            tracing::warn!("googlechat edit_message: no token available");
            return;
        };

        let formatted = markdown_to_gchat(text);
        let url = format!(
            "{}/{}?updateMask=text",
            self.api_base, message_name
        );
        let body = serde_json::json!({ "text": formatted });

        match self
            .client
            .patch(&url)
            .bearer_auth(&token)
            .json(&body)
            .timeout(CHAT_API_REQUEST_TIMEOUT)
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => {
                tracing::trace!(message_name = %message_name, "googlechat message edited");
            }
            Ok(r) => {
                let status = r.status();
                let body = r.text().await.unwrap_or_default();
                error!(status = %status, body = %body, "googlechat edit_message failed");
            }
            Err(e) => {
                error!(err = %e, "googlechat edit_message request failed");
            }
        }
    }

    /// Deliver one normal Google Chat reply and return the created message
    /// resource name. The absolute deadline starts before waiting for the
    /// serialization lock, so queueing + token resolution + every chunk all fit
    /// inside core's acknowledgement window.
    pub async fn deliver_message(&self, reply: &GatewayReply) -> Result<String, String> {
        self.deliver_message_before(
            reply,
            tokio::time::Instant::now() + GOOGLE_CHAT_DELIVERY_DEADLINE,
        )
        .await
    }

    async fn deliver_message_before(
        &self,
        reply: &GatewayReply,
        deadline: tokio::time::Instant,
    ) -> Result<String, String> {
        let _delivery_guard = tokio::time::timeout_at(deadline, self.delivery_lock.lock())
            .await
            .map_err(|_| {
                format!(
                    "googlechat delivery queue timed out after {}s before sending any chunk",
                    GOOGLE_CHAT_DELIVERY_DEADLINE.as_secs()
                )
            })?;
        self.deliver_message_inner(reply, deadline).await
    }

    async fn deliver_message_inner(
        &self,
        reply: &GatewayReply,
        deadline: tokio::time::Instant,
    ) -> Result<String, String> {
        info!(
            space = %reply.channel.id,
            thread_id = ?reply.channel.thread_id,
            "gateway → googlechat"
        );

        let token = tokio::time::timeout_at(deadline, self.get_token())
            .await
            .map_err(|_| "googlechat token resolution timed out before sending any chunk".to_string())?
            .ok_or_else(|| "no credentials configured".to_string())?;
        let chunks = split_text(&reply.content.text, GOOGLE_CHAT_MESSAGE_LIMIT);
        if chunks.is_empty() {
            return Err("empty message".into());
        }

        let total = chunks.len();
        let mut first_message_name = None;
        for (index, chunk) in chunks.into_iter().enumerate() {
            let result = tokio::time::timeout_at(
                deadline,
                send_message(
                    &self.client,
                    &token,
                    &reply.channel.id,
                    reply.channel.thread_id.as_deref(),
                    chunk,
                    &self.api_base,
                ),
            )
            .await
            .map_err(|_| {
                format!(
                    "chunk {}/{} timed out after {} successful chunk(s)",
                    index + 1,
                    total,
                    index
                )
            })?;
            match result {
                Ok(name) => {
                    if first_message_name.is_none() {
                        first_message_name = Some(name);
                    }
                }
                Err(e) => {
                    return Err(format!(
                        "chunk {}/{} failed after {} successful chunk(s): {e}",
                        index + 1,
                        total,
                        index
                    ));
                }
            }
        }

        first_message_name.ok_or_else(|| "googlechat delivery produced no message".into())
    }

    pub async fn handle_reply(
        &self,
        reply: &GatewayReply,
        event_tx: &tokio::sync::broadcast::Sender<String>,
    ) {
        // Command routing
        match reply.command.as_deref() {
            // Google Chat does not support these gateway commands. Return before
            // token resolution or send-path logging/network I/O; in particular,
            // `delete_message` must not fall through as an empty send.
            Some("add_reaction")
            | Some("remove_reaction")
            | Some("create_topic")
            | Some("delete_message") => return,
            Some("edit_message") => {
                // Google Chat is send-once (see core's `NON_STREAMING_PLATFORMS`):
                // the unified adapter's synthetic `unified_<hex>` id is not a
                // valid `spaces/*/messages/*` resource name, and `patch` rejects
                // it with 400 INVALID_ARGUMENT before any edit applies. Refuse
                // non-resource-name ids here instead of sending a doomed request,
                // so a future caller cannot silently reintroduce that failure.
                if !is_google_chat_message_name(&reply.reply_to) {
                    tracing::warn!(
                        reply_to = %reply.reply_to,
                        "googlechat edit_message ignored: not a message resource name \
                         (synthetic ids cannot be patched)"
                    );
                    return;
                }
                self.edit_message(&reply.reply_to, &reply.content.text).await;
                return;
            }
            _ => {}
        }

        let result = self.deliver_message(reply).await;
        if reply.request_id.is_some() {
            emit_delivery_response(event_tx, &reply.request_id, result);
        } else if let Err(e) = result {
            error!(error = %e, "googlechat reply delivery failed without acknowledgement id");
        }
    }
}

// --- Webhook handler ---

pub async fn webhook(
    State(state): State<Arc<crate::AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    info!("googlechat webhook received ({} bytes)", body.len());

    if let Some(ref adapter) = state.google_chat {
        if let Some(ref verifier) = adapter.jwt_verifier {
            let auth_header = match headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
            {
                Some(h) => h,
                None => {
                    warn!("googlechat webhook: missing authorization header");
                    return (axum::http::StatusCode::UNAUTHORIZED, "unauthorized").into_response();
                }
            };
            if let Err(e) = verifier.verify(auth_header).await {
                warn!(error = %e, "googlechat webhook JWT verification failed");
                return (axum::http::StatusCode::UNAUTHORIZED, "unauthorized").into_response();
            }
        }
    }

    let envelope: GoogleChatEnvelope = match serde_json::from_slice(&body) {
        Ok(e) => e,
        Err(e) => {
            let body_str = String::from_utf8_lossy(&body);
            error!(body = %body_str, "googlechat webhook parse error: {e}");
            return (axum::http::StatusCode::BAD_REQUEST, "bad request").into_response();
        }
    };

    // Try the Pub/Sub `chat`-wrapped shape first, then fall back to the
    // HTTP endpoint URL top-level shape.
    let (msg_opt, top_user, top_space) = if let Some(chat) = envelope.chat {
        let user = chat.user;
        let (msg, space) = match chat.message_payload {
            Some(p) => (p.message, p.space),
            None => (None, None),
        };
        (msg, user, space)
    } else {
        (envelope.message, envelope.user, envelope.space)
    };

    let Some(ref msg) = msg_opt else {
        return empty_json_response();
    };

    let text = msg
        .argument_text
        .as_deref()
        .or(msg.text.as_deref())
        .unwrap_or("");

    let media_refs = parse_attachments(&msg.attachment);

    // Drop event only if BOTH text and attachments are empty
    if text.trim().is_empty() && media_refs.is_empty() {
        return empty_json_response();
    }

    let sender = msg.sender.as_ref().or(top_user.as_ref());
    let space = msg.space.as_ref().or(top_space.as_ref());

    let is_bot = sender.map(|s| s.user_type == "BOT").unwrap_or(false);
    if is_bot {
        return empty_json_response();
    }

    let sender_id = sender.map(|s| s.name.clone()).unwrap_or_default();
    let display_name = sender
        .map(|s| s.display_name.clone())
        .unwrap_or_else(|| "Unknown".into());
    let sender_name = sender_id
        .strip_prefix("users/")
        .unwrap_or(&sender_id)
        .to_string();

    let space_name = space.map(|s| s.name.clone()).unwrap_or_default();
    let space_type = space
        .and_then(|s| s.space_type.clone())
        .unwrap_or_else(|| "ROOM".into());

    let thread_id = msg.thread.as_ref().map(|t| t.name.clone());

    let message_id = msg
        .name
        .rsplit('/')
        .next()
        .unwrap_or(&msg.name)
        .to_string();

    // No attachments → emit event synchronously and respond 200
    if media_refs.is_empty() {
        send_googlechat_event(
            &state,
            &space_name,
            space_type,
            thread_id,
            &sender_id,
            &sender_name,
            &display_name,
            text,
            &message_id,
            Vec::new(),
        );
        return empty_json_response();
    }

    // Has attachments — spawn background task so the webhook returns 200 within
    // Google Chat's 30 s deadline regardless of how long downloads take.
    let text = text.to_string();
    let state = state.clone();
    let spawn_space = space_name.clone();
    tokio::spawn(async move {
        use futures_util::FutureExt;
        let result = std::panic::AssertUnwindSafe(async {
        let mut downloaded: Vec<crate::schema::Attachment> = Vec::new();
        let mut text_file_count: usize = 0;
        let mut text_file_bytes: u64 = 0;
        if let Some(ref adapter) = state.google_chat {
            if let Some(token) = adapter.get_token().await {
                for media_ref in &media_refs {
                    let attachment = match media_ref {
                        GoogleChatMediaRef::Image {
                            resource_name,
                            content_name,
                            ..
                        } => {
                            download_googlechat_image(
                                &adapter.client,
                                &token,
                                &adapter.api_base,
                                resource_name,
                                content_name,
                            )
                            .await
                        }
                        GoogleChatMediaRef::File {
                            resource_name,
                            content_name,
                            ..
                        } => {
                            if text_file_count >= TEXT_FILE_COUNT_CAP {
                                warn!(content_name = %content_name, cap = TEXT_FILE_COUNT_CAP, "googlechat text file count cap reached, skipping");
                                continue;
                            }
                            let remaining = TEXT_TOTAL_CAP.saturating_sub(text_file_bytes);
                            let att = download_googlechat_file(
                                &adapter.client,
                                &token,
                                &adapter.api_base,
                                resource_name,
                                content_name,
                                remaining,
                            )
                            .await;
                            if att.status.is_none() {
                                text_file_count += 1;
                                text_file_bytes += att.size;
                            }
                            att
                        }
                        GoogleChatMediaRef::Audio {
                            resource_name,
                            content_name,
                            content_type,
                        } => {
                            download_googlechat_audio(
                                &adapter.client,
                                &token,
                                &adapter.api_base,
                                resource_name,
                                content_name,
                                content_type,
                            )
                            .await
                        }
                    };
                    downloaded.push(attachment);
                }
            } else {
                warn!("googlechat: no token available for attachment download");
            }
        }

        // If text is empty AND every attachment failed to download, drop the event.
        if text.trim().is_empty() && downloaded.is_empty() {
            warn!(
                space = %space_name,
                "googlechat: empty text + all attachments failed, dropping event"
            );
            return;
        }

        send_googlechat_event(
            &state,
            &space_name,
            space_type,
            thread_id,
            &sender_id,
            &sender_name,
            &display_name,
            &text,
            &message_id,
            downloaded,
        );
        }).catch_unwind().await;
        if let Err(e) = result {
            error!(space = %spawn_space, "googlechat attachment download task panicked: {e:?}");
        }
    });

    empty_json_response()
}

#[allow(clippy::too_many_arguments)]
fn send_googlechat_event(
    state: &Arc<crate::AppState>,
    space_name: &str,
    space_type: String,
    thread_id: Option<String>,
    sender_id: &str,
    sender_name: &str,
    display_name: &str,
    text: &str,
    message_id: &str,
    attachments: Vec<crate::schema::Attachment>,
) {
    let mut gw_event = GatewayEvent::new(
        "googlechat",
        ChannelInfo {
            id: space_name.to_string(),
            channel_type: space_type,
            thread_id,
        },
        SenderInfo {
            id: sender_id.to_string(),
            name: sender_name.to_string(),
            display_name: display_name.to_string(),
            is_bot: false,
        },
        text,
        message_id,
        vec![],
    );
    gw_event.content.attachments = attachments;

    let attachment_count = gw_event.content.attachments.len();
    let json = match serde_json::to_string(&gw_event) {
        Ok(j) => j,
        Err(e) => {
            error!(error = %e, "googlechat: failed to serialize GatewayEvent");
            return;
        }
    };
    info!(
        space = %space_name,
        sender = %sender_name,
        attachment_count,
        "googlechat → gateway"
    );
    let _ = state.event_tx.send(json);
}

fn empty_json_response() -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        "{}",
    )
        .into_response()
}

// --- Token cache with JWT auto-refresh ---

pub struct GoogleChatTokenCache {
    token: RwLock<Option<(String, Instant, u64)>>,
    sa_email: String,
    private_key: String,
}

const TOKEN_REFRESH_MARGIN_SECS: u64 = 300;

impl GoogleChatTokenCache {
    pub fn new(sa_key_json: &str) -> Result<Self, String> {
        let key: serde_json::Value =
            serde_json::from_str(sa_key_json).map_err(|e| format!("invalid SA key JSON: {e}"))?;
        let email = key
            .get("client_email")
            .and_then(|v| v.as_str())
            .ok_or("missing client_email in SA key")?
            .to_string();
        let pkey = key
            .get("private_key")
            .and_then(|v| v.as_str())
            .ok_or("missing private_key in SA key")?
            .to_string();
        jsonwebtoken::EncodingKey::from_rsa_pem(pkey.as_bytes())
            .map_err(|e| format!("invalid private_key in SA key: {e}"))?;
        Ok(Self {
            token: RwLock::new(None),
            sa_email: email,
            private_key: pkey,
        })
    }

    pub async fn get_token(&self, client: &reqwest::Client) -> Result<String, String> {
        {
            let guard = self.token.read().await;
            if let Some((ref tok, ref ts, ttl)) = *guard {
                if ts.elapsed().as_secs() < refresh_threshold(ttl) {
                    return Ok(tok.clone());
                }
            }
        }
        let mut guard = self.token.write().await;
        if let Some((ref tok, ref ts, ttl)) = *guard {
            if ts.elapsed().as_secs() < refresh_threshold(ttl) {
                return Ok(tok.clone());
            }
        }
        match self.refresh(client).await {
            Ok((new_token, expire)) => {
                *guard = Some((new_token.clone(), Instant::now(), expire));
                info!("googlechat access token refreshed (expires in {expire}s)");
                Ok(new_token)
            }
            Err(e) => {
                // Serve the still-valid cached token on a transient exchange
                // failure instead of dropping the reply.
                if let Some((ref tok, ref ts, ttl)) = *guard {
                    let elapsed = ts.elapsed().as_secs();
                    if elapsed < ttl {
                        warn!(
                            "googlechat token refresh failed ({e}); serving cached token \
                             still valid for {}s",
                            ttl - elapsed
                        );
                        return Ok(tok.clone());
                    }
                }
                Err(e)
            }
        }
    }

    async fn refresh(&self, client: &reqwest::Client) -> Result<(String, u64), String> {
        let jwt = self.build_jwt().map_err(|e| format!("JWT build error: {e}"))?;
        let resp = client
            .post("https://oauth2.googleapis.com/token")
            .timeout(TOKEN_REQUEST_TIMEOUT)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", &jwt),
            ])
            .send()
            .await
            .map_err(|e| format!("token exchange request failed: {e}"))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("token exchange parse failed: {e}"))?;

        let token = body
            .get("access_token")
            .and_then(|v| v.as_str())
            // Boundary validation: an empty token would be cached as "valid"
            // and fail every send with 401 until the refresh threshold.
            .and_then(non_empty_token)
            .ok_or_else(|| {
                let err = body
                    .get("error_description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown error");
                format!("token exchange returned missing/empty access_token: {err}")
            })?
            .to_string();

        let expires_in = body
            .get("expires_in")
            .and_then(|v| v.as_u64())
            .unwrap_or(3600);

        Ok((token, expires_in))
    }

    fn build_jwt(&self) -> Result<String, String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_secs();

        let claims = serde_json::json!({
            "iss": self.sa_email,
            "scope": "https://www.googleapis.com/auth/chat.bot",
            "aud": "https://oauth2.googleapis.com/token",
            "iat": now,
            "exp": now + 3600,
        });

        let key = jsonwebtoken::EncodingKey::from_rsa_pem(self.private_key.as_bytes())
            .map_err(|e| format!("RSA key parse error: {e}"))?;
        let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        jsonwebtoken::encode(&header, &claims, &key)
            .map_err(|e| format!("JWT encode error: {e}"))
    }
}

// --- Keyless ADC token source (GCE metadata → IAM Credentials) ---

/// Google Chat's `chat.bot` scope for the minted token.
const ADC_CHAT_BOT_SCOPE: &str = "https://www.googleapis.com/auth/chat.bot";
/// Lifetime we request from IAM Credentials for the impersonated token, and
/// the fallback TTL we cache it under. IAM caps impersonated tokens at 3600s.
const ADC_TOKEN_LIFETIME_SECS: u64 = 3600;
/// After a failed refresh while a cached token remains valid, reuse that token
/// for this cooldown instead of making each queued sender repeat all metadata/
/// IAM calls serially under the write lock.
const ADC_REFRESH_RETRY_COOLDOWN_SECS: u64 = 30;

/// Cache TTL (seconds) to use for a minted token, derived from the IAM
/// response's `expireTime`. Falls back to the full lifetime when the field is
/// missing/unparseable, and clamps to `[0, ADC_TOKEN_LIFETIME_SECS]` so an
/// org-policy-shortened token isn't cached past its real expiry (0 forces a
/// fresh mint next call rather than serving a dead token).
fn ttl_from_expire_time(expire_time: &str, now: chrono::DateTime<chrono::Utc>) -> u64 {
    match chrono::DateTime::parse_from_rfc3339(expire_time) {
        Ok(exp) => (exp.with_timezone(&chrono::Utc) - now)
            .num_seconds()
            .clamp(0, ADC_TOKEN_LIFETIME_SECS as i64) as u64,
        Err(_) => ADC_TOKEN_LIFETIME_SECS,
    }
}

/// Age (seconds) at which a cached token must be refreshed: its ttl minus a
/// margin, where the margin is capped at half the ttl. A fixed 300 s margin
/// would make `elapsed < ttl - 300` always false for any `ttl <= 300`, forcing
/// a re-mint on every single send; capping keeps short-lived tokens cacheable.
/// For `ttl = 0` the threshold is 0, so an expired token is never served from
/// the cache.
fn refresh_threshold(ttl: u64) -> u64 {
    ttl.saturating_sub(TOKEN_REFRESH_MARGIN_SECS.min(ttl / 2))
}

/// Mints a `chat.bot`-scoped access token **without** a service-account key
/// file, using two distinct identities. Flow, per refresh:
///   1. read the attached runtime SA's email + base token from GCE metadata
///   2. call IAM Credentials `generateAccessToken` for the separately configured
///      Google Chat target SA and request the `chat.bot` scope
///
/// The runtime SA requires `roles/iam.serviceAccountTokenCreator` on the target
/// SA. The identities MUST differ: Google prohibits using a service account's
/// short-lived access token to generate another access token for itself.
pub struct MetadataTokenSource {
    token: RwLock<Option<(String, Instant, u64)>>,
    refresh_retry_after: RwLock<Option<Instant>>,
    target_service_account: String,
    // Private: only `new` (prod, fixed trusted hosts) or the in-module
    // `with_bases` (tests, mock server) may set these. Unexported ⇒ no in-process
    // caller can retarget the metadata bearer to an arbitrary host.
    metadata_base: String,
    iam_credentials_base: String,
    // Metadata is plaintext/link-local: never redirect it or allow a proxy hop.
    metadata_client: reqwest::Client,
    // IAM is a public HTTPS API and must retain the deployment's configured
    // egress proxy while still refusing bearer-carrying redirects.
    iam_client: reqwest::Client,
}

impl MetadataTokenSource {
    /// Production constructor for a target already normalized and validated by
    /// [`normalize_adc_target_service_account`]. Kept private so callers cannot
    /// bypass that invariant.
    fn new(target_service_account: String) -> Self {
        Self::with_bases(
            target_service_account,
            "http://metadata.google.internal".into(),
            "https://iamcredentials.googleapis.com".into(),
        )
    }

    /// Construct with explicit endpoint bases. Prod always goes through `new`
    /// with HTTPS IAM; tests point these at a mock server.
    fn with_bases(
        target_service_account: String,
        metadata_base: String,
        iam_credentials_base: String,
    ) -> Self {
        let metadata_client = Self::build_metadata_client(reqwest::Client::builder());
        let iam_client = Self::build_iam_client(reqwest::Client::builder());
        Self::with_bases_and_clients(
            target_service_account,
            metadata_base,
            iam_credentials_base,
            metadata_client,
            iam_client,
        )
    }

    fn build_metadata_client(builder: reqwest::ClientBuilder) -> reqwest::Client {
        builder
            // The metadata bearer must never follow a redirect onto a third
            // host, nor traverse a proxy (the plaintext metadata token would
            // then transit an operator/attacker-controlled hop). Fail loud
            // rather than silently falling back to an unsafe default client.
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .expect("no-redirect, no-proxy metadata client must build")
    }

    fn build_iam_client(builder: reqwest::ClientBuilder) -> reqwest::Client {
        builder
            // IAM is HTTPS egress, so preserve HTTP(S)_PROXY/system proxy
            // routing while preventing a bearer-carrying redirect.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("no-redirect IAM client must build")
    }

    fn with_bases_and_clients(
        target_service_account: String,
        metadata_base: String,
        iam_credentials_base: String,
        metadata_client: reqwest::Client,
        iam_client: reqwest::Client,
    ) -> Self {
        Self {
            token: RwLock::new(None),
            refresh_retry_after: RwLock::new(None),
            target_service_account,
            metadata_base,
            iam_credentials_base,
            metadata_client,
            iam_client,
        }
    }

    /// Cached-or-refresh, mirroring [`GoogleChatTokenCache::get_token`]:
    /// double-checked locking around the RwLock so only one refresh runs.
    pub async fn get_token(&self) -> Result<String, String> {
        {
            let guard = self.token.read().await;
            if let Some((ref tok, ref ts, ttl)) = *guard {
                if ts.elapsed().as_secs() < refresh_threshold(ttl) {
                    return Ok(tok.clone());
                }
            }
        }
        let mut guard = self.token.write().await;
        if let Some((ref tok, ref ts, ttl)) = *guard {
            let elapsed = ts.elapsed().as_secs();
            if elapsed < refresh_threshold(ttl) {
                return Ok(tok.clone());
            }
            // A previous refresh failed but this token is still valid. While
            // the cooldown is active, queued/subsequent callers reuse it
            // immediately instead of repeating up to three HTTP timeouts.
            if elapsed < ttl
                && self
                    .refresh_retry_after
                    .read()
                    .await
                    .is_some_and(|deadline| deadline > Instant::now())
            {
                return Ok(tok.clone());
            }
        }
        match self.refresh().await {
            Ok(minted) => {
                *self.refresh_retry_after.write().await = None;
                let MintedToken {
                    token,
                    ttl,
                    runtime_service_account,
                    target_service_account,
                } = minted;
                if ttl == 0 {
                    // Freshly minted but already at/after its expireTime — almost
                    // always local clock skew (Google validates against its own
                    // clock, so the token may still work). Serve it once, but do
                    // not cache a dead token: the next call re-mints.
                    warn!(
                        runtime_service_account = %runtime_service_account,
                        target_service_account = %target_service_account,
                        "googlechat ADC minted a token with ttl=0 (clock skew?); \
                         serving once without caching"
                    );
                    return Ok(token);
                }
                *guard = Some((token.clone(), Instant::now(), ttl));
                info!(
                    runtime_service_account = %runtime_service_account,
                    target_service_account = %target_service_account,
                    "googlechat ADC token minted (distinct target, chat.bot, ttl {ttl}s)"
                );
                Ok(token)
            }
            Err(e) => {
                // During a transient metadata/IAM failure, serve the cached
                // token while it is still valid rather than dropping the reply.
                if let Some((ref tok, ref ts, ttl)) = *guard {
                    let elapsed = ts.elapsed().as_secs();
                    if elapsed < ttl {
                        *self.refresh_retry_after.write().await = Some(
                            Instant::now()
                                + std::time::Duration::from_secs(
                                    ADC_REFRESH_RETRY_COOLDOWN_SECS,
                                ),
                        );
                        warn!(
                            "googlechat ADC refresh failed ({e}); serving cached token \
                             still valid for {}s; retry suppressed for {}s",
                            ttl - elapsed,
                            ADC_REFRESH_RETRY_COOLDOWN_SECS
                        );
                        return Ok(tok.clone());
                    }
                }
                Err(e)
            }
        }
    }

    async fn refresh(&self) -> Result<MintedToken, String> {
        // Metadata and IAM have different proxy requirements. Both clients
        // reject redirects, but only the plaintext metadata path disables proxying.
        let metadata_client = &self.metadata_client;
        // 1. Default SA email from the GCE metadata server.
        let email = metadata_client
            .get(format!(
                "{}/computeMetadata/v1/instance/service-accounts/default/email",
                self.metadata_base
            ))
            .header("Metadata-Flavor", "Google")
            .timeout(TOKEN_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("metadata email request failed: {e}"))?
            .error_for_status()
            .map_err(|e| format!("metadata email status: {e}"))?
            .text()
            .await
            .map_err(|e| format!("metadata email read failed: {e}"))?;
        let runtime_service_account = email.trim();
        if runtime_service_account.is_empty() {
            return Err("metadata returned empty runtime SA email".into());
        }
        if runtime_service_account.eq_ignore_ascii_case(&self.target_service_account) {
            return Err(format!(
                "ADC target service account must differ from runtime service account \
                 (self-impersonation is prohibited): {runtime_service_account}"
            ));
        }

        // 2. Base access token for the default SA from the metadata server.
        let base: serde_json::Value = metadata_client
            .get(format!(
                "{}/computeMetadata/v1/instance/service-accounts/default/token",
                self.metadata_base
            ))
            .header("Metadata-Flavor", "Google")
            .timeout(TOKEN_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("metadata token request failed: {e}"))?
            .error_for_status()
            .map_err(|e| format!("metadata token status: {e}"))?
            .json()
            .await
            .map_err(|e| format!("metadata token parse failed: {e}"))?;
        let base_token = base
            .get("access_token")
            .and_then(|v| v.as_str())
            .and_then(non_empty_token)
            .ok_or("metadata token response missing or empty access_token")?;

        // 3. Exchange the runtime SA's base token for a chat.bot-scoped token
        //    for the distinct configured Chat-app service account.
        let url = format!(
            "{}/v1/projects/-/serviceAccounts/{}:generateAccessToken",
            self.iam_credentials_base, self.target_service_account
        );
        let resp = self
            .iam_client
            .post(&url)
            .bearer_auth(base_token)
            .json(&serde_json::json!({
                "scope": [ADC_CHAT_BOT_SCOPE],
                "lifetime": format!("{ADC_TOKEN_LIFETIME_SECS}s"),
            }))
            .timeout(TOKEN_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("generateAccessToken request failed: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            // Classify the common GCP causes so on-call can act on the log
            // line directly instead of decoding GCP error prose (mirrors the
            // operator guidance in docs/google-chat.md Option C).
            let body: String = resp
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(400)
                .collect();
            let reason = classify_generate_access_token_error(status.as_u16(), &body);
            return Err(format!(
                "generateAccessToken failed (status {status}, reason={reason}): {body}"
            ));
        }
        let resp: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("generateAccessToken parse failed: {e}"))?;
        let token = resp
            .get("accessToken")
            .and_then(|v| v.as_str())
            // Boundary validation: an empty token would be cached as "valid"
            // for its full TTL and bypass the static-token degradation path.
            .and_then(non_empty_token)
            .ok_or("generateAccessToken response missing or empty accessToken")?
            .to_string();
        // Cache under the server-granted lifetime (respects an org policy that
        // shortens impersonated tokens below the requested 3600s), falling back
        // to the full lifetime when expireTime is absent/unparseable.
        let ttl = resp
            .get("expireTime")
            .and_then(|v| v.as_str())
            .map(|e| ttl_from_expire_time(e, chrono::Utc::now()))
            .unwrap_or(ADC_TOKEN_LIFETIME_SECS);
        Ok(MintedToken {
            token,
            ttl,
            runtime_service_account: runtime_service_account.to_string(),
            target_service_account: self.target_service_account.clone(),
        })
    }
}

/// A successfully minted ADC token plus the source and target identities for
/// audit logging of the supported two-service-account impersonation flow.
struct MintedToken {
    token: String,
    ttl: u64,
    runtime_service_account: String,
    target_service_account: String,
}

/// Best-effort classification of common GCP `generateAccessToken` failures.
/// Ordering matters: the insufficient-scope 403 body says "scopes" (not
/// "permission"), which is the documented signal distinguishing it from a
/// missing `roles/iam.serviceAccountTokenCreator` binding.
fn classify_generate_access_token_error(status: u16, body: &str) -> &'static str {
    let b = body.to_ascii_lowercase();
    if b.contains("failed_precondition") || b.contains("same service account") {
        "self_impersonation_prohibited"
    } else if b.contains("api has not been used")
        || b.contains("service_disabled")
        || b.contains("is disabled")
    {
        "api_not_enabled"
    } else if status == 403 && b.contains("scopes") {
        "insufficient_scope"
    } else if status == 403 {
        "missing_role"
    } else {
        "unclassified"
    }
}

/// Convert markdown to Google Chat native formatting.
///
/// Called by both `send_message` and `edit_message`. Assumes the caller passes
/// **raw markdown** — passing already-converted text would double-convert
/// (e.g. `*bold*` from a previous pass would be re-parsed as `*italic*`).
/// OAB core is expected to always emit raw markdown for both initial replies
/// and streaming edits.
fn markdown_to_gchat(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let lines: Vec<&str> = text.split('\n').collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        // Detect fenced code block — pass through unchanged
        if line.trim_start().starts_with("```") {
            result.push_str(line);
            result.push('\n');
            i += 1;
            while i < lines.len() {
                result.push_str(lines[i]);
                if lines[i].trim_start().starts_with("```") {
                    i += 1;
                    if i < lines.len() {
                        result.push('\n');
                    }
                    break;
                }
                result.push('\n');
                i += 1;
            }
            continue;
        }
        // Heading → bold
        let converted = if let Some(heading) = line
            .strip_prefix("### ")
            .or_else(|| line.strip_prefix("## "))
            .or_else(|| line.strip_prefix("# "))
        {
            format!("*{}*", heading.trim())
        } else {
            convert_inline(line)
        };
        result.push_str(&converted);
        i += 1;
        if i < lines.len() {
            result.push('\n');
        }
    }
    result
}

// TODO(perf): allocates Vec<char> per line. Acceptable at current scale,
// but on hot streaming paths with many edit_message updates this could be
// rewritten with byte-level iteration over &str.
fn convert_inline(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        // Inline code — pass through
        if chars[i] == '`' {
            out.push('`');
            i += 1;
            while i < chars.len() && chars[i] != '`' {
                out.push(chars[i]);
                i += 1;
            }
            if i < chars.len() {
                out.push('`');
                i += 1;
            }
            continue;
        }
        // Markdown link: [text](url)
        if chars[i] == '[' {
            if let Some((link_text, url, end)) = parse_md_link(&chars, i) {
                let converted_text = convert_inline(&link_text);
                out.push_str(&format!("<{}|{}>", url, converted_text));
                i = end;
                continue;
            }
        }
        // Bold: **text** → *text*
        if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            if let Some(end) = find_closing(&chars, i + 2, &['*', '*']) {
                out.push('*');
                let inner: String = chars[i + 2..end].iter().collect();
                out.push_str(&convert_inline(&inner));
                out.push('*');
                i = end + 2;
                continue;
            }
        }
        // Bold: __text__ → *text*
        if chars[i] == '_' && i + 1 < chars.len() && chars[i + 1] == '_' {
            if let Some(end) = find_closing(&chars, i + 2, &['_', '_']) {
                out.push('*');
                let inner: String = chars[i + 2..end].iter().collect();
                out.push_str(&convert_inline(&inner));
                out.push('*');
                i = end + 2;
                continue;
            }
        }
        // Strikethrough: ~~text~~ → ~text~
        if chars[i] == '~' && i + 1 < chars.len() && chars[i + 1] == '~' {
            if let Some(end) = find_closing(&chars, i + 2, &['~', '~']) {
                out.push('~');
                let inner: String = chars[i + 2..end].iter().collect();
                out.push_str(&convert_inline(&inner));
                out.push('~');
                i = end + 2;
                continue;
            }
        }
        // Italic: *text* → _text_ (single asterisk, not part of **bold**)
        // Must come AFTER the **bold** check above. Requires non-asterisk
        // immediately after opening * and before closing *.
        if chars[i] == '*'
            && i + 1 < chars.len()
            && chars[i + 1] != '*'
            && !chars[i + 1].is_whitespace()
        {
            if let Some(end) = find_single(&chars, i + 1, '*') {
                if end > i + 1 && !chars[end - 1].is_whitespace() {
                    out.push('_');
                    let inner: String = chars[i + 1..end].iter().collect();
                    out.push_str(&convert_inline(&inner));
                    out.push('_');
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn find_single(chars: &[char], start: usize, target: char) -> Option<usize> {
    let mut i = start;
    while i < chars.len() {
        if chars[i] == target {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_md_link(chars: &[char], start: usize) -> Option<(String, String, usize)> {
    let mut i = start + 1;
    let mut depth = 1;
    let text_start = i;
    while i < chars.len() && depth > 0 {
        if chars[i] == '[' {
            depth += 1;
        } else if chars[i] == ']' {
            depth -= 1;
        }
        if depth > 0 {
            i += 1;
        }
    }
    if depth != 0 {
        return None;
    }
    let text: String = chars[text_start..i].iter().collect();
    i += 1; // skip ']'
    if i >= chars.len() || chars[i] != '(' {
        return None;
    }
    i += 1; // skip '('
    let url_start = i;
    let mut paren_depth = 1;
    while i < chars.len() && paren_depth > 0 {
        if chars[i] == '(' {
            paren_depth += 1;
        } else if chars[i] == ')' {
            paren_depth -= 1;
        }
        if paren_depth > 0 {
            i += 1;
        }
    }
    if paren_depth != 0 {
        return None;
    }
    let url: String = chars[url_start..i].iter().collect();
    Some((text, url, i + 1))
}

fn find_closing(chars: &[char], start: usize, pattern: &[char]) -> Option<usize> {
    if pattern.len() < 2 {
        return None;
    }
    let mut i = start;
    while i + 1 < chars.len() {
        if chars[i] == pattern[0] && chars[i + 1] == pattern[1] {
            return Some(i);
        }
        i += 1;
    }
    None
}

async fn send_message(
    client: &reqwest::Client,
    token: &str,
    space: &str,
    thread_id: Option<&str>,
    text: &str,
    api_base: &str,
) -> Result<String, String> {
    let mut url = format!("{}/{}/messages", api_base, space);

    let formatted = markdown_to_gchat(text);
    let mut body = serde_json::json!({
        "text": formatted,
    });

    if let Some(thread_id) = thread_id {
        body["thread"] = serde_json::json!({
            "name": thread_id,
        });
        url.push_str("?messageReplyOption=REPLY_MESSAGE_FALLBACK_TO_NEW_THREAD");
    }

    let resp = client
        .post(&url)
        .bearer_auth(token)
        .json(&body)
        .timeout(CHAT_API_REQUEST_TIMEOUT)
        .send()
        .await;

    match resp {
        Ok(r) if r.status().is_success() => {
            let body = r.text().await.unwrap_or_default();
            let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            if let Some(name) = parsed.get("name").and_then(|v| v.as_str()) {
                Ok(name.to_string())
            } else {
                warn!(
                    response_body = %body,
                    "googlechat accepted message but omitted its resource name; using synthetic receipt"
                );
                Ok("googlechat_sent".into())
            }
        }
        Ok(r) => {
            let status = r.status();
            let body = r.text().await.unwrap_or_default();
            error!(status = %status, body = %body, "googlechat send error");
            Err(format!("send failed: {} {}", status, body))
        }
        Err(e) => {
            error!("googlechat send error: {e}");
            Err(format!("request error: {e}"))
        }
    }
}

fn split_text(text: &str, limit: usize) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < text.len() {
        if start + limit >= text.len() {
            chunks.push(&text[start..]);
            break;
        }
        let mut end = start + limit;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let mut search_start = if end > start + 200 { end - 200 } else { start };
        while search_start < end && !text.is_char_boundary(search_start) {
            search_start += 1;
        }
        let break_at = text[search_start..end]
            .rfind('\n')
            .or_else(|| text[search_start..end].rfind(' '))
            .map(|pos| search_start + pos + 1)
            .unwrap_or(end);
        chunks.push(&text[start..break_at]);
        start = break_at;
    }
    chunks
}

// --- Attachment parsing & download ---

/// Whitelist of text-like file extensions for `download_googlechat_file`.
const TEXT_EXTS: &[&str] = &[
    "txt", "csv", "log", "md", "json", "jsonl", "yaml", "yml", "toml", "xml",
    "rs", "py", "js", "ts", "jsx", "tsx", "go", "java", "c", "cpp", "h", "hpp",
    "rb", "sh", "bash", "sql", "html", "css", "ini", "cfg", "conf",
];

/// Parse Google Chat attachment array into media references for async download.
///
/// Skips Drive-sourced attachments (different download API), and unknown
/// content types. Branches on `contentType` prefix to bucket into image /
/// audio / file.
fn parse_attachments(attachments: &[GoogleChatAttachment]) -> Vec<GoogleChatMediaRef> {
    let mut refs = Vec::new();
    for att in attachments {
        // Only handle UPLOADED_CONTENT (Drive needs separate Drive API call)
        if att.source.as_deref() != Some("UPLOADED_CONTENT") {
            continue;
        }
        let resource_name = match att
            .attachment_data_ref
            .as_ref()
            .and_then(|d| d.resource_name.clone())
        {
            Some(rn) => rn,
            None => continue,
        };
        let content_type = att.content_type.clone().unwrap_or_default();
        let content_name = att.content_name.clone().unwrap_or_else(|| "file".into());

        if content_type.starts_with("image/") {
            refs.push(GoogleChatMediaRef::Image {
                resource_name,
                content_name,
            });
        } else if content_type.starts_with("audio/") {
            refs.push(GoogleChatMediaRef::Audio {
                resource_name,
                content_name,
                content_type,
            });
        } else if content_type.starts_with("video/") {
            info!(content_name = %content_name, content_type = %content_type, "googlechat: video attachment skipped (not yet supported)");
        } else {
            refs.push(GoogleChatMediaRef::File {
                resource_name,
                content_name,
            });
        }
    }
    refs
}

/// Resize image so longest side ≤ 1200px, then encode as JPEG.
/// GIFs are passed through unchanged to preserve animation.
fn resize_and_compress(raw: &[u8]) -> Result<(Vec<u8>, String), image::ImageError> {
    use image::ImageReader;
    use std::io::Cursor;

    let reader = ImageReader::new(Cursor::new(raw)).with_guessed_format()?;
    let format = reader.format();
    if format == Some(image::ImageFormat::Gif) {
        return Ok((raw.to_vec(), "image/gif".to_string()));
    }
    let img = reader.decode()?;
    let (w, h) = (img.width(), img.height());
    let img = if w > IMAGE_MAX_DIMENSION_PX || h > IMAGE_MAX_DIMENSION_PX {
        let max_side = std::cmp::max(w, h);
        let ratio = f64::from(IMAGE_MAX_DIMENSION_PX) / f64::from(max_side);
        let new_w = (f64::from(w) * ratio) as u32;
        let new_h = (f64::from(h) * ratio) as u32;
        img.resize(new_w, new_h, image::imageops::FilterType::Lanczos3)
    } else {
        img
    };
    let mut buf = Cursor::new(Vec::new());
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, IMAGE_JPEG_QUALITY);
    img.write_with_encoder(encoder)?;
    Ok((buf.into_inner(), "image/jpeg".to_string()))
}

/// Build the Media API URL for a given resource_name.
/// Google Chat Media API uses `{+resourceName}` (RFC 6570 reserved expansion),
/// so `/` must stay literal while other special chars are percent-encoded.
fn media_url(api_base: &str, resource_name: &str) -> String {
    let encoded: String = resource_name
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{:02X}", b),
        })
        .collect();
    format!("{}/media/{}?alt=media", api_base, encoded)
}

/// Download an image attachment via Google Chat Media API → resize/compress → base64.
pub async fn download_googlechat_image(
    client: &reqwest::Client,
    token: &str,
    api_base: &str,
    resource_name: &str,
    content_name: &str,
) -> crate::schema::Attachment {
    let url = media_url(api_base, resource_name);
    let resp = match client.get(&url).bearer_auth(token).timeout(MEDIA_REQUEST_TIMEOUT).send().await {
        Ok(r) => r,
        Err(e) => {
            warn!(content_name, error = %e, "googlechat image download failed");
            return crate::schema::Attachment::rejected(
                "image",
                content_name.to_string(),
                "image/jpeg",
                0,
                "download failed: network error",
            );
        }
    };
    if !resp.status().is_success() {
        let status = resp.status();
        warn!(content_name, status = %status, "googlechat image download failed");
        return crate::schema::Attachment::rejected(
            "image",
            content_name.to_string(),
            "image/jpeg",
            0,
            format!("download failed: HTTP {}", status.as_u16()),
        );
    }
    if let Some(cl) = resp.headers().get(reqwest::header::CONTENT_LENGTH) {
        if let Ok(size) = cl.to_str().unwrap_or("0").parse::<u64>() {
            if size > IMAGE_MAX_DOWNLOAD {
                warn!(content_name, size, "googlechat image Content-Length exceeds 10MB limit");
                return crate::schema::Attachment::rejected(
                    "image",
                    content_name.to_string(),
                    "image/jpeg",
                    size,
                    format!("size exceeded: {} exceeds {}", format_bytes(size), format_bytes(IMAGE_MAX_DOWNLOAD)),
                );
            }
        }
    }
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            warn!(content_name, error = %e, "googlechat image body read failed");
            return crate::schema::Attachment::rejected(
                "image",
                content_name.to_string(),
                "image/jpeg",
                0,
                "download failed: body read error",
            );
        }
    };
    if bytes.len() as u64 > IMAGE_MAX_DOWNLOAD {
        warn!(content_name, size = bytes.len(), "googlechat image exceeds 10MB limit");
        return crate::schema::Attachment::rejected(
            "image",
            content_name.to_string(),
            "image/jpeg",
            bytes.len() as u64,
            format!("size exceeded: {} exceeds {}", format_bytes(bytes.len() as u64), format_bytes(IMAGE_MAX_DOWNLOAD)),
        );
    }
    let (compressed, mime) = match resize_and_compress(&bytes) {
        Ok(v) => v,
        Err(e) => {
            warn!(content_name, error = %e, "googlechat image resize failed");
            return crate::schema::Attachment::rejected(
                "image",
                content_name.to_string(),
                "image/jpeg",
                bytes.len() as u64,
                "processing failed: image encoding error",
            );
        }
    };
    let path = match crate::store::store_media(&compressed).await {
        Some(p) => p,
        None => {
            warn!(content_name, "googlechat image store failed");
            return crate::schema::Attachment::rejected(
                "image",
                content_name.to_string(),
                "image/jpeg",
                compressed.len() as u64,
                "processing failed: storage error",
            );
        }
    };
    crate::schema::Attachment {
        attachment_type: "image".into(),
        filename: content_name.to_string(),
        mime_type: mime,
        data: String::new(),
        size: compressed.len() as u64,
        path: Some(path),
        status: None,
    }
}

/// Download a text-like file via Google Chat Media API → base64.
/// Non-text extensions are skipped to avoid sending binary garbage to the model.
pub async fn download_googlechat_file(
    client: &reqwest::Client,
    token: &str,
    api_base: &str,
    resource_name: &str,
    content_name: &str,
    remaining_budget: u64,
) -> crate::schema::Attachment {
    let ext = content_name.rsplit('.').next().unwrap_or("").to_lowercase();
    if !TEXT_EXTS.contains(&ext.as_str()) {
        tracing::debug!(content_name, "skipping non-text googlechat file attachment");
        return crate::schema::Attachment::rejected(
            "text_file",
            content_name.to_string(),
            "text/plain",
            0,
            format!("unsupported format: {}", ext),
        );
    }
    let max_size = FILE_MAX_DOWNLOAD.min(remaining_budget);
    let url = media_url(api_base, resource_name);
    let resp = match client.get(&url).bearer_auth(token).timeout(MEDIA_REQUEST_TIMEOUT).send().await {
        Ok(r) => r,
        Err(e) => {
            warn!(content_name, error = %e, "googlechat file download failed");
            return crate::schema::Attachment::rejected(
                "text_file",
                content_name.to_string(),
                "text/plain",
                0,
                "download failed: network error",
            );
        }
    };
    if !resp.status().is_success() {
        let status = resp.status();
        warn!(content_name, status = %status, "googlechat file download failed");
        return crate::schema::Attachment::rejected(
            "text_file",
            content_name.to_string(),
            "text/plain",
            0,
            format!("download failed: HTTP {}", status.as_u16()),
        );
    }
    if let Some(cl) = resp.headers().get(reqwest::header::CONTENT_LENGTH) {
        if let Ok(size) = cl.to_str().unwrap_or("0").parse::<u64>() {
            if size > max_size {
                warn!(content_name, size, limit = max_size, "googlechat file Content-Length exceeds limit");
                return crate::schema::Attachment::rejected(
                    "text_file",
                    content_name.to_string(),
                    "text/plain",
                    size,
                    format!("size exceeded: {} exceeds {}", format_bytes(size), format_bytes(max_size)),
                );
            }
        }
    }
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            warn!(content_name, error = %e, "googlechat file body read failed");
            return crate::schema::Attachment::rejected(
                "text_file",
                content_name.to_string(),
                "text/plain",
                0,
                "download failed: body read error",
            );
        }
    };
    if bytes.len() as u64 > max_size {
        warn!(content_name, size = bytes.len(), limit = max_size, "googlechat file exceeds size limit");
        return crate::schema::Attachment::rejected(
            "text_file",
            content_name.to_string(),
            "text/plain",
            bytes.len() as u64,
            format!("size exceeded: {} exceeds {}", format_bytes(bytes.len() as u64), format_bytes(max_size)),
        );
    }
    let path = match crate::store::store_media(&bytes).await {
        Some(p) => p,
        None => {
            warn!(content_name, "googlechat file store failed");
            return crate::schema::Attachment::rejected(
                "text_file",
                content_name.to_string(),
                "text/plain",
                bytes.len() as u64,
                "processing failed: storage error",
            );
        }
    };
    crate::schema::Attachment {
        attachment_type: "text_file".into(),
        filename: content_name.to_string(),
        mime_type: "text/plain".into(),
        data: String::new(),
        size: bytes.len() as u64,
        path: Some(path),
        status: None,
    }
}

/// Download an audio attachment as-is (no resize/transcode) → filesystem store.
/// Core's STT pipeline (when available) consumes this as `audio` attachment_type.
pub async fn download_googlechat_audio(
    client: &reqwest::Client,
    token: &str,
    api_base: &str,
    resource_name: &str,
    content_name: &str,
    content_type: &str,
) -> crate::schema::Attachment {
    let url = media_url(api_base, resource_name);
    let resp = match client.get(&url).bearer_auth(token).timeout(MEDIA_REQUEST_TIMEOUT).send().await {
        Ok(r) => r,
        Err(e) => {
            warn!(content_name, error = %e, "googlechat audio download failed");
            return crate::schema::Attachment::rejected(
                "audio",
                content_name.to_string(),
                "audio/ogg",
                0,
                "download failed: network error",
            );
        }
    };
    if !resp.status().is_success() {
        let status = resp.status();
        warn!(content_name, status = %status, "googlechat audio download failed");
        return crate::schema::Attachment::rejected(
            "audio",
            content_name.to_string(),
            "audio/ogg",
            0,
            format!("download failed: HTTP {}", status.as_u16()),
        );
    }
    if let Some(cl) = resp.headers().get(reqwest::header::CONTENT_LENGTH) {
        if let Ok(size) = cl.to_str().unwrap_or("0").parse::<u64>() {
            if size > AUDIO_MAX_DOWNLOAD {
                warn!(content_name, size, "googlechat audio Content-Length exceeds 25MB limit");
                return crate::schema::Attachment::rejected(
                    "audio",
                    content_name.to_string(),
                    "audio/ogg",
                    size,
                    format!("size exceeded: {} exceeds {}", format_bytes(size), format_bytes(AUDIO_MAX_DOWNLOAD)),
                );
            }
        }
    }
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            warn!(content_name, error = %e, "googlechat audio body read failed");
            return crate::schema::Attachment::rejected(
                "audio",
                content_name.to_string(),
                "audio/ogg",
                0,
                "download failed: body read error",
            );
        }
    };
    if bytes.len() as u64 > AUDIO_MAX_DOWNLOAD {
        warn!(content_name, size = bytes.len(), "googlechat audio exceeds 25MB limit");
        return crate::schema::Attachment::rejected(
            "audio",
            content_name.to_string(),
            "audio/ogg",
            bytes.len() as u64,
            format!("size exceeded: {} exceeds {}", format_bytes(bytes.len() as u64), format_bytes(AUDIO_MAX_DOWNLOAD)),
        );
    }
    let path = match crate::store::store_media(&bytes).await {
        Some(p) => p,
        None => {
            warn!(content_name, "googlechat audio store failed");
            return crate::schema::Attachment::rejected(
                "audio",
                content_name.to_string(),
                "audio/ogg",
                bytes.len() as u64,
                "processing failed: storage error",
            );
        }
    };
    crate::schema::Attachment {
        attachment_type: "audio".into(),
        filename: content_name.to_string(),
        mime_type: content_type.to_string(),
        data: String::new(),
        size: bytes.len() as u64,
        path: Some(path),
        status: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- Webhook parsing tests ---

    fn make_envelope(
        text: &str,
        argument_text: Option<&str>,
        sender_type: &str,
        space_type: &str,
        thread_name: Option<&str>,
    ) -> String {
        let arg_field = argument_text
            .map(|a| format!(r#""argumentText": "{a}","#))
            .unwrap_or_default();
        let thread_field = thread_name
            .map(|t| format!(r#","thread": {{"name": "{t}"}}"#))
            .unwrap_or_default();
        format!(
            r#"{{
                "chat": {{
                    "user": {{
                        "name": "users/111",
                        "displayName": "Test",
                        "type": "{sender_type}"
                    }},
                    "messagePayload": {{
                        "message": {{
                            "name": "spaces/SP/messages/msg1",
                            "text": "{text}",
                            {arg_field}
                            "sender": {{
                                "name": "users/111",
                                "displayName": "Test",
                                "type": "{sender_type}"
                            }},
                            "space": {{
                                "name": "spaces/SP",
                                "type": "{space_type}"
                            }}
                            {thread_field}
                        }},
                        "space": {{
                            "name": "spaces/SP",
                            "type": "{space_type}"
                        }}
                    }}
                }}
            }}"#
        )
    }

    #[test]
    fn parse_dm_message() {
        let json = make_envelope("hello", None, "HUMAN", "DM", None);
        let envelope: GoogleChatEnvelope = serde_json::from_str(&json).unwrap();
        let chat = envelope.chat.unwrap();
        let msg = chat.message_payload.unwrap().message.unwrap();
        assert_eq!(msg.text.as_deref(), Some("hello"));
        assert_eq!(msg.sender.unwrap().user_type, "HUMAN");
    }

    #[test]
    fn parse_space_message_with_thread() {
        let json = make_envelope(
            "@Bot hi",
            Some("hi"),
            "HUMAN",
            "ROOM",
            Some("spaces/SP/threads/t1"),
        );
        let envelope: GoogleChatEnvelope = serde_json::from_str(&json).unwrap();
        let chat = envelope.chat.unwrap();
        let payload = chat.message_payload.unwrap();
        let msg = payload.message.as_ref().unwrap();
        assert_eq!(msg.argument_text.as_deref(), Some("hi"));
        assert_eq!(msg.thread.as_ref().unwrap().name, "spaces/SP/threads/t1");
        assert_eq!(payload.space.as_ref().unwrap().space_type.as_deref(), Some("ROOM"));
    }

    #[test]
    fn parse_bot_message_detected() {
        let json = make_envelope("bot says hi", None, "BOT", "DM", None);
        let envelope: GoogleChatEnvelope = serde_json::from_str(&json).unwrap();
        let chat = envelope.chat.unwrap();
        let user = chat.user.unwrap();
        assert_eq!(user.user_type, "BOT");
    }

    #[test]
    fn parse_missing_chat_field() {
        let json = r#"{"type": "ADDED_TO_SPACE"}"#;
        let envelope: GoogleChatEnvelope = serde_json::from_str(json).unwrap();
        assert!(envelope.chat.is_none());
    }

    #[test]
    fn parse_missing_message_payload() {
        let json = r#"{"chat": {"user": {"name": "u/1", "displayName": "X", "type": "HUMAN"}}}"#;
        let envelope: GoogleChatEnvelope = serde_json::from_str(json).unwrap();
        assert!(envelope.chat.unwrap().message_payload.is_none());
    }

    #[test]
    fn parse_invalid_json() {
        let result: Result<GoogleChatEnvelope, _> = serde_json::from_str("not json");
        assert!(result.is_err());
    }

    #[test]
    fn argument_text_preferred_over_text() {
        let json = make_envelope("@Bot explain", Some("explain"), "HUMAN", "ROOM", None);
        let envelope: GoogleChatEnvelope = serde_json::from_str(&json).unwrap();
        let msg = envelope
            .chat
            .unwrap()
            .message_payload
            .unwrap()
            .message
            .unwrap();
        let text = msg
            .argument_text
            .as_deref()
            .or(msg.text.as_deref())
            .unwrap();
        assert_eq!(text, "explain");
    }

    #[test]
    fn sender_name_strips_users_prefix() {
        let sender_id = "users/123456";
        let name = sender_id.strip_prefix("users/").unwrap_or(sender_id);
        assert_eq!(name, "123456");
    }

    #[test]
    fn message_id_extracts_last_segment() {
        let msg_name = "spaces/SP/messages/abc123";
        let id = msg_name.rsplit('/').next().unwrap_or(msg_name);
        assert_eq!(id, "abc123");
    }

    // --- split_text tests ---

    #[test]
    fn split_text_short() {
        let chunks = split_text("hello", 100);
        assert_eq!(chunks, vec!["hello"]);
    }

    #[test]
    fn split_text_exact_limit() {
        let text = "a".repeat(100);
        let chunks = split_text(&text, 100);
        assert_eq!(chunks.len(), 1);
    }

    #[test]
    fn split_text_over_limit() {
        let text = "a".repeat(150);
        let chunks = split_text(&text, 100);
        assert_eq!(chunks.len(), 2);
        let reassembled: String = chunks.concat();
        assert_eq!(reassembled, text);
    }

    #[test]
    fn split_text_breaks_at_newline() {
        let text = format!("{}\n{}", "a".repeat(50), "b".repeat(50));
        let chunks = split_text(&text, 60);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[0].ends_with('\n'));
    }

    #[test]
    fn split_text_breaks_at_space() {
        let text = format!("{} {}", "a".repeat(50), "b".repeat(50));
        let chunks = split_text(&text, 60);
        assert_eq!(chunks.len(), 2);
    }

    #[test]
    fn split_text_chinese_utf8_safe() {
        let text = "你好世界測試谷歌聊天中文消息分割安全驗證完成";
        let chunks = split_text(text, 10);
        assert!(chunks.len() > 1);
        let reassembled: String = chunks.concat();
        assert_eq!(reassembled, text);
    }

    #[test]
    fn split_text_search_start_char_boundary() {
        let text: String = "谷歌".repeat(150); // 300 chars, 900 bytes
        let chunks = split_text(&text, 500);
        assert!(chunks.len() >= 2);
        let reassembled: String = chunks.concat();
        assert_eq!(reassembled, text);
    }

    #[test]
    fn split_text_empty() {
        let chunks = split_text("", 100);
        assert!(chunks.is_empty());
    }

    // --- Token cache tests ---

    const VALID_SA_KEY_JSON: &str = r#"{
        "type": "service_account",
        "client_email": "test@test.iam.gserviceaccount.com",
        "private_key": "-----BEGIN PRIVATE KEY-----\nMIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQDdcQN1uyXnPVop\n76hhCUfZswb7/2AAqHPiikNp8Kkxx5R9Up/vGCEJDxbZ0iZy/oPVs27Fa3LtM+9D\n3p9qpbQLZLw3AhK3R/VoS4Ex0p6EkvcxqfQ4OolaJlDG+/myFEuZLqEs164DFUIJ\ntr4dygVdU+jFy6A+h7Q5T1QXArG4pR6Ap7DuBJhgEtvPqAn6U7JxAMEELcAZbhHU\nARjfiks2uFMaew1DKrH1qLzIj159ZmhgrXM/4Vc1lSgKMYyqUN3Kued05/DXd2rd\ngfpX7af9tyYsD6Lh1bwREJ4wDOYSewUZxj35mhZhdxHDlZa8wzXQdN8Z04eUghEL\nA+9whYa9AgMBAAECggEAEB0mNE3/Dxmu0vhml1EWkmftrS7DLKkVbbnD+BSUK1Qr\noQb/LmXiGYeokQcy1xFgRI+/Esyj21D5K0Yq8ZbHSED3VUVoWT/6QrGj4B1Efb84\nD7wfUmwoDJBXNnOlkujZK3dyMRIsznqgiJZstTw7MbRmbuZHbeVwHu9/3gDLL/Vp\nXET6KvhGbe5ssmBAefQhOsB+L0aKh4h0HuJdeD+Q7Xhc9gTKRZBwWs6xJgCUqLCr\n5XI7MqjMGDmDN8CImos8zOHCXCYJvIj5BHT1iVkdYn+VmeSDCh+hFcTxmVnSoYf9\nf7G14C160QeEnl0gGxE3yMqMvhI9tb9nXR9vRZjqnQKBgQD18YdRsZLhi9ZnZzXI\nMs1/BCslDnka6yt6q0jYlkzRn/mCyg9QzyFeQpD1fyoWVclRKnYbJygvA90ZkHCN\nXxn7M+0yYWxO9hF+ghK/bhGsVQE/nElLLumt5P8JH0rKB/NvTHpjvM4Q26A23mMp\n9/46gWEHpeIhJL852k2H+a9fZwKBgQDmfwEbVW9wLNDmYaG3z4su7B/n4DHWZrt/\nF5+XziZiEza2NIVFsa03ZaFPHRIK1m6ExDFnnbBd34CU0o3SMsxrTj92VEDb4LdF\nw9foEZnq0wMWT6y9qCZysYQCIJ/4Uy3Un98sbXc1HBJZ9lWq3baaeDttxvyhifNq\nPsmZtPzmOwKBgC3VDceelOWtPo5UgIRHW15BM50bPlxS2O5qPxAFqlkiO8gwyXvg\nrbI4K3Vkdj5lTDfw9sOGn4lraeeasC7YOypB+gD6gMmSN55gtQexhl+cE7h78nit\nTGTYmOJlT3Wo16e1E9XEWI5xr0CqXsZybZEPjTp0olhU1cH9OZeOYy0fAoGAUjp0\n1p+ABfC3BblGzCBKcw7hwwMERIyZzxlKYgm1P7/DAPVzpg1g0iZ7iZHBYgRloQ+s\n4F4tERAu+uiyl45vxsg/c6NTEB32w/i+CZhd5JwqucbqxS47qScTBP9Gknx6GSR/\npYXXxSailV1/6lj2T90ctmkKr0ZbhEep/B/JKQkCgYBx6jih7r21GZMrGLI4mN2H\nirN6VYrNklGBhgIBToJ9cp3iTApyr1pwYQSGAhjkA7ERS4UelhYOY6k466mBX+eR\nIUWbl2pgsjuySiq2WPEnjaI1pXoPGl5xDHVCEXH1+wUq4+iLCUuIeZ9mLRKY9xVT\nEE0jaWDa0qXlgQH+iAsJNw==\n-----END PRIVATE KEY-----\n"
    }"#;

    #[test]
    fn token_cache_rejects_invalid_json() {
        let result = GoogleChatTokenCache::new("not json");
        assert!(result.is_err());
    }

    #[test]
    fn token_cache_rejects_missing_fields() {
        match GoogleChatTokenCache::new(r#"{"type": "service_account"}"#) {
            Err(e) => assert!(e.contains("client_email"), "unexpected error: {e}"),
            Ok(_) => panic!("expected error for missing client_email"),
        }
    }

    #[test]
    fn token_cache_rejects_invalid_pem() {
        let key = serde_json::json!({
            "client_email": "test@test.iam.gserviceaccount.com",
            "private_key": "-----BEGIN PRIVATE KEY-----\nnot-a-real-key\n-----END PRIVATE KEY-----\n",
        })
        .to_string();
        let error = match GoogleChatTokenCache::new(&key) {
            Err(error) => error,
            Ok(_) => panic!("expected invalid PEM to be rejected during construction"),
        };
        assert!(error.contains("invalid private_key in SA key"), "{error}");
    }

    #[test]
    fn token_cache_accepts_valid_sa_key() {
        assert!(GoogleChatTokenCache::new(VALID_SA_KEY_JSON).is_ok());
    }

    // --- Keyless ADC (MetadataTokenSource) tests ---

    #[test]
    fn ttl_from_expire_time_derives_and_clamps() {
        use chrono::{DateTime, Utc};
        let now: DateTime<Utc> = "2026-08-25T00:00:00Z".parse().unwrap();
        // Normal: 30 min out → 1800s.
        assert_eq!(ttl_from_expire_time("2026-08-25T00:30:00Z", now), 1800);
        // Beyond the 3600s cap → clamped to 3600.
        assert_eq!(ttl_from_expire_time("2026-08-25T05:00:00Z", now), 3600);
        // Already expired → 0 (forces refresh next call, never caches a dead token).
        assert_eq!(ttl_from_expire_time("2026-08-24T23:00:00Z", now), 0);
        // Unparseable → safe fallback to the full lifetime.
        assert_eq!(ttl_from_expire_time("not-a-timestamp", now), 3600);
    }

    #[tokio::test]
    #[ignore = "integration: uses a local HTTP server"]
    async fn metadata_token_source_mints_chat_bot_token() {
        use wiremock::matchers::{header, method, path, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // GCE metadata: default SA email.
        Mock::given(method("GET"))
            .and(path(
                "/computeMetadata/v1/instance/service-accounts/default/email",
            ))
            .and(header("Metadata-Flavor", "Google"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("openab-host@dev-seba.iam.gserviceaccount.com"),
            )
            .mount(&server)
            .await;
        // GCE metadata: base access token.
        Mock::given(method("GET"))
            .and(path(
                "/computeMetadata/v1/instance/service-accounts/default/token",
            ))
            .and(header("Metadata-Flavor", "Google"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "base-tok",
                "expires_in": 3600,
                "token_type": "Bearer"
            })))
            .mount(&server)
            .await;
        // IAM Credentials: runtime SA impersonates distinct Chat target.
        Mock::given(method("POST"))
            .and(path_regex(
                r"/v1/projects/-/serviceAccounts/.*:generateAccessToken",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accessToken": "chat-bot-tok",
                "expireTime": "2099-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;

        let src = MetadataTokenSource::with_bases(
            "chat-bot@project.iam.gserviceaccount.com".into(),
            server.uri(),
            server.uri(),
        );

        let token = src
            .get_token()
            .await
            .expect("should mint a chat.bot token");
        assert_eq!(token, "chat-bot-tok");
    }

    #[tokio::test]
    #[ignore = "integration: uses a local HTTP server"]
    async fn metadata_token_source_rejects_self_impersonation_before_token_request() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let same_sa = "runtime@project.iam.gserviceaccount.com";
        Mock::given(method("GET"))
            .and(path(
                "/computeMetadata/v1/instance/service-accounts/default/email",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_string(same_sa))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/computeMetadata/v1/instance/service-accounts/default/token",
            ))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let src = MetadataTokenSource::with_bases(
            same_sa.into(),
            server.uri(),
            server.uri(),
        );
        let err = src
            .get_token()
            .await
            .expect_err("same runtime/target SA must be rejected");
        assert!(err.contains("self-impersonation is prohibited"), "{err}");
    }

    #[tokio::test]
    #[ignore = "integration: validates reqwest proxy routing with local HTTP servers"]
    async fn metadata_bypasses_proxy_while_iam_uses_proxy_client() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let metadata_server = MockServer::start().await;
        let iam_proxy = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/computeMetadata/v1/instance/service-accounts/default/email",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("runtime@project.iam.gserviceaccount.com"),
            )
            .expect(1)
            .mount(&metadata_server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/computeMetadata/v1/instance/service-accounts/default/token",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "base-tok", "expires_in": 3600
            })))
            .expect(1)
            .mount(&metadata_server)
            .await;
        Mock::given(method("POST"))
            .and(header("authorization", "Bearer base-tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accessToken": "chat-bot-tok"
            })))
            .expect(1)
            .mount(&iam_proxy)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&iam_proxy)
            .await;

        // Start both production policy helpers from a builder carrying the
        // same explicit proxy. Metadata must clear it; IAM must retain it.
        let metadata_client = MetadataTokenSource::build_metadata_client(
            reqwest::Client::builder()
                .proxy(reqwest::Proxy::all(iam_proxy.uri()).unwrap()),
        );
        let iam_client = MetadataTokenSource::build_iam_client(
            reqwest::Client::builder()
                .proxy(reqwest::Proxy::all(iam_proxy.uri()).unwrap()),
        );
        let src = MetadataTokenSource::with_bases_and_clients(
            "chat-bot@project.iam.gserviceaccount.com".into(),
            metadata_server.uri(),
            "http://iam.invalid".into(),
            metadata_client,
            iam_client,
        );

        assert_eq!(src.get_token().await.unwrap(), "chat-bot-tok");
    }

    #[tokio::test]
    #[ignore = "integration: uses a local HTTP server"]
    async fn adc_refresh_failure_cooldown_prevents_queued_retry_storm() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/computeMetadata/v1/instance/service-accounts/default/email",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("runtime@project.iam.gserviceaccount.com"),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/computeMetadata/v1/instance/service-accounts/default/token",
            ))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&server)
            .await;

        let src = MetadataTokenSource::with_bases(
            "chat-bot@project.iam.gserviceaccount.com".into(),
            server.uri(),
            server.uri(),
        );
        *src.token.write().await = Some((
            "cached-token".into(),
            Instant::now() - std::time::Duration::from_secs(6),
            10,
        ));

        // First call attempts refresh, gets 503, serves the still-valid token,
        // and starts cooldown. Second call must reuse it without another GET.
        assert_eq!(src.get_token().await.unwrap(), "cached-token");
        assert_eq!(src.get_token().await.unwrap(), "cached-token");
    }

    #[test]
    fn from_parts_use_adc_toggles_metadata_source() {
        let with = GoogleChatAdapter::from_parts(GoogleChatParts {
            use_adc: true,
            adc_target_service_account: Some("chat-bot@project.iam.gserviceaccount.com".into()),
            ..Default::default()
        });
        assert!(with.metadata_source.is_some(), "use_adc=true → ADC source");
        let without = GoogleChatAdapter::from_parts(GoogleChatParts::default());
        assert!(
            without.metadata_source.is_none(),
            "use_adc=false → no ADC source"
        );
    }

    #[test]
    fn from_parts_use_adc_without_target_fails_closed() {
        use std::io::Write;
        use std::sync::{Arc as StdArc, Mutex as StdMutex};

        #[derive(Clone)]
        struct Capture(StdArc<StdMutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buffer = StdArc::new(StdMutex::new(Vec::new()));
        let capture = Capture(buffer.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || capture.clone())
            .with_ansi(false)
            .without_time()
            .finish();
        let adapter = tracing::subscriber::with_default(subscriber, || {
            GoogleChatAdapter::from_parts(GoogleChatParts {
                use_adc: true,
                ..Default::default()
            })
        });
        assert!(
            adapter.metadata_source.is_none(),
            "use_adc without adc_target_service_account must not install ADC"
        );
        let output = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
        assert!(
            output.contains(
                "googlechat use_adc=true has no adc_target_service_account; ADC is disabled"
            ),
            "missing ADC target must emit a startup diagnostic: {output}"
        );
    }

    #[test]
    fn from_parts_use_adc_with_invalid_target_fails_closed() {
        let adapter = GoogleChatAdapter::from_parts(GoogleChatParts {
            use_adc: true,
            adc_target_service_account: Some("123456789012345678901".into()),
            ..Default::default()
        });
        assert!(
            adapter.metadata_source.is_none(),
            "numeric unique IDs must not bypass the service-account email invariant"
        );
    }

    #[test]
    fn from_parts_malformed_key_with_use_adc_installs_adc() {
        // Regression: a configured-but-malformed SA key parses to
        // token_cache=None; with use_adc=true the ADC source is still installed
        // (from_parts logs a warning naming the identity switch).
        let adapter = GoogleChatAdapter::from_parts(GoogleChatParts {
            sa_key_json: Some("not valid json".into()),
            use_adc: true,
            adc_target_service_account: Some("chat-bot@project.iam.gserviceaccount.com".into()),
            ..Default::default()
        });
        assert!(
            adapter.token_cache.is_none(),
            "malformed SA key → no SA-key cache"
        );
        assert!(
            adapter.metadata_source.is_some(),
            "use_adc=true → ADC source installed even when a key was configured but failed to load"
        );
    }

    #[test]
    fn from_parts_invalid_pem_with_use_adc_installs_adc() {
        let key = serde_json::json!({
            "client_email": "sa@example.iam.gserviceaccount.com",
            "private_key": "-----BEGIN PRIVATE KEY-----\nnot-a-real-key\n-----END PRIVATE KEY-----\n",
        })
        .to_string();
        let adapter = GoogleChatAdapter::from_parts(GoogleChatParts {
            sa_key_json: Some(key),
            use_adc: true,
            adc_target_service_account: Some("chat-bot@project.iam.gserviceaccount.com".into()),
            ..Default::default()
        });
        assert!(adapter.token_cache.is_none(), "invalid PEM must not load");
        assert!(
            adapter.metadata_source.is_some(),
            "invalid PEM must leave the configured ADC fallback selectable"
        );
    }

    #[test]
    #[ignore = "integration: exercises filesystem error handling"]
    fn from_parts_unreadable_key_file_with_use_adc_installs_adc() {
        // Regression: an unreadable/absent key FILE also yields token_cache=None
        // and must not suppress ADC.
        let adapter = GoogleChatAdapter::from_parts(GoogleChatParts {
            sa_key_file: Some("/nonexistent/path/sa-key.json".into()),
            use_adc: true,
            adc_target_service_account: Some("chat-bot@project.iam.gserviceaccount.com".into()),
            ..Default::default()
        });
        assert!(adapter.token_cache.is_none(), "unreadable key file → no cache");
        assert!(
            adapter.metadata_source.is_some(),
            "use_adc=true → ADC source installed when the key file could not be read"
        );
    }

    #[test]
    fn from_parts_loaded_key_suppresses_metadata_source() {
        // A successfully loaded and PEM-validated SA key wins outright at send
        // time, so no dead ADC source is installed behind it.
        let adapter = GoogleChatAdapter::from_parts(GoogleChatParts {
            sa_key_json: Some(VALID_SA_KEY_JSON.into()),
            use_adc: true,
            adc_target_service_account: Some("chat-bot@project.iam.gserviceaccount.com".into()),
            ..Default::default()
        });
        assert!(adapter.token_cache.is_some(), "valid SA key loads cache");
        assert!(
            adapter.metadata_source.is_none(),
            "loaded SA key suppresses ADC source"
        );
    }

    #[test]
    fn classify_generate_access_token_error_covers_documented_cases() {
        assert_eq!(
            classify_generate_access_token_error(
                400,
                r#"{"error":{"status":"FAILED_PRECONDITION","message":"You can't create a token for the same service account that you used to authenticate the request."}}"#,
            ),
            "self_impersonation_prohibited"
        );
        // Insufficient scope: the 403 body says "scopes" — the documented
        // signal distinguishing it from a missing IAM role.
        assert_eq!(
            classify_generate_access_token_error(
                403,
                r#"{"error":{"status":"PERMISSION_DENIED","message":"Request had insufficient authentication scopes."}}"#
            ),
            "insufficient_scope"
        );
        // Missing serviceAccountTokenCreator: 403 without the scopes wording.
        assert_eq!(
            classify_generate_access_token_error(
                403,
                r#"{"error":{"status":"IAM_PERMISSION_DENIED","message":"Permission 'iam.serviceAccounts.getAccessToken' denied on resource"}}"#
            ),
            "missing_role"
        );
        // IAM Credentials API not enabled.
        assert_eq!(
            classify_generate_access_token_error(
                403,
                r#"{"error":{"message":"IAM Service Account Credentials API has not been used in project 123 before or it is disabled."}}"#
            ),
            "api_not_enabled"
        );
        // Anything else stays unclassified rather than guessing.
        assert_eq!(classify_generate_access_token_error(500, "boom"), "unclassified");
    }

    #[test]
    fn external_token_values_must_be_non_whitespace() {
        assert_eq!(None::<&str>.and_then(non_empty_token), None);
        assert_eq!(non_empty_token(""), None);
        assert_eq!(non_empty_token(" \t\n"), None);
        assert_eq!(non_empty_token(" token "), Some(" token "));
    }

    #[test]
    fn adc_target_requires_user_managed_service_account_email() {
        assert_eq!(
            normalize_adc_target_service_account(Some(
                " Chat-Bot@Project-1.iam.gserviceaccount.com ".into()
            ))
            .unwrap()
            .as_deref(),
            Some("chat-bot@project-1.iam.gserviceaccount.com")
        );
        for invalid in [
            "123456789012345678901",
            "runtime@project-1.iam.gserviceaccount.com.",
            "runtime@project-1.iam.gserviceaccount.com?x=y",
            "runtime@project-1.iam.gserviceaccount.com/../other",
            "-runtime@project-1.iam.gserviceaccount.com",
        ] {
            assert!(
                normalize_adc_target_service_account(Some(invalid.into())).is_err(),
                "accepted invalid ADC target: {invalid}"
            );
        }
    }

    #[tokio::test]
    async fn delivery_deadline_includes_wait_for_serialization_lock() {
        let adapter = GoogleChatAdapter::new(None, Some("token".into()), None);
        let held = adapter.delivery_lock.lock().await;
        let reply = GatewayReply {
            schema: "openab.gateway.reply.v1".into(),
            reply_to: "orig".into(),
            platform: "googlechat".into(),
            channel: ReplyChannel {
                id: "spaces/TEST".into(),
                thread_id: None,
            },
            content: Content {
                content_type: "text".into(),
                attachments: vec![],
                text: "hello".into(),
            },
            command: None,
            request_id: Some("req_queue".into()),
            quote_message_id: None,
        };

        let err = adapter
            .deliver_message_before(
                &reply,
                tokio::time::Instant::now() + std::time::Duration::from_millis(1),
            )
            .await
            .expect_err("queued delivery must time out before the held lock is released");
        drop(held);
        assert!(err.contains("delivery queue timed out"), "{err}");
        assert!(err.contains("before sending any chunk"), "{err}");
    }

    #[tokio::test]
    async fn static_access_token_rejects_whitespace_at_adapter_boundary() {
        let adapter = GoogleChatAdapter::new(None, Some(" \t\n".into()), None);
        assert!(adapter.access_token.is_none());
        assert_eq!(adapter.get_token().await, None);
    }

    #[tokio::test]
    #[ignore = "integration: uses a local HTTP server"]
    async fn adc_failure_does_not_fall_back_to_whitespace_static_token() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/computeMetadata/v1/instance/service-accounts/default/email",
            ))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&server)
            .await;

        let mut adapter = GoogleChatAdapter::new(None, Some(" \t\n".into()), None);
        adapter.metadata_source = Some(MetadataTokenSource::with_bases(
            "chat-bot@project.iam.gserviceaccount.com".into(),
            server.uri(),
            server.uri(),
        ));

        assert_eq!(adapter.get_token().await, None);
        assert!(adapter.access_token.is_none());
    }

    #[test]
    fn edit_targets_require_full_message_resource_names() {
        assert!(is_google_chat_message_name("spaces/SP/messages/msg1"));
        assert!(!is_google_chat_message_name("unified_a1b2c3d4"));
        assert!(!is_google_chat_message_name("spaces/"));
        assert!(!is_google_chat_message_name("spaces/SP"));
        assert!(!is_google_chat_message_name("spaces/SP/messages/"));
        assert!(!is_google_chat_message_name("spaces/SP/messages/msg1/extra"));
        assert!(!is_google_chat_message_name("spaces/SP/messages/msg1?x=1"));
        assert!(!is_google_chat_message_name("spaces/SP/messages/msg1#fragment"));
        assert!(!is_google_chat_message_name("spaces/SP/messages/msg%2F1"));
    }

    #[tokio::test]
    #[ignore = "integration: uses a local HTTP server"]
    async fn adc_takes_precedence_over_static_access_token() {
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/computeMetadata/v1/instance/service-accounts/default/email",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("openab-host@dev-seba.iam.gserviceaccount.com"),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/computeMetadata/v1/instance/service-accounts/default/token",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "base-tok", "expires_in": 3600
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(
                r"/v1/projects/-/serviceAccounts/.*:generateAccessToken",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accessToken": "chat-bot-tok"
            })))
            .mount(&server)
            .await;

        // Adapter has BOTH an ADC source and a static token; ADC must win.
        let mut adapter = GoogleChatAdapter::from_parts(GoogleChatParts {
            access_token: Some("static-tok".into()),
            use_adc: true,
            adc_target_service_account: Some("chat-bot@project.iam.gserviceaccount.com".into()),
            ..Default::default()
        });
        // Repoint the ADC source at the mock server (bases are private now).
        adapter.metadata_source = Some(MetadataTokenSource::with_bases(
            "chat-bot@project.iam.gserviceaccount.com".into(),
            server.uri(),
            server.uri(),
        ));
        let token = adapter.get_token().await.expect("a token");
        assert_eq!(token, "chat-bot-tok", "ADC should win over static token");
    }

    #[tokio::test]
    #[ignore = "integration: uses a local HTTP server"]
    async fn metadata_token_source_rejects_blank_minted_token() {
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/computeMetadata/v1/instance/service-accounts/default/email",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("openab-host@dev-seba.iam.gserviceaccount.com"),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/computeMetadata/v1/instance/service-accounts/default/token",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "base-tok", "expires_in": 3600
            })))
            .mount(&server)
            .await;
        // A malformed IAM response with an empty accessToken must surface as a
        // mint error (and thus follow the static-token degradation path), not
        // be cached as a "valid" credential.
        Mock::given(method("POST"))
            .and(path_regex(
                r"/v1/projects/-/serviceAccounts/.*:generateAccessToken",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accessToken": ""
            })))
            .mount(&server)
            .await;

        let src = MetadataTokenSource::with_bases(
            "chat-bot@project.iam.gserviceaccount.com".into(),
            server.uri(),
            server.uri(),
        );
        let err = src.get_token().await.expect_err("blank token must be rejected");
        assert!(
            err.contains("missing or empty accessToken"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    #[ignore = "integration: uses a local HTTP server"]
    async fn handle_reply_edit_message_ignores_synthetic_unified_id() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Expect ZERO requests: a synthetic `unified_<hex>` id is not a valid
        // message resource name, so the edit must be refused locally instead
        // of being sent to the API (which would 400 INVALID_ARGUMENT).
        let mock_server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&mock_server)
            .await;

        let (event_tx, _event_rx) = tokio::sync::broadcast::channel::<String>(16);
        let mut adapter = GoogleChatAdapter::new(None, Some("fake-token".into()), None);
        adapter.api_base = mock_server.uri();

        let reply = GatewayReply {
            schema: "openab.gateway.reply.v1".into(),
            reply_to: "unified_a1b2c3d4e5f6".into(),
            platform: "googlechat".into(),
            channel: ReplyChannel {
                id: "spaces/SP".into(),
                thread_id: None,
            },
            content: Content {
                content_type: "text".into(),
                attachments: Vec::new(),
                text: "updated text".into(),
            },
            command: Some("edit_message".into()),
            request_id: None,
            quote_message_id: None,
        };

        adapter.handle_reply(&reply, &event_tx).await;
        // MockServer verifies the expect(0) on drop.
    }

    #[tokio::test]
    async fn handle_reply_delete_message_is_explicit_noop() {
        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel::<String>(16);
        let adapter = GoogleChatAdapter::new(None, Some("fake-token".into()), None);
        let reply = GatewayReply {
            schema: "openab.gateway.reply.v1".into(),
            reply_to: "spaces/SP/messages/msg1".into(),
            platform: "googlechat".into(),
            channel: ReplyChannel {
                id: "spaces/SP".into(),
                thread_id: None,
            },
            content: Content {
                content_type: "text".into(),
                attachments: Vec::new(),
                text: String::new(),
            },
            command: Some("delete_message".into()),
            // Under the old fallthrough behavior this request id produced an
            // "empty message" GatewayResponse. Explicit command routing emits
            // no response and performs no token/network work.
            request_id: Some("req_delete".into()),
            quote_message_id: None,
        };

        adapter.handle_reply(&reply, &event_tx).await;
        assert!(
            event_rx.try_recv().is_err(),
            "delete_message must return before the empty-send response path"
        );
    }

    // --- Bot filtering logic test ---

    #[test]
    fn bot_user_type_detected() {
        let json = make_envelope("hello", None, "BOT", "DM", None);
        let envelope: GoogleChatEnvelope = serde_json::from_str(&json).unwrap();
        let chat = envelope.chat.unwrap();
        let sender = chat
            .message_payload
            .as_ref()
            .and_then(|p| p.message.as_ref())
            .and_then(|m| m.sender.as_ref())
            .or(chat.user.as_ref());
        let is_bot = sender.map(|s| s.user_type == "BOT").unwrap_or(false);
        assert!(is_bot);
    }

    // --- JWT verifier tests ---

    #[tokio::test]
    async fn jwt_rejects_missing_bearer_prefix() {
        let verifier = GoogleChatJwtVerifier::new("123456".into());
        let result = verifier.verify("NotBearer xyz").await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Bearer"));
    }

    #[tokio::test]
    async fn jwt_rejects_invalid_token() {
        let verifier = GoogleChatJwtVerifier::new("123456".into());
        let result = verifier.verify("Bearer not.a.valid.jwt").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn jwt_rejects_empty_bearer() {
        let verifier = GoogleChatJwtVerifier::new("123456".into());
        let result = verifier.verify("Bearer ").await;
        assert!(result.is_err());
    }

    #[test]
    fn email_claim_accepts_chat_system_account() {
        let claims = serde_json::json!({"email": "chat@system.gserviceaccount.com"});
        assert!(verify_email_claim(&claims).is_ok());
    }

    #[test]
    fn email_claim_rejects_other_google_email() {
        let claims = serde_json::json!({"email": "attacker@example.iam.gserviceaccount.com"});
        let err = verify_email_claim(&claims).unwrap_err();
        assert!(err.contains("email claim mismatch"));
    }

    #[test]
    fn email_claim_rejects_unrelated_gserviceaccount() {
        let claims = serde_json::json!({"email": "my-sa@my-project.iam.gserviceaccount.com"});
        assert!(verify_email_claim(&claims).is_err());
    }

    #[test]
    fn email_claim_rejects_missing_email() {
        let claims = serde_json::json!({"sub": "123", "iss": "accounts.google.com"});
        let err = verify_email_claim(&claims).unwrap_err();
        assert!(err.contains("missing email"));
    }

    #[test]
    fn email_claim_rejects_non_string_email() {
        let claims = serde_json::json!({"email": 12345});
        assert!(verify_email_claim(&claims).is_err());
    }

    #[test]
    fn human_user_type_not_filtered() {
        let json = make_envelope("hello", None, "HUMAN", "DM", None);
        let envelope: GoogleChatEnvelope = serde_json::from_str(&json).unwrap();
        let chat = envelope.chat.unwrap();
        let sender = chat
            .message_payload
            .as_ref()
            .and_then(|p| p.message.as_ref())
            .and_then(|m| m.sender.as_ref())
            .or(chat.user.as_ref());
        let is_bot = sender.map(|s| s.user_type == "BOT").unwrap_or(false);
        assert!(!is_bot);
    }

    // --- markdown_to_gchat tests ---

    #[test]
    fn markdown_bold_double_asterisk() {
        assert_eq!(markdown_to_gchat("hello **world**"), "hello *world*");
    }

    #[test]
    fn markdown_bold_underscore() {
        assert_eq!(markdown_to_gchat("hello __world__"), "hello *world*");
    }

    #[test]
    fn markdown_link_conversion() {
        assert_eq!(
            markdown_to_gchat("see [docs](https://example.com) here"),
            "see <https://example.com|docs> here"
        );
    }

    #[test]
    fn markdown_heading_to_bold() {
        assert_eq!(markdown_to_gchat("# Title\ntext"), "*Title*\ntext");
        assert_eq!(markdown_to_gchat("## Sub\ntext"), "*Sub*\ntext");
        assert_eq!(markdown_to_gchat("### Deep\ntext"), "*Deep*\ntext");
    }

    #[test]
    fn markdown_code_block_preserved() {
        let input = "before\n```rust\nlet **x** = 1;\n```\nafter **bold**";
        let output = markdown_to_gchat(input);
        assert!(output.contains("let **x** = 1;"));
        assert!(output.contains("after *bold*"));
    }

    #[test]
    fn markdown_inline_code_preserved() {
        assert_eq!(
            markdown_to_gchat("use `**not bold**` here **bold**"),
            "use `**not bold**` here *bold*"
        );
    }

    #[test]
    fn markdown_strikethrough() {
        assert_eq!(markdown_to_gchat("~~deleted~~"), "~deleted~");
        assert_eq!(
            markdown_to_gchat("keep ~~this~~ and ~~that~~"),
            "keep ~this~ and ~that~"
        );
    }

    #[test]
    fn markdown_italic_asterisk() {
        assert_eq!(markdown_to_gchat("*italic*"), "_italic_");
        assert_eq!(
            markdown_to_gchat("plain *one* and *two*"),
            "plain _one_ and _two_"
        );
    }

    #[test]
    fn markdown_italic_does_not_match_bold() {
        assert_eq!(markdown_to_gchat("**bold**"), "*bold*");
        assert_eq!(
            markdown_to_gchat("**bold** and *italic*"),
            "*bold* and _italic_"
        );
    }

    #[test]
    fn markdown_italic_underscore_passes_through() {
        // Google Chat italic is _text_, single underscore should pass through
        assert_eq!(markdown_to_gchat("_italic_"), "_italic_");
    }

    #[test]
    fn markdown_italic_no_match_when_unbalanced() {
        // Lone asterisks (no closing) should pass through
        assert_eq!(markdown_to_gchat("a * b"), "a * b");
        // Whitespace adjacent to asterisks should not match (avoid matching multiplication)
        assert_eq!(markdown_to_gchat("2 * 3 * 4"), "2 * 3 * 4");
    }

    #[test]
    fn markdown_empty_string() {
        assert_eq!(markdown_to_gchat(""), "");
    }

    #[test]
    fn markdown_no_conversion_needed() {
        assert_eq!(markdown_to_gchat("plain text"), "plain text");
    }

    #[test]
    fn markdown_multiple_links() {
        assert_eq!(
            markdown_to_gchat("[a](http://a.com) and [b](http://b.com)"),
            "<http://a.com|a> and <http://b.com|b>"
        );
    }

    #[test]
    fn markdown_nested_bold_in_link_text() {
        assert_eq!(
            markdown_to_gchat("[**bold link**](http://x.com)"),
            "<http://x.com|*bold link*>"
        );
    }

    #[test]
    fn parse_send_message_response_name() {
        let resp_json = r#"{"name": "spaces/SP1/messages/msg123", "text": "hello"}"#;
        let parsed: serde_json::Value = serde_json::from_str(resp_json).unwrap();
        let name = parsed.get("name").and_then(|v| v.as_str());
        assert_eq!(name, Some("spaces/SP1/messages/msg123"));
    }

    #[test]
    fn emit_delivery_response_reports_missing_adapter_failure() {
        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel::<String>(4);
        emit_delivery_response(
            &event_tx,
            &Some("req_missing_adapter".into()),
            Err("googlechat adapter is not configured".into()),
        );

        let response: GatewayResponse =
            serde_json::from_str(&event_rx.try_recv().expect("expected failure response")).unwrap();
        assert_eq!(response.request_id, "req_missing_adapter");
        assert!(!response.success);
        assert!(response.message_id.is_none());
        assert_eq!(
            response.error.as_deref(),
            Some("googlechat adapter is not configured")
        );
    }

    #[tokio::test]
    async fn handle_reply_sends_gateway_response_success() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use wiremock::matchers::{method, path_regex};

        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/spaces/.*/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"name": "spaces/TEST/messages/msg_abc"}),
            ))
            .mount(&mock_server)
            .await;

        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel::<String>(16);
        let mut adapter = GoogleChatAdapter::new(None, Some("fake-token".into()), None);
        adapter.api_base = mock_server.uri();

        let reply = GatewayReply {
            schema: "openab.gateway.reply.v1".into(),
            reply_to: "orig_msg".into(),
            platform: "googlechat".into(),
            channel: ReplyChannel {
                id: "spaces/TEST".into(),
                thread_id: None,
            },
            content: Content {
                content_type: "text".into(),
                attachments: Vec::new(),
                text: "hello".into(),
            },
            command: None,
            request_id: Some("req_123".into()),
            quote_message_id: None,
        };

        adapter.handle_reply(&reply, &event_tx).await;

        let received = event_rx.try_recv();
        assert!(received.is_ok(), "expected GatewayResponse on event_tx");
        let resp: GatewayResponse = serde_json::from_str(&received.unwrap()).unwrap();
        assert_eq!(resp.request_id, "req_123");
        assert!(resp.success);
        assert_eq!(resp.message_id, Some("spaces/TEST/messages/msg_abc".into()));
    }

    #[tokio::test]
    async fn handle_reply_sends_failure_response_on_api_error() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use wiremock::matchers::{method, path_regex};

        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/spaces/.*/messages"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&mock_server)
            .await;

        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel::<String>(16);
        let mut adapter = GoogleChatAdapter::new(None, Some("fake-token".into()), None);
        adapter.api_base = mock_server.uri();

        let reply = GatewayReply {
            schema: "openab.gateway.reply.v1".into(),
            reply_to: "orig_msg".into(),
            platform: "googlechat".into(),
            channel: ReplyChannel {
                id: "spaces/TEST".into(),
                thread_id: None,
            },
            content: Content {
                content_type: "text".into(),
                attachments: Vec::new(),
                text: "hello".into(),
            },
            command: None,
            request_id: Some("req_fail".into()),
            quote_message_id: None,
        };

        adapter.handle_reply(&reply, &event_tx).await;

        let received = event_rx.try_recv();
        assert!(received.is_ok(), "expected GatewayResponse on event_tx");
        let resp: GatewayResponse = serde_json::from_str(&received.unwrap()).unwrap();
        assert_eq!(resp.request_id, "req_fail");
        assert!(!resp.success);
        assert!(resp.message_id.is_none());
        let err = resp.error.expect("error should be set on send failure");
        assert!(err.contains("500"), "error should include status code, got: {}", err);
    }

    #[tokio::test]
    async fn handle_reply_empty_message_short_circuits() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use wiremock::matchers::{method, path_regex};

        let mock_server = MockServer::start().await;
        // Mount a mock that would fail the test if called
        Mock::given(method("POST"))
            .and(path_regex("/spaces/.*/messages"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&mock_server)
            .await;

        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel::<String>(16);
        let mut adapter = GoogleChatAdapter::new(None, Some("fake-token".into()), None);
        adapter.api_base = mock_server.uri();

        let reply = GatewayReply {
            schema: "openab.gateway.reply.v1".into(),
            reply_to: "orig_msg".into(),
            platform: "googlechat".into(),
            channel: ReplyChannel {
                id: "spaces/TEST".into(),
                thread_id: None,
            },
            content: Content {
                content_type: "text".into(),
                attachments: Vec::new(),
                text: "".into(),
            },
            command: None,
            request_id: Some("req_empty".into()),
            quote_message_id: None,
        };

        adapter.handle_reply(&reply, &event_tx).await;

        let received = event_rx.try_recv();
        assert!(received.is_ok(), "expected failure GatewayResponse for empty message");
        let resp: GatewayResponse = serde_json::from_str(&received.unwrap()).unwrap();
        assert_eq!(resp.request_id, "req_empty");
        assert!(!resp.success);
        assert_eq!(resp.error, Some("empty message".into()));
    }

    #[tokio::test]
    async fn handle_reply_multi_chunk_failure_includes_error() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use wiremock::matchers::{method, path_regex};

        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/spaces/.*/messages"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&mock_server)
            .await;

        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel::<String>(16);
        let mut adapter = GoogleChatAdapter::new(None, Some("fake-token".into()), None);
        adapter.api_base = mock_server.uri();

        let long_text = "x".repeat(5000);
        let reply = GatewayReply {
            schema: "openab.gateway.reply.v1".into(),
            reply_to: "orig_msg".into(),
            platform: "googlechat".into(),
            channel: ReplyChannel {
                id: "spaces/TEST".into(),
                thread_id: None,
            },
            content: Content {
                content_type: "text".into(),
                attachments: Vec::new(),
                text: long_text,
            },
            command: None,
            request_id: Some("req_multi_fail".into()),
            quote_message_id: None,
        };

        adapter.handle_reply(&reply, &event_tx).await;

        let received = event_rx.try_recv();
        assert!(received.is_ok(), "expected GatewayResponse");
        let resp: GatewayResponse = serde_json::from_str(&received.unwrap()).unwrap();
        assert_eq!(resp.request_id, "req_multi_fail");
        assert!(!resp.success);
        assert!(resp.message_id.is_none());
        let err = resp.error.expect("multi-chunk failure should set error");
        assert!(err.contains("500"));
    }

    #[tokio::test]
    async fn handle_reply_token_failure_sends_error_response() {
        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel::<String>(16);
        let adapter = GoogleChatAdapter::new(None, None, None);

        let reply = GatewayReply {
            schema: "openab.gateway.reply.v1".into(),
            reply_to: "orig_msg".into(),
            platform: "googlechat".into(),
            channel: ReplyChannel {
                id: "spaces/TEST".into(),
                thread_id: None,
            },
            content: Content {
                content_type: "text".into(),
                attachments: Vec::new(),
                text: "hello".into(),
            },
            command: None,
            request_id: Some("req_notoken".into()),
            quote_message_id: None,
        };

        adapter.handle_reply(&reply, &event_tx).await;

        let received = event_rx.try_recv();
        assert!(received.is_ok(), "expected failure GatewayResponse");
        let resp: GatewayResponse = serde_json::from_str(&received.unwrap()).unwrap();
        assert_eq!(resp.request_id, "req_notoken");
        assert!(!resp.success);
        assert_eq!(resp.error, Some("no credentials configured".into()));
    }

    #[tokio::test]
    async fn handle_reply_edit_message_does_not_send_response() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use wiremock::matchers::{method, path_regex};

        let mock_server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path_regex("/spaces/.*/messages/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"name": "spaces/SP/messages/msg1"}),
            ))
            .expect(1)
            .mount(&mock_server)
            .await;

        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel::<String>(16);
        let mut adapter = GoogleChatAdapter::new(None, Some("fake-token".into()), None);
        adapter.api_base = mock_server.uri();

        let reply = GatewayReply {
            schema: "openab.gateway.reply.v1".into(),
            reply_to: "spaces/SP/messages/msg1".into(),
            platform: "googlechat".into(),
            channel: ReplyChannel {
                id: "spaces/SP".into(),
                thread_id: None,
            },
            content: Content {
                content_type: "text".into(),
                attachments: Vec::new(),
                text: "updated text".into(),
            },
            command: Some("edit_message".into()),
            request_id: None,
            quote_message_id: None,
        };

        adapter.handle_reply(&reply, &event_tx).await;

        let received = event_rx.try_recv();
        assert!(received.is_err());
    }

    #[tokio::test]
    async fn handle_reply_multi_chunk_sends_gateway_response() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use wiremock::matchers::{method, path_regex};

        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/spaces/.*/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"name": "spaces/TEST/messages/first_chunk"}),
            ))
            .mount(&mock_server)
            .await;

        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel::<String>(16);
        let mut adapter = GoogleChatAdapter::new(None, Some("fake-token".into()), None);
        adapter.api_base = mock_server.uri();

        let long_text = "x".repeat(5000);
        let reply = GatewayReply {
            schema: "openab.gateway.reply.v1".into(),
            reply_to: "orig_msg".into(),
            platform: "googlechat".into(),
            channel: ReplyChannel {
                id: "spaces/TEST".into(),
                thread_id: None,
            },
            content: Content {
                content_type: "text".into(),
                attachments: Vec::new(),
                text: long_text,
            },
            command: None,
            request_id: Some("req_multi".into()),
            quote_message_id: None,
        };

        adapter.handle_reply(&reply, &event_tx).await;

        let received = event_rx.try_recv();
        assert!(received.is_ok(), "expected GatewayResponse for multi-chunk");
        let resp: GatewayResponse = serde_json::from_str(&received.unwrap()).unwrap();
        assert_eq!(resp.request_id, "req_multi");
        assert!(resp.success);
        assert_eq!(resp.message_id, Some("spaces/TEST/messages/first_chunk".into()));
    }

    #[tokio::test]
    async fn handle_reply_multi_chunk_partial_failure_reports_failure() {
        // Mixed success/failure: chunk 1 succeeds, chunk 2 fails. The direct
        // Result contract reports no overall message receipt, but the error
        // retains explicit partial-delivery context so operators know one chunk
        // already reached the space and should not blindly retry the whole turn.
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use wiremock::matchers::{method, path_regex};

        let mock_server = MockServer::start().await;
        // First request: 200 OK with message name
        Mock::given(method("POST"))
            .and(path_regex("/spaces/.*/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"name": "spaces/TEST/messages/first_chunk"}),
            ))
            .up_to_n_times(1)
            .mount(&mock_server)
            .await;
        // Subsequent requests: 500
        Mock::given(method("POST"))
            .and(path_regex("/spaces/.*/messages"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&mock_server)
            .await;

        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel::<String>(16);
        let mut adapter = GoogleChatAdapter::new(None, Some("fake-token".into()), None);
        adapter.api_base = mock_server.uri();

        let long_text = "x".repeat(5000);
        let reply = GatewayReply {
            schema: "openab.gateway.reply.v1".into(),
            reply_to: "orig_msg".into(),
            platform: "googlechat".into(),
            channel: ReplyChannel {
                id: "spaces/TEST".into(),
                thread_id: None,
            },
            content: Content {
                content_type: "text".into(),
                attachments: Vec::new(),
                text: long_text,
            },
            command: None,
            request_id: Some("req_partial".into()),
            quote_message_id: None,
        };

        adapter.handle_reply(&reply, &event_tx).await;

        let received = event_rx.try_recv();
        assert!(received.is_ok(), "expected GatewayResponse");
        let resp: GatewayResponse = serde_json::from_str(&received.unwrap()).unwrap();
        assert_eq!(resp.request_id, "req_partial");
        assert!(!resp.success, "partial failure must report success=false");
        assert!(resp.message_id.is_none(), "partial delivery is not an overall receipt");
        let err = resp.error.expect("partial failure should set error");
        assert!(err.contains("chunk 2/2"), "{err}");
        assert!(err.contains("after 1 successful chunk(s)"), "{err}");
        assert!(err.contains("500"), "{err}");
    }

    #[tokio::test]
    #[ignore = "integration: delayed local HTTP response validates partial-timeout context"]
    async fn multi_chunk_timeout_reports_successful_chunk_count() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/spaces/.*/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"name": "spaces/TEST/messages/first_chunk"}),
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex("/spaces/.*/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_millis(250))
                    .set_body_json(
                        serde_json::json!({"name": "spaces/TEST/messages/late_chunk"}),
                    ),
            )
            .mount(&server)
            .await;

        let mut adapter = GoogleChatAdapter::new(None, Some("fake-token".into()), None);
        adapter.api_base = server.uri();
        let reply = GatewayReply {
            schema: "openab.gateway.reply.v1".into(),
            reply_to: "orig".into(),
            platform: "googlechat".into(),
            channel: ReplyChannel {
                id: "spaces/TEST".into(),
                thread_id: None,
            },
            content: Content {
                content_type: "text".into(),
                attachments: vec![],
                text: "x".repeat(5000),
            },
            command: None,
            request_id: Some("req_partial_timeout".into()),
            quote_message_id: None,
        };

        let err = adapter
            .deliver_message_before(
                &reply,
                tokio::time::Instant::now() + std::time::Duration::from_millis(75),
            )
            .await
            .expect_err("second chunk must exceed the absolute deadline");
        assert!(err.contains("chunk 2/2 timed out"), "{err}");
        assert!(err.contains("after 1 successful chunk(s)"), "{err}");
    }

    // --- Attachment parsing tests ---

    fn make_attachment(
        source: &str,
        content_type: &str,
        content_name: &str,
        resource_name: Option<&str>,
    ) -> GoogleChatAttachment {
        GoogleChatAttachment {
            name: Some("spaces/SP/messages/MSG/attachments/ATT".into()),
            content_name: Some(content_name.into()),
            content_type: Some(content_type.into()),
            source: Some(source.into()),
            attachment_data_ref: resource_name.map(|rn| AttachmentDataRef {
                resource_name: Some(rn.into()),
            }),
            drive_data_ref: None,
        }
    }

    #[test]
    fn parse_attachments_image() {
        let atts = vec![make_attachment(
            "UPLOADED_CONTENT",
            "image/png",
            "photo.png",
            Some("AATT_resource"),
        )];
        let refs = parse_attachments(&atts);
        assert_eq!(refs.len(), 1);
        match &refs[0] {
            GoogleChatMediaRef::Image {
                resource_name,
                content_name,
            } => {
                assert_eq!(resource_name, "AATT_resource");
                assert_eq!(content_name, "photo.png");
            }
            other => panic!("expected Image, got {:?}", other),
        }
    }

    #[test]
    fn parse_attachments_audio() {
        let atts = vec![make_attachment(
            "UPLOADED_CONTENT",
            "audio/mp4",
            "voice.m4a",
            Some("AATT"),
        )];
        let refs = parse_attachments(&atts);
        assert!(matches!(refs[0], GoogleChatMediaRef::Audio { .. }));
    }

    #[test]
    fn parse_attachments_file() {
        let atts = vec![make_attachment(
            "UPLOADED_CONTENT",
            "text/plain",
            "notes.txt",
            Some("AATT"),
        )];
        let refs = parse_attachments(&atts);
        assert!(matches!(refs[0], GoogleChatMediaRef::File { .. }));
    }

    #[test]
    fn parse_attachments_skips_drive() {
        let atts = vec![GoogleChatAttachment {
            name: Some("spaces/SP/messages/MSG/attachments/ATT".into()),
            content_name: Some("doc".into()),
            content_type: Some("application/vnd.google-apps.document".into()),
            source: Some("DRIVE_FILE".into()),
            attachment_data_ref: None,
            drive_data_ref: Some(DriveDataRef {
                drive_file_id: Some("drive_id_123".into()),
            }),
        }];
        assert_eq!(parse_attachments(&atts).len(), 0);
    }

    #[test]
    fn parse_attachments_skips_missing_resource_name() {
        let atts = vec![make_attachment(
            "UPLOADED_CONTENT",
            "image/png",
            "photo.png",
            None,
        )];
        assert_eq!(parse_attachments(&atts).len(), 0);
    }

    #[test]
    fn media_url_preserves_slashes_and_encodes_specials() {
        let url = media_url("https://chat.googleapis.com/v1", "spaces/SP/messages/MSG/attachments/ATT");
        assert_eq!(
            url,
            "https://chat.googleapis.com/v1/media/spaces/SP/messages/MSG/attachments/ATT?alt=media"
        );
        let url2 = media_url("https://chat.googleapis.com/v1", "AATT/some+resource=name");
        assert_eq!(
            url2,
            "https://chat.googleapis.com/v1/media/AATT/some%2Bresource%3Dname?alt=media"
        );
    }

    #[tokio::test]
    async fn download_googlechat_image_resizes_and_returns_attachment() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use wiremock::matchers::{method, path_regex};

        // Generate a small valid PNG
        let img = image::RgbImage::from_pixel(10, 10, image::Rgb([255, 0, 0]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let png_bytes = buf.into_inner();

        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex("/media/.*"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(png_bytes)
                    .insert_header("content-type", "image/png"),
            )
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = download_googlechat_image(
            &client,
            "fake-token",
            &mock_server.uri(),
            "AATT_resource",
            "photo.png",
        )
        .await;
        let att = result;
        assert_eq!(att.attachment_type, "image");
        assert_eq!(att.filename, "photo.png");
        assert_eq!(att.mime_type, "image/jpeg"); // resized PNG → JPEG
        assert!(att.path.is_some()); // stored to filesystem
        assert!(att.size > 0);
    }

    #[tokio::test]
    async fn download_googlechat_file_rejects_non_text_extension() {
        let client = reqwest::Client::new();
        let result = download_googlechat_file(
            &client,
            "fake-token",
            "https://unused", // not called for non-text
            "AATT",
            "binary.exe",
            TEXT_TOTAL_CAP,
        )
        .await;
        let att = result;
        assert!(att.status.is_some(), "non-text extension must have status set");
        let reason = att.status.unwrap();
        assert!(reason.contains("unsupported format"), "got: {reason}");
    }

    #[tokio::test]
    async fn download_googlechat_file_text_extension_succeeds() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use wiremock::matchers::{method, path_regex};

        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex("/media/.*"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(b"hello world".to_vec()),
            )
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = download_googlechat_file(
            &client,
            "fake-token",
            &mock_server.uri(),
            "AATT",
            "notes.txt",
            TEXT_TOTAL_CAP,
        )
        .await;
        let att = result;
        assert_eq!(att.attachment_type, "text_file");
        assert_eq!(att.filename, "notes.txt");
        assert_eq!(att.mime_type, "text/plain");
    }

    #[tokio::test]
    async fn download_googlechat_audio_returns_attachment() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use wiremock::matchers::{method, path_regex};

        let mock_server = MockServer::start().await;
        let audio_bytes = vec![0u8; 1024];
        Mock::given(method("GET"))
            .and(path_regex("/media/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(audio_bytes.clone()))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = download_googlechat_audio(
            &client,
            "fake-token",
            &mock_server.uri(),
            "AATT",
            "voice.m4a",
            "audio/mp4",
        )
        .await;
        let att = result;
        assert_eq!(att.attachment_type, "audio");
        assert_eq!(att.filename, "voice.m4a");
        assert_eq!(att.mime_type, "audio/mp4");
        assert_eq!(att.size, 1024);
    }

    #[tokio::test]
    async fn download_googlechat_image_rejects_oversized_content_length() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use wiremock::matchers::{method, path_regex};

        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex("/media/.*"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-length", "20000000") // 20 MB > 10 MB limit
                    .set_body_bytes(vec![0u8; 100]),
            )
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = download_googlechat_image(
            &client,
            "fake-token",
            &mock_server.uri(),
            "AATT",
            "huge.png",
        )
        .await;
        let att = result;
        assert!(att.status.is_some(), "oversized image must have status set");
        let reason = att.status.unwrap();
        // Either the Content-Length check fires ("size exceeded") or the body read fails
        // ("download failed") — both are valid rejections; the key invariant is
        // that a rejected attachment is returned rather than None/silent drop.
        assert!(
            reason.contains("size exceeded") || reason.contains("download failed"),
            "got: {reason}"
        );
    }

    #[test]
    fn parses_http_endpoint_url_top_level_envelope() {
        let envelope: GoogleChatEnvelope = serde_json::from_value(serde_json::json!({
            "message": {
                "name": "spaces/AAAA/messages/BBBB",
                "text": "hello",
                "attachment": []
            },
            "user": {
                "name": "users/123",
                "displayName": "Test User",
                "type": "HUMAN"
            },
            "space": {
                "name": "spaces/AAAA",
                "type": "DM"
            }
        }))
        .unwrap();
        assert!(envelope.chat.is_none());
        assert!(envelope.message.is_some());
        assert_eq!(envelope.message.unwrap().name, "spaces/AAAA/messages/BBBB");
        assert!(envelope.user.is_some());
        assert_eq!(envelope.user.unwrap().name, "users/123");
        assert!(envelope.space.is_some());
        assert_eq!(envelope.space.unwrap().name, "spaces/AAAA");
    }

    // --- GoogleChatJwtVerifier required spec claims ---

    const TEST_JWT_KID: &str = "test-kid";
    const TEST_JWT_AUDIENCE: &str = "https://example.com/googlechat";
    const TEST_JWT_RSA_N: &str = "tM9TtgaXgB2-26pkWJze9WdqGYGxVwRylFO3NU-qToSCPk7yuUQI6_mNqqnE7NJBXcYuhWGiR4ndGA69B4uBJ3hBiIKaPYYIzCVXxGTL3QAZ73ErcdSzi5HMbCubmQrOXhD8TulgtSmqKu9hLIQPIdewyMe7xkhgJwgtSQkY_ZvxG3F-NqJ6y3LjQOFUMP63IzoG3ILoK58bs6TwtxM08U654dKBTvcF0vd-bhWsMvM36OCAzGa72y9fM7woanBrHkhabQWhZt07lQkG8fOS8RFaW6RZtlYsLhOzbqhS3CrXt0Fv2KNjGAJGxJ3faDm5ALDTHcOCFFNL3_snvbQ_KQ";
    const TEST_JWT_RSA_E: &str = "AQAB";

    async fn verifier_with_test_jwks() -> GoogleChatJwtVerifier {
        let verifier = GoogleChatJwtVerifier::new(TEST_JWT_AUDIENCE.into());
        let key = JwkKey {
            kid: Some(TEST_JWT_KID.into()),
            n: TEST_JWT_RSA_N.into(),
            e: TEST_JWT_RSA_E.into(),
            kty: "RSA".into(),
        };
        *verifier.jwks_cache.write().await = Some((vec![key], Instant::now()));
        verifier
    }

    fn sign_test_googlechat_jwt(claims: serde_json::Value) -> String {
        let pem = include_bytes!("../../testdata/lineworks_test_key.pem");
        let encoding_key = jsonwebtoken::EncodingKey::from_rsa_pem(pem).unwrap();
        let mut header = jsonwebtoken::Header::new(Algorithm::RS256);
        header.kid = Some(TEST_JWT_KID.into());
        let token = jsonwebtoken::encode(&header, &claims, &encoding_key).unwrap();
        format!("Bearer {token}")
    }

    fn test_future_exp() -> i64 {
        chrono::Utc::now().timestamp() + 3600
    }

    #[tokio::test]
    async fn jwt_accepts_valid_token_with_required_claims() {
        let verifier = verifier_with_test_jwks().await;
        let claims = serde_json::json!({
            "iss": GOOGLE_CHAT_ISSUER,
            "aud": TEST_JWT_AUDIENCE,
            "exp": test_future_exp(),
            "email": GOOGLE_CHAT_SIGNER_EMAIL,
        });
        let auth = sign_test_googlechat_jwt(claims);
        assert!(verifier.verify(&auth).await.is_ok());
    }

    #[tokio::test]
    async fn jwt_rejects_missing_iss() {
        let verifier = verifier_with_test_jwks().await;
        let claims = serde_json::json!({
            "aud": TEST_JWT_AUDIENCE,
            "exp": test_future_exp(),
            "email": GOOGLE_CHAT_SIGNER_EMAIL,
        });
        let auth = sign_test_googlechat_jwt(claims);
        assert!(verifier.verify(&auth).await.is_err());
    }

    #[tokio::test]
    async fn jwt_rejects_missing_aud() {
        let verifier = verifier_with_test_jwks().await;
        let claims = serde_json::json!({
            "iss": GOOGLE_CHAT_ISSUER,
            "exp": test_future_exp(),
            "email": GOOGLE_CHAT_SIGNER_EMAIL,
        });
        let auth = sign_test_googlechat_jwt(claims);
        assert!(verifier.verify(&auth).await.is_err());
    }

    #[tokio::test]
    async fn jwt_rejects_missing_iss_and_aud() {
        let verifier = verifier_with_test_jwks().await;
        let claims = serde_json::json!({
            "exp": test_future_exp(),
            "email": GOOGLE_CHAT_SIGNER_EMAIL,
        });
        let auth = sign_test_googlechat_jwt(claims);
        assert!(verifier.verify(&auth).await.is_err());
    }

    #[tokio::test]
    async fn jwt_rejects_wrong_iss() {
        let verifier = verifier_with_test_jwks().await;
        let claims = serde_json::json!({
            "iss": "https://wrong.example.com",
            "aud": TEST_JWT_AUDIENCE,
            "exp": test_future_exp(),
            "email": GOOGLE_CHAT_SIGNER_EMAIL,
        });
        let auth = sign_test_googlechat_jwt(claims);
        assert!(verifier.verify(&auth).await.is_err());
    }

    #[tokio::test]
    async fn jwt_rejects_wrong_aud() {
        let verifier = verifier_with_test_jwks().await;
        let claims = serde_json::json!({
            "iss": GOOGLE_CHAT_ISSUER,
            "aud": "https://wrong.example.com/googlechat",
            "exp": test_future_exp(),
            "email": GOOGLE_CHAT_SIGNER_EMAIL,
        });
        let auth = sign_test_googlechat_jwt(claims);
        assert!(verifier.verify(&auth).await.is_err());
    }

    #[tokio::test]
    async fn jwt_rejects_expired_exp() {
        let verifier = verifier_with_test_jwks().await;
        let expired = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .saturating_sub(3600);
        let claims = serde_json::json!({
            "iss": GOOGLE_CHAT_ISSUER,
            "aud": TEST_JWT_AUDIENCE,
            "exp": expired,
            "email": GOOGLE_CHAT_SIGNER_EMAIL,
        });
        let auth = sign_test_googlechat_jwt(claims);
        assert!(verifier.verify(&auth).await.is_err());
    }

    #[tokio::test]
    async fn jwt_rejects_tampered_signature() {
        let verifier = verifier_with_test_jwks().await;
        let claims = serde_json::json!({
            "iss": GOOGLE_CHAT_ISSUER,
            "aud": TEST_JWT_AUDIENCE,
            "exp": test_future_exp(),
            "email": GOOGLE_CHAT_SIGNER_EMAIL,
        });
        let auth = sign_test_googlechat_jwt(claims);
        let mut chars: Vec<char> = auth.chars().collect();
        let sig_start = auth.rfind('.').unwrap() + 1;
        let mid = sig_start + (chars.len() - sig_start) / 2;
        chars[mid] = if chars[mid] == 'A' { 'B' } else { 'A' };
        let tampered: String = chars.into_iter().collect();
        let err = verifier.verify(&tampered).await.unwrap_err();
        assert!(err.contains("InvalidSignature"), "unexpected err: {err}");
    }
}
