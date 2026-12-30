//! `AuthManager`: sign-in (browser PKCE or device code), the account list, switching, sign-out,
//! and always-fresh access tokens for `aun-api`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aun_common::platform::{Clock, SecureStorage, SystemClock};
use aun_common::tenant::Tenant;
use aun_common::{Error, Result};
use tokio_util::sync::CancellationToken;

use crate::accounts::{
    AccountInfo, AccountStore, MAX_ACCOUNTS, StoredAccount, identity_from_tokens, verify_auth_time,
};
use crate::oauth::{
    DeviceAuthorization, LoginPrompt, OAuthClient, PendingAuthorization, TokenSet, poll_until_granted,
};

/// Refresh when the access token has less than this left.
pub const REFRESH_SKEW_MS: i64 = 60_000;

/// Upper bound on the revocation call during sign-out.
pub const REVOKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Events for the app (update the account switcher, prompt to sign in again).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthEvent {
    SignedIn(AccountInfo),
    SignedOut {
        user_id: String,
    },
    ActiveChanged {
        user_id: Option<String>,
    },
    /// The refresh token was rejected; the account stays listed with `needs_reauth`.
    ReauthRequired {
        user_id: String,
    },
}

pub trait AuthListener: Send + Sync {
    fn on_event(&self, event: AuthEvent);
}

/// A device-code sign-in in progress (TVs, cars, consoles).
#[derive(Debug, Clone)]
pub struct DeviceLogin {
    pub authorization: DeviceAuthorization,
    cancel: CancellationToken,
}

impl DeviceLogin {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

struct StepUp {
    max_age_seconds: u64,
    account_id: Option<String>,
}

struct LoginAttempt {
    authorization: PendingAuthorization,
    step_up: Option<StepUp>,
}

pub struct AuthManager {
    oauth: OAuthClient,
    store: AccountStore,
    tenant: Option<Arc<Tenant>>,
    clock: Arc<dyn Clock>,
    pending: Mutex<HashMap<String, LoginAttempt>>,
    /// Serialises refreshes so concurrent API calls trigger one token request (rotation-safe).
    refresh_lock: tokio::sync::Mutex<()>,
    /// Held from reading an account to writing it back, so no write puts an older copy over a
    /// newer one. A refresh in flight takes it only when it ends (see `end_refresh`): signing in,
    /// signing out and switching never wait for the network.
    store_lock: Mutex<()>,
    listeners: Mutex<Vec<Arc<dyn AuthListener>>>,
}

impl std::fmt::Debug for AuthManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthManager")
            .field("client_id", &self.oauth.config.client_id)
            .finish()
    }
}

impl AuthManager {
    /// Sign-in for the tenant `default`. Prefer [`Self::for_tenant`].
    pub fn new(oauth: OAuthClient, storage: Arc<dyn SecureStorage>) -> Self {
        Self::with_clock(oauth, storage, Arc::new(SystemClock))
    }

    pub fn with_clock(oauth: OAuthClient, storage: Arc<dyn SecureStorage>, clock: Arc<dyn Clock>) -> Self {
        Self::build(oauth, AccountStore::new(storage), None, clock)
    }

    /// Sign-in for one tenant: its own accounts, only its own tokens, and only its own sign-in
    /// hosts (every endpoint in `oauth` must be one).
    pub fn for_tenant(
        tenant: Arc<Tenant>,
        oauth: OAuthClient,
        storage: Arc<dyn SecureStorage>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self> {
        let c = &oauth.config;
        if c.issuer.trim_end_matches('/') != tenant.auth_url() {
            return Err(aun_common::tenant::wrong_tenant(format!(
                "issuer {:?} is not the sign-in host of tenant {}",
                c.issuer,
                tenant.id()
            )));
        }
        let revocation = c.revocation_url();
        for url in [
            Some(&c.authorization_endpoint),
            Some(&c.token_endpoint),
            c.device_authorization_endpoint.as_ref(),
            Some(&revocation),
        ]
        .into_iter()
        .flatten()
        {
            tenant.ensure_owns(url)?;
        }
        let store = AccountStore::for_tenant(storage, tenant.id())?;
        Ok(Self::build(oauth, store, Some(tenant), clock))
    }

    /// The tenant given to [`Self::for_tenant`].
    pub fn tenant(&self) -> Option<&Arc<Tenant>> {
        self.tenant.as_ref()
    }

    fn build(
        oauth: OAuthClient,
        store: AccountStore,
        tenant: Option<Arc<Tenant>>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            oauth,
            store,
            tenant,
            clock,
            pending: Mutex::new(HashMap::new()),
            refresh_lock: tokio::sync::Mutex::new(()),
            store_lock: Mutex::new(()),
            listeners: Mutex::new(Vec::new()),
        }
    }

