//! Multi-account storage over the OS secure store (mirrors the web `SessionManager`: up to 10
//! accounts, one active, an active channel per account).
//!
//! Layout in [`SecureStorage`]:
//! * `aun/auth/account/<user id>` → JSON [`StoredAccount`] (profile + tokens)
//! * `aun/auth/active` → the active user id
//!
//! Those are the keys of the tenant `default`. Every other tenant's are under
//! `aun-tenants/<tenant id>/` ([`aun_common::tenant::tenant_key`]).

use std::sync::Arc;

use aun_common::display_name::{NameFields, resolve_display_name};
use aun_common::platform::SecureStorage;
use aun_common::tenant::{self, DEFAULT_TENANT_ID};
use aun_common::{Error, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::oauth::TokenSet;

pub const MAX_ACCOUNTS: usize = 10;
const ACCOUNT_PREFIX: &str = "aun/auth/account/";
const ACTIVE_KEY: &str = "aun/auth/active";

/// Public profile of a signed-in account (no secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AccountInfo {
    /// The token subject (`sub`).
    pub user_id: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    /// The channel this account acts as (sent as the `channelId` header).
    pub active_channel_id: Option<String>,
    /// Set when the refresh token was rejected: the app should prompt to sign in again.
    #[serde(default)]
    pub needs_reauth: bool,
    pub added_at_ms: i64,
    pub last_used_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAccount {
    pub info: AccountInfo,
    pub tokens: TokenSet,
    /// The tenant the session belongs to. `None` is `default`, whose records stay as they were
    /// before tenants existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
}

/// Reads and writes one tenant's accounts in secure storage.
#[derive(Clone)]
pub struct AccountStore {
    storage: Arc<dyn SecureStorage>,
    tenant_id: String,
    account_prefix: String,
    active_key: String,
}

impl std::fmt::Debug for AccountStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccountStore")
    }
}

impl AccountStore {
    /// The accounts of the tenant `default`, under the keys used before tenants existed.
    pub fn new(storage: Arc<dyn SecureStorage>) -> Self {
        Self {
            storage,
            tenant_id: DEFAULT_TENANT_ID.into(),
            account_prefix: ACCOUNT_PREFIX.into(),
            active_key: ACTIVE_KEY.into(),
        }
    }

    /// The accounts of `tenant_id` only.
    pub fn for_tenant(storage: Arc<dyn SecureStorage>, tenant_id: &str) -> Result<Self> {
        Ok(Self {
            storage,
            tenant_id: tenant_id.into(),
            account_prefix: tenant::tenant_key(tenant_id, ACCOUNT_PREFIX)?,
            active_key: tenant::tenant_key(tenant_id, ACTIVE_KEY)?,
        })
    }

    fn key(&self, user_id: &str) -> String {
        format!("{}{user_id}", self.account_prefix)
    }

    /// Errors with `wrong_tenant` when a token names another tenant.
    pub fn check_tokens(&self, tokens: &TokenSet) -> Result<()> {
        tenant::check_token(&self.tenant_id, &tokens.access_token)?;
        match &tokens.id_token {
            Some(id) => tenant::check_token(&self.tenant_id, id),
            None => Ok(()),
        }
    }

    /// The stored account. A session that belongs to another tenant is refused: it reads as no
    /// account, so the person signs in again.
    pub fn get(&self, user_id: &str) -> Result<Option<StoredAccount>> {
        let Some(bytes) = self.storage.get(&self.key(user_id))? else {
            return Ok(None);
        };
        let account: StoredAccount =
            serde_json::from_slice(&bytes).map_err(|e| Error::Storage(format!("account record: {e}")))?;
        let same = account.tenant.as_deref().unwrap_or(DEFAULT_TENANT_ID) == self.tenant_id;
        if !same || self.check_tokens(&account.tokens).is_err() {
            tracing::warn!(tenant = %self.tenant_id, "refused a stored session of another tenant");
            return Ok(None);
        }
        Ok(Some(account))
    }

    /// Saves the account as this tenant's. Tokens of another tenant are refused.
    pub fn put(&self, account: &StoredAccount) -> Result<()> {
        self.check_tokens(&account.tokens)?;
        let record = StoredAccount {
            tenant: (self.tenant_id != DEFAULT_TENANT_ID).then(|| self.tenant_id.clone()),
            ..account.clone()
        };
        self.storage
            .set(&self.key(&account.info.user_id), &serde_json::to_vec(&record)?)
    }

