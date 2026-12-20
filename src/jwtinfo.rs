//! Unverified JWT payload reader for extracting non-secret account metadata.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{Map, Value};

pub const AUTH_CLAIM: &str = "https://api.openai.com/auth";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountMeta {
    pub email: Option<String>,
    pub plan: Option<String>,
    pub account_id: Option<String>,
}

/// Decode the payload segment of a JWT without verifying the signature.
pub fn decode_jwt_payload(token: &str) -> Map<String, Value> {
    let mut parts = token.split('.');
    let _header = parts.next();
    let Some(payload_b64) = parts.next() else {
        return Map::new();
    };
    let trimmed = payload_b64.trim_end_matches('=');
    let Ok(raw) = URL_SAFE_NO_PAD.decode(trimmed) else {
        return Map::new();
    };
    match serde_json::from_slice::<Value>(&raw) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn non_empty_str(val: Option<&Value>) -> Option<String> {
    let s = val?.as_str()?;
    if s.trim().is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// Extract email, plan, and account_id from a parsed auth.json object.
/// Never returns or logs raw token strings.
pub fn extract_account_meta(auth: &Value) -> AccountMeta {
    let Some(tokens) = auth.get("tokens").and_then(Value::as_object) else {
        return AccountMeta {
            email: None,
            plan: None,
            account_id: None,
        };
    };

    let id_token = tokens.get("id_token").and_then(Value::as_str).unwrap_or("");
    let id_payload = decode_jwt_payload(id_token);
    let auth_claim = id_payload
        .get(AUTH_CLAIM)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let email = non_empty_str(id_payload.get("email"));

    let mut plan = non_empty_str(auth_claim.get("chatgpt_plan_type"));
    if plan.is_none() {
        let access_token = tokens
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("");
        let acc_payload = decode_jwt_payload(access_token);
        if let Some(acc_claim) = acc_payload.get(AUTH_CLAIM).and_then(Value::as_object) {
            plan = non_empty_str(acc_claim.get("chatgpt_plan_type"));
        }
    }

    let account_id = non_empty_str(tokens.get("account_id"))
        .or_else(|| non_empty_str(auth_claim.get("chatgpt_account_id")));

    AccountMeta {
        email,
        plan,
        account_id,
    }
}

/// Mask an email address for display (e.g. `al***@example.com`) using Unicode scalar boundaries.
pub fn mask_email(email: Option<&str>) -> String {
    let Some(email) = email.filter(|s| !s.is_empty()) else {
        return "(unknown)".to_string();
    };
    let Some((local, domain)) = email.split_once('@') else {
        let chars: Vec<char> = email.chars().collect();
        return if chars.len() > 2 {
            let prefix: String = chars.into_iter().take(2).collect();
            format!("{prefix}***")
        } else {
            "***".to_string()
        };
    };
    let chars: Vec<char> = local.chars().collect();
    let keep = if chars.len() <= 2 { 1 } else { 2 };
    let prefix: String = chars.into_iter().take(keep).collect();
    format!("{prefix}***@{domain}")
}

/// Extract the numeric `exp` claim (Unix epoch seconds) from `tokens.access_token`.
/// Never returns or logs raw token strings.
pub fn access_token_exp(auth: &Value) -> Option<i64> {
    let token = auth
        .get("tokens")
        .and_then(|t| t.get("access_token"))
        .and_then(Value::as_str)?;
    let payload = decode_jwt_payload(token);
    payload
        .get("exp")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
}

/// Return true if `tokens.access_token` has at least `min_remaining_secs` left before expiry.
pub fn access_token_safe_for_live_read(auth: &Value, min_remaining_secs: i64) -> bool {
    let Some(exp) = access_token_exp(auth) else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    exp - now >= min_remaining_secs
}