    pub fn add_listener(&self, l: Arc<dyn AuthListener>) {
        if let Ok(mut v) = self.listeners.lock() {
            v.push(l);
        }
    }

    fn emit(&self, e: AuthEvent) {
        let ls = self.listeners.lock().map(|v| v.clone()).unwrap_or_default();
        for l in ls {
            l.on_event(e.clone());
        }
    }

    /// Step 1 of browser sign-in: returns the URL to open. Keep the returned `state`.
    /// Sends no `prompt`, so a browser that is already signed in to Al Ummah Now completes
    /// without showing the form.
    pub fn begin_login(&self) -> Result<PendingAuthorization> {
        self.begin_login_with_prompt(LoginPrompt::Default)
    }

    /// [`Self::begin_login`] with an explicit `prompt`: `Silent` to re-authorize without UI
    /// (e.g. after [`AuthEvent::ReauthRequired`]), `Login` for "Add account".
    pub fn begin_login_with_prompt(&self, prompt: LoginPrompt) -> Result<PendingAuthorization> {
        self.begin_login_with_redirect(prompt, None)
    }

    /// [`Self::begin_login_with_prompt`] with a per-attempt loopback redirect
    /// (`http://127.0.0.1:{port}/…`) for desktop apps that receive the code on a local listener.
    /// `None` uses the configured redirect.
    pub fn begin_login_with_redirect(
        &self,
        prompt: LoginPrompt,
        redirect_uri: Option<&str>,
    ) -> Result<PendingAuthorization> {
        let step_up = if let LoginPrompt::StepUp { max_age_seconds } = prompt {
            Some(StepUp {
                max_age_seconds,
                account_id: self.store.active()?,
            })
        } else {
            None
        };
        let max_age = step_up.as_ref().map(|step| step.max_age_seconds.to_string());
        let mut extra: Vec<_> = prompt.as_param().map(|p| ("prompt", p)).into_iter().collect();
        extra.extend(max_age.as_deref().map(|age| ("max_age", age)));
        let p = self.oauth.authorize_with_redirect(&extra, redirect_uri)?;
        self.pending
            .lock()
            .map_err(|_| Error::Internal("poisoned".into()))?
            .insert(
                p.state.clone(),
                LoginAttempt {
                    authorization: p.clone(),
                    step_up,
                },
            );
        Ok(p)
    }

    /// Step 2: the app received the redirect (`alummahnow://auth/callback?code=…&state=…`).
    pub async fn complete_login(&self, redirect_url: &str) -> Result<AccountInfo> {
        let state = reqwest::Url::parse(redirect_url)
            .ok()
            .and_then(|u| {
                u.query_pairs()
                    .find(|(k, _)| k == "state")
                    .map(|(_, v)| v.into_owned())
            })
            .ok_or_else(|| Error::invalid_input("redirect has no state".into()))?;
        let pending = self
            .pending
            .lock()
            .map_err(|_| Error::Internal("poisoned".into()))?
            .remove(&state)
            .ok_or_else(|| Error::invalid_input("unknown or already used sign-in attempt".into()))?;
        let tokens = self
            .oauth
            .exchange_code(&pending.authorization, redirect_url, self.clock.now_ms())
            .await?;
        let info = if let Some(step_up) = pending.step_up {
            verify_auth_time(&tokens, self.clock.now_ms(), step_up.max_age_seconds)?;
            self.save_account(tokens, step_up.account_id.as_deref())?
        } else {
            self.save_account(tokens, None)?
        };
        self.emit_sign_in(&info);
        Ok(info)
    }

    /// Starts a device-code sign-in: show `user_code` and a QR of `verification_uri_complete`.
    pub async fn begin_device_login(&self) -> Result<DeviceLogin> {
        Ok(DeviceLogin {
            authorization: self.oauth.device_authorization().await?,
            cancel: CancellationToken::new(),
        })
    }

    /// Polls until the user approves (or denies, or the code expires, or `cancel()`).
    pub async fn complete_device_login(&self, login: &DeviceLogin) -> Result<AccountInfo> {
        let tokens =
            poll_until_granted(&self.oauth, &login.authorization, &*self.clock, &login.cancel).await?;
        let info = self.save_account(tokens, None)?;
        self.emit_sign_in(&info);
        Ok(info)
    }