    /// All accounts, most recently used first.
    pub fn list(&self) -> Result<Vec<StoredAccount>> {
        let mut out = Vec::new();
        for key in self.storage.list(&self.account_prefix)? {
            if let Some(id) = key.strip_prefix(&self.account_prefix)
                && let Some(a) = self.get(id)?
            {
                out.push(a);
            }
        }
        out.sort_by_key(|a| std::cmp::Reverse(a.info.last_used_at_ms));
        Ok(out)
    }

    pub fn remove(&self, user_id: &str) -> Result<()> {
        self.storage.delete(&self.key(user_id))?;
        if self.active()?.as_deref() == Some(user_id) {
            self.storage.delete(&self.active_key)?;
        }
        Ok(())
    }

    pub fn active(&self) -> Result<Option<String>> {
        Ok(self
            .storage
            .get(&self.active_key)?
            .and_then(|b| String::from_utf8(b).ok())
            .filter(|s| !s.is_empty()))
    }

    pub fn set_active(&self, user_id: Option<&str>) -> Result<()> {
        match user_id {
            Some(id) => self.storage.set(&self.active_key, id.as_bytes()),
            None => self.storage.delete(&self.active_key),
        }
    }
}

/// Claims we read from a JWT to label the account. The signature is NOT verified here: the token
/// came straight from the token endpoint over TLS and is only used to identify the account
/// locally; the API verifies every token it receives.
#[derive(Debug, Default, Deserialize)]
pub struct IdentityClaims {
    pub sub: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
    pub given_name: Option<String>,
    pub family_name: Option<String>,
    pub picture: Option<String>,
    /// OpenAuth puts the subject's properties here (`{type, properties: {id, email}}`).
    pub properties: Option<serde_json::Value>,
}

/// The account label by the platform name rule ([`aun_common::display_name`]): `name`, then
/// given + family name. No handle (handles belong to channels) and never the email: with no
/// name it is `None` and the app falls back to the email.
fn account_name(claims: &IdentityClaims, prop: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let fields = NameFields {
        display_name: claims
            .name
            .clone()
            .or_else(|| prop("displayName"))
            .or_else(|| prop("name")),
        first_name: claims.given_name.clone().or_else(|| prop("firstName")),
        last_name: claims.family_name.clone().or_else(|| prop("lastName")),
        ..Default::default()
    };
    Some(resolve_display_name(&fields, None)).filter(|n| !n.is_empty())
}

pub fn decode_claims(jwt: &str) -> Option<IdentityClaims> {
    decode_jwt_payload(jwt.split('.').nth(1)?)
}

fn decode_jwt_payload<T: serde::de::DeserializeOwned>(payload: &str) -> Option<T> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Allows for a device clock running slightly behind the token issuer.
const MAX_FUTURE_CLOCK_SKEW_SECONDS: u64 = 60;

/// Checks the freshness claim on tokens received directly from the trusted token endpoint.
pub(crate) fn verify_auth_time(tokens: &TokenSet, now_ms: i64, max_age_seconds: u64) -> Result<()> {
    #[derive(Deserialize)]
    struct AuthenticationClaims {
        auth_time: u64,
    }

    let auth_time = || {
        // OIDC supplies auth_time in the ID token. OpenAuth can issue only an access token.
        let jwt = tokens.id_token.as_deref().unwrap_or(&tokens.access_token);
        let (header, rest) = jwt.split_once('.')?;
        let (payload, signature) = rest.split_once('.')?;
        if header.is_empty() || signature.contains('.') {
            return None;
        }
        Some(decode_jwt_payload::<AuthenticationClaims>(payload)?.auth_time)
    };
    let now = u64::try_from(now_ms.div_euclid(1_000)).ok();
    if now.zip(auth_time()).is_some_and(|(now, time)| {
        let earliest = now.saturating_sub(max_age_seconds);
        let latest = now.saturating_add(MAX_FUTURE_CLOCK_SKEW_SECONDS);
        (earliest..=latest).contains(&time)
    }) {
        return Ok(());
    }
    Err(Error::Unauthorized {
        code: Some("insufficient_user_authentication".into()),
        message: "step-up requires a valid auth_time within max_age".into(),
    })
}