    fn save_account(&self, tokens: TokenSet, step_up_for: Option<&str>) -> Result<AccountInfo> {
        self.store.check_tokens(&tokens)?;
        let now = self.clock.now_ms();
        let mut info = identity_from_tokens(&tokens)?;
        let _guard = self.lock_store()?;
        let existing = self.store.get(&info.user_id)?;
        if let Some(expected) = step_up_for
            && (expected != info.user_id
                || existing.is_none()
                || self.store.active()?.as_deref() != Some(expected))
        {
            return Err(Error::unauthorized(
                "step-up account does not match the active sign-in".into(),
            ));
        }
        if existing.is_none() && self.store.list()?.len() >= MAX_ACCOUNTS {
            return Err(Error::invalid_input(format!(
                "at most {MAX_ACCOUNTS} accounts per device"
            )));
        }
        info.added_at_ms = existing.as_ref().map_or(now, |e| e.info.added_at_ms);
        info.active_channel_id = existing.as_ref().and_then(|e| e.info.active_channel_id.clone());
        info.last_used_at_ms = now;
        info.needs_reauth = false;
        self.store.put(&StoredAccount {
            info: info.clone(),
            tokens,
            tenant: None, // the store writes its own
        })?;
        self.store.set_active(Some(&info.user_id))?;
        Ok(info)
    }

    fn emit_sign_in(&self, info: &AccountInfo) {
        self.emit(AuthEvent::SignedIn(info.clone()));
        self.emit(AuthEvent::ActiveChanged {
            user_id: Some(info.user_id.clone()),
        });
    }

    pub fn accounts(&self) -> Result<Vec<AccountInfo>> {
        Ok(self.store.list()?.into_iter().map(|a| a.info).collect())
    }

    pub fn active_account(&self) -> Result<Option<AccountInfo>> {
        match self.store.active()? {
            Some(id) => Ok(self.store.get(&id)?.map(|a| a.info)),
            None => Ok(None),
        }
    }

    pub fn switch_account(&self, user_id: &str) -> Result<AccountInfo> {
        let a = {
            let _g = self.lock_store()?;
            let mut a = self
                .store
                .get(user_id)?
                .ok_or_else(|| Error::not_found(format!("account {user_id}")))?;
            a.info.last_used_at_ms = self.clock.now_ms();
            self.store.put(&a)?;
            self.store.set_active(Some(user_id))?;
            a
        };
        self.emit(AuthEvent::ActiveChanged {
            user_id: Some(user_id.into()),
        });
        Ok(a.info)
    }

    /// Selects the channel the active account acts as.
    pub fn set_active_channel(&self, channel_id: Option<String>) -> Result<()> {
        let _g = self.lock_store()?;
        let id = self
            .store
            .active()?
            .ok_or_else(|| Error::unauthorized("no active account".into()))?;
        let mut a = self
            .store
            .get(&id)?
            .ok_or_else(|| Error::not_found(format!("account {id}")))?;
        a.info.active_channel_id = channel_id;
        self.store.put(&a)
    }

    /// Removes the account and its tokens from this device only. If it was active, the most
    /// recently used remaining account becomes active. Prefer [`Self::sign_out_and_revoke`], which
    /// also revokes the refresh token on the server.
    pub fn sign_out(&self, user_id: &str) -> Result<()> {
        self.sign_out_taking_refresh_token(user_id).map(|_| ())
    }

    /// Signs out on this device, then revokes the account's refresh token (RFC 7009) so a copy of
    /// it can no longer mint access tokens. The account is gone locally before the network call,
    /// and a failed or slow revocation (bounded by [`REVOKE_TIMEOUT`]) never fails sign-out.
    pub async fn sign_out_and_revoke(&self, user_id: &str) -> Result<()> {
        if let Some(rt) = self.sign_out_taking_refresh_token(user_id)? {
            self.revoke_refresh_token(&rt).await;
        }
        Ok(())
    }

    /// Best-effort revocation of a refresh token returned by
    /// [`Self::sign_out_taking_refresh_token`]: errors are logged, never returned.
    pub async fn revoke_refresh_token(&self, refresh_token: &str) {
        match tokio::time::timeout(REVOKE_TIMEOUT, self.oauth.revoke_refresh_token(refresh_token)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, "refresh token revocation failed"),
            Err(_) => tracing::warn!("refresh token revocation timed out"),
        }
    }

    /// [`Self::sign_out`], returning the removed refresh token so the caller can revoke it
    /// (e.g. on a background runtime).
    pub fn sign_out_taking_refresh_token(&self, user_id: &str) -> Result<Option<String>> {
        let was_active = self.store.active()?.as_deref() == Some(user_id);
        let refresh_token = {
            let _g = self.lock_store()?;
            let refresh_token = self.store.get(user_id)?.and_then(|a| a.tokens.refresh_token);
            self.store.remove(user_id)?;
            refresh_token
        };
        self.emit(AuthEvent::SignedOut {
            user_id: user_id.into(),
        });
        if was_active {
            let next = self.store.list()?.into_iter().next().map(|a| a.info.user_id);
            self.store.set_active(next.as_deref())?;
            self.emit(AuthEvent::ActiveChanged { user_id: next });
        }
        Ok(refresh_token)
    }

    /// A valid access token for the active account, refreshing first if it expires soon.
    pub async fn access_token(&self) -> Result<Option<String>> {
        let Some(id) = self.store.active()? else {
            return Ok(None);
        };
        self.token_for(&id, false).await
    }

    /// Forces a refresh (after a 401) for the active account.
    pub async fn force_refresh(&self) -> Result<Option<String>> {
        let Some(id) = self.store.active()? else {
            return Ok(None);
        };
        self.token_for(&id, true).await
    }

    /// A valid access token for a specific account (not necessarily the active one).
    pub async fn token_for_account(&self, user_id: &str, force_refresh: bool) -> Result<Option<String>> {
        self.token_for(user_id, force_refresh).await
    }

    async fn token_for(&self, user_id: &str, force: bool) -> Result<Option<String>> {
        let snapshot = self.store.get(user_id)?;
        let Some(a) = snapshot else { return Ok(None) };
        if a.info.needs_reauth {
            return Ok(None);
        }
        let now = self.clock.now_ms();
        if !force && !a.tokens.expires_within(now, REFRESH_SKEW_MS) {
            return Ok(Some(a.tokens.access_token));
        }
        let seen = a.tokens.access_token;
        let _g = self.refresh_lock.lock().await;
        // Another caller may have refreshed while we waited: use its token (also after a 401,
        // which was for the old token) instead of spending the rotated refresh token again.
        let Some(a) = self.store.get(user_id)? else {
            return Ok(None);
        };
        if a.info.needs_reauth {
            return Ok(None);
        }
        if a.tokens.access_token != seen {
            return Ok(Some(a.tokens.access_token));
        }
        let Some(rt) = a.tokens.refresh_token.clone() else {
            return self.end_refresh(&a, None);
        };
        match self.oauth.refresh(&rt, self.clock.now_ms()).await {
            Ok(t) if self.store.check_tokens(&t).is_err() => {
                tracing::warn!("refused a refreshed token of another tenant");
                self.end_refresh(&a, None)
            }
            Ok(t) => self.end_refresh(&a, Some(t)),
            Err(Error::Unauthorized { .. }) => self.end_refresh(&a, None),
            Err(e) => Err(e),
        }
    }

    /// Saves what a refresh gave (`None`: it was refused, the account must sign in again) and
    /// returns the token to use. Only the record the refresh started from is changed: an account
    /// signed out meanwhile stays gone, and one signed in again keeps its newer tokens.
    fn end_refresh(&self, started: &StoredAccount, refreshed: Option<TokenSet>) -> Result<Option<String>> {
        let user_id = &started.info.user_id;
        {
            let _g = self.lock_store()?;
            // The record as it is now, so a channel chosen meanwhile stays too
            let Some(mut now) = self.store.get(user_id)? else {
                return Ok(None);
            };
            if now.tokens != started.tokens {
                tracing::info!("a refresh ended after a newer sign-in, which stays");
                return Ok((!now.info.needs_reauth).then_some(now.tokens.access_token));
            }
            if let Some(tokens) = refreshed {
                now.tokens = tokens;
                self.store.put(&now)?;
                return Ok(Some(now.tokens.access_token));
            }
            now.info.needs_reauth = true;
            self.store.put(&now)?;
        }
        self.emit(AuthEvent::ReauthRequired {
            user_id: user_id.clone(),
        });
        Ok(None)
    }

    fn lock_store(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        self.store_lock
            .lock()
            .map_err(|_| Error::Internal("auth lock poisoned".into()))
    }
}

/// Tokens for one fixed account. API clients use this so an account switch elsewhere in the app
/// can never change which user a client (or its offline queue) acts as.
#[derive(Debug, Clone)]
pub struct AccountTokens {
    manager: Arc<AuthManager>,
    user_id: String,
}

impl AccountTokens {
    pub fn new(manager: Arc<AuthManager>, user_id: impl Into<String>) -> Self {
        Self {
            manager,
            user_id: user_id.into(),
        }
    }

    pub fn user_id(&self) -> &str {
        &self.user_id
    }
}

#[async_trait::async_trait]
impl aun_api::AuthProvider for AccountTokens {
    async fn access_token(&self) -> Option<String> {
        self.manager.token_for(&self.user_id, false).await.ok().flatten()
    }
    async fn refresh(&self) -> Result<Option<String>> {
        self.manager.token_for(&self.user_id, true).await
    }
}

/// Follows the *active* account. Prefer [`AccountTokens`] for API clients.
#[async_trait::async_trait]
impl aun_api::AuthProvider for AuthManager {
    async fn access_token(&self) -> Option<String> {
        AuthManager::access_token(self).await.ok().flatten()
    }
    async fn refresh(&self) -> Result<Option<String>> {
        self.force_refresh().await
    }
}