/// Builds the profile for a token set (id_token preferred, then the access token).
pub fn identity_from_tokens(tokens: &TokenSet) -> Result<AccountInfo> {
    let claims = tokens
        .id_token
        .as_deref()
        .and_then(decode_claims)
        .or_else(|| decode_claims(&tokens.access_token))
        .ok_or_else(|| Error::Internal("token is not a JWT; cannot identify the account".into()))?;
    let prop = |k: &str| {
        claims
            .properties
            .as_ref()
            .and_then(|p| p.get(k))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    };
    let user_id = prop("id")
        .or(claims.sub.clone())
        .ok_or_else(|| Error::Internal("token has no subject".into()))?;
    Ok(AccountInfo {
        user_id,
        email: claims.email.clone().or_else(|| prop("email")),
        display_name: account_name(&claims, &prop),
        avatar_url: claims.picture.clone(),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aun_common::platform::MemorySecureStorage;

    fn jwt(payload: serde_json::Value) -> String {
        let e = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
        format!(
            "{}.{}.sig",
            e(br#"{"alg":"none"}"#),
            e(payload.to_string().as_bytes())
        )
    }

    #[test]
    fn auth_time_allows_bounded_future_skew_with_a_strict_past_limit() {
        for (auth_time, accepted) in [
            (1_099, false), // 901 seconds old
            (1_100, true),  // exactly max_age
            (2_001, true),  // small clock skew
            (2_060, true),  // exactly the allowed skew
            (2_061, false), // beyond the allowed skew
            (2_300, false),
        ] {
            let tokens = TokenSet {
                access_token: jwt(serde_json::json!({"auth_time": auth_time})),
                refresh_token: None,
                id_token: None,
                expires_at_ms: None,
                scope: None,
            };
            assert_eq!(
                verify_auth_time(&tokens, 2_000_500, 900).is_ok(),
                accepted,
                "auth_time {auth_time}"
            );
        }
    }

    #[test]
    fn identity_from_openauth_access_token() {
        let t = TokenSet {
            access_token: jwt(
                serde_json::json!({"sub": "user:abc", "properties": {"id": "u1", "email": "a@example.com"}}),
            ),
            refresh_token: None,
            id_token: None,
            expires_at_ms: None,
            scope: None,
        };
        let i = identity_from_tokens(&t).unwrap();
        assert_eq!(i.user_id, "u1");
        assert_eq!(i.email.as_deref(), Some("a@example.com"));
        let opaque = TokenSet {
            access_token: "opaque".into(),
            ..t
        };
        assert!(identity_from_tokens(&opaque).is_err());
    }

    fn name_for(payload: serde_json::Value) -> Option<String> {
        let t = TokenSet {
            access_token: jwt(payload),
            refresh_token: None,
            id_token: None,
            expires_at_ms: None,
            scope: None,
        };
        identity_from_tokens(&t).unwrap().display_name
    }

    #[test]
    fn account_name_follows_the_display_name_rule() {
        use serde_json::json;
        assert_eq!(
            name_for(json!({"sub": "u", "name": " Sara  Ali ", "given_name": "X"})).as_deref(),
            Some("Sara Ali")
        );
        assert_eq!(
            name_for(json!({"sub": "u", "name": "  ", "given_name": "Sara", "family_name": "Ali"}))
                .as_deref(),
            Some("Sara Ali")
        );
        assert_eq!(
            name_for(json!({"sub": "u", "family_name": "علي"})).as_deref(),
            Some("علي")
        );
        assert_eq!(
            name_for(json!({"sub": "u", "properties": {"id": "u", "firstName": "Sara", "userName": "sara"}}))
                .as_deref(),
            Some("Sara")
        );
        assert_eq!(
            name_for(json!({"sub": "u", "preferred_username": "sara", "email": "s@example.com"})),
            None
        );
        // No handle (handles belong to channels) and never the email: the app decides on it.
        assert_eq!(
            name_for(json!({"sub": "u", "properties": {"id": "u", "email": "s@example.com"}})),
            None
        );
    }

    #[test]
    fn store_lists_by_recency_and_tracks_active() {
        let s = AccountStore::new(Arc::new(MemorySecureStorage::new()));
        for (id, used) in [("a", 1), ("b", 3), ("c", 2)] {
            s.put(&StoredAccount {
                info: AccountInfo {
                    user_id: id.into(),
                    last_used_at_ms: used,
                    ..Default::default()
                },
                tokens: TokenSet {
                    access_token: "t".into(),
                    refresh_token: None,
                    id_token: None,
                    expires_at_ms: None,
                    scope: None,
                },
                tenant: None,
            })
            .unwrap();
        }
        let ids: Vec<_> = s.list().unwrap().into_iter().map(|a| a.info.user_id).collect();
        assert_eq!(ids, ["b", "c", "a"]);
        s.set_active(Some("c")).unwrap();
        assert_eq!(s.active().unwrap().as_deref(), Some("c"));
        s.remove("c").unwrap();
        assert_eq!(s.active().unwrap(), None);
        assert_eq!(s.list().unwrap().len(), 2);
    }
}
