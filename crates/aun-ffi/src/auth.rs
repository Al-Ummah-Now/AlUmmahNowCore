//! FFI facade for `aun-auth`.

use std::sync::Arc;

use crate::AunError;
use crate::api::{ApiClient, ApiClientConfig};
use crate::platform::{ForeignSecureStorage, SecureStorage};
use crate::tenant::Tenant;

/// OAuth settings for one registered public client (Epic 9.1).
#[derive(Debug, Clone, uniffi::Record)]
pub struct AuthConfig {
    /// e.g. `https://auth.qa.alummahnow.net`
    pub issuer: String,
    /// e.g. `viewer-mobile`, `viewer-tv`, `studio-desktop`
    pub client_id: String,
    /// e.g. `alummahnow://auth/callback`
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    /// Endpoints; when `None`, `{issuer}/authorize` and `{issuer}/token` are used. Prefer
    /// `auth_manager_discover` which reads them from the server.
    pub authorization_endpoint: Option<String>,
    pub token_endpoint: Option<String>,
    pub device_authorization_endpoint: Option<String>,
    /// RFC 7009 endpoint; `None` means `{issuer}/token/revoke`.
    #[uniffi(default = None)]
    pub revocation_endpoint: Option<String>,
    /// This install's stable id (the Admin apps' push-device key). Sent as `install_id` on the
    /// code exchange, so "Sign out this device" in the videos admin ends this install's sign-in.
    #[uniffi(default = None)]
    pub install_id: Option<String>,
}

/// A signed-in account (no secrets).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AccountInfo {
    pub user_id: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub active_channel_id: Option<String>,
    /// The refresh token was rejected: prompt to sign in again.
    pub needs_reauth: bool,
    pub added_at_ms: i64,
    pub last_used_at_ms: i64,
}

impl From<aun_auth::AccountInfo> for AccountInfo {
    fn from(a: aun_auth::AccountInfo) -> Self {
        Self {
            user_id: a.user_id,
            email: a.email,
            display_name: a.display_name,
            avatar_url: a.avatar_url,
            active_channel_id: a.active_channel_id,
            needs_reauth: a.needs_reauth,
            added_at_ms: a.added_at_ms,
            last_used_at_ms: a.last_used_at_ms,
        }
    }
}

/// The `prompt` sent to `/authorize`. Use `Default` for the normal sign-in path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum LoginPrompt {
    /// No `prompt`: silent when the browser is signed in, the form otherwise.
    Default,
    /// `prompt=none`: no UI; `complete_login` throws `Unauthorized` (`login_required`) when the
    /// browser has no session. Use after `ReauthRequired` before showing sign-in.
    Silent,
    /// `prompt=login`: always the form ("Add account").
    Login,
    /// `prompt=select_account`: the account chooser (explicit "Choose account" only).
    SelectAccount,
    /// `prompt=login` and `max_age`. Completion requires a recent `auth_time`.
    StepUp { max_age_seconds: u64 },
}

impl From<LoginPrompt> for aun_auth::LoginPrompt {
    fn from(p: LoginPrompt) -> Self {
        match p {
            LoginPrompt::Default => aun_auth::LoginPrompt::Default,
            LoginPrompt::Silent => aun_auth::LoginPrompt::Silent,
            LoginPrompt::Login => aun_auth::LoginPrompt::Login,
            LoginPrompt::SelectAccount => aun_auth::LoginPrompt::SelectAccount,
            LoginPrompt::StepUp { max_age_seconds } => aun_auth::LoginPrompt::StepUp { max_age_seconds },
        }
    }
}

/// Open `url` in ASWebAuthenticationSession / Custom Tabs / the system browser.
#[derive(Debug, Clone, uniffi::Record)]
pub struct LoginRequest {
    pub url: String,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AuthEvent {
    SignedIn { account: AccountInfo },
    SignedOut { user_id: String },
    ActiveChanged { user_id: Option<String> },
    ReauthRequired { user_id: String },
}

impl From<aun_auth::AuthEvent> for AuthEvent {
    fn from(e: aun_auth::AuthEvent) -> Self {
        match e {
            aun_auth::AuthEvent::SignedIn(a) => AuthEvent::SignedIn { account: a.into() },
            aun_auth::AuthEvent::SignedOut { user_id } => AuthEvent::SignedOut { user_id },
            aun_auth::AuthEvent::ActiveChanged { user_id } => AuthEvent::ActiveChanged { user_id },
            aun_auth::AuthEvent::ReauthRequired { user_id } => AuthEvent::ReauthRequired { user_id },
        }
    }
}

/// Receives account events (called on a background thread).
#[uniffi::export(with_foreign)]
pub trait AuthListener: Send + Sync {
    fn on_event(&self, event: AuthEvent);
}

struct ForeignAuthListener(Arc<dyn AuthListener>);

impl aun_auth::AuthListener for ForeignAuthListener {
    fn on_event(&self, event: aun_auth::AuthEvent) {
        self.0.on_event(event.into());
    }
}

/// A device-code sign-in (TV, car, console): show `user_code` and a QR of
/// `verification_uri_complete`, then await `AuthManager.complete_device_login`.
#[derive(Debug, uniffi::Object)]
pub struct DeviceLogin {
    inner: aun_auth::DeviceLogin,
}

#[uniffi::export]
impl DeviceLogin {
    pub fn user_code(&self) -> String {
        self.inner.authorization.user_code.clone()
    }
    pub fn verification_uri(&self) -> String {
        self.inner.authorization.verification_uri.clone()
    }
    pub fn verification_uri_complete(&self) -> Option<String> {
        self.inner.authorization.verification_uri_complete.clone()
    }
    pub fn expires_in_ms(&self) -> u64 {
        self.inner.authorization.expires_in * 1000
    }
    pub fn cancel(&self) {
        self.inner.cancel();
    }
}

/// Sign-in, accounts and tokens. One per app.
#[derive(Debug, uniffi::Object)]
pub struct AuthManager {
    inner: Arc<aun_auth::AuthManager>,
}

fn http() -> Result<reqwest::Client, AunError> {
    Ok(aun_api::http_client(&aun_api::ApiConfig::new(
        "https://localhost",
    ))?)
}

/// Builds a tenant's [`AuthManager`] from its sign-in host's
/// `/.well-known/oauth-authorization-server`. See [`AuthManager::for_tenant`].
#[uniffi::export(async_runtime = "tokio", default(install_id = None))]
pub async fn auth_manager_discover_for_tenant(
    tenant: Arc<Tenant>,
    client_id: String,
    redirect_uri: String,
    scopes: Vec<String>,
    storage: Arc<dyn SecureStorage>,
    install_id: Option<String>,
) -> Result<Arc<AuthManager>, AunError> {
    let http = http()?;
    let issuer = tenant.inner.auth_url();
    let mut cfg = aun_auth::OAuthConfig::discover(&http, &issuer, client_id, redirect_uri, scopes).await?;
    cfg.install_id = install_id;
    AuthManager::build(Some(tenant), cfg, storage)
}

/// Deprecated: use `auth_manager_discover_for_tenant`. Works for Al Ummah Now (`default`) only.
///
/// Builds an [`AuthManager`] from the issuer's `/.well-known/oauth-authorization-server`.
#[deprecated(note = "use auth_manager_discover_for_tenant")]
#[uniffi::export(async_runtime = "tokio")]
pub async fn auth_manager_discover(
    issuer: String,
    client_id: String,
    redirect_uri: String,
    scopes: Vec<String>,
    storage: Arc<dyn SecureStorage>,
) -> Result<Arc<AuthManager>, AunError> {
    let http = http()?;
    let cfg = aun_auth::OAuthConfig::discover(&http, &issuer, client_id, redirect_uri, scopes).await?;
    AuthManager::build(None, cfg, storage)
}

impl AuthManager {
    fn build(
        tenant: Option<Arc<Tenant>>,
        cfg: aun_auth::OAuthConfig,
        storage: Arc<dyn SecureStorage>,
    ) -> Result<Arc<Self>, AunError> {
        let oauth = aun_auth::OAuthClient::new(cfg, http()?);
        let storage = Arc::new(ForeignSecureStorage(storage));
        let inner = match tenant {
            Some(t) => aun_auth::AuthManager::for_tenant(
                t.inner.clone(),
                oauth,
                storage,
                Arc::new(aun_common::platform::SystemClock),
            )?,
            None => aun_auth::AuthManager::new(oauth, storage),
        };
        Ok(Arc::new(Self {
            inner: Arc::new(inner),
        }))
    }
}

impl AuthConfig {
    fn into_core(self) -> aun_auth::OAuthConfig {
        let issuer = self.issuer.trim_end_matches('/').to_owned();
        aun_auth::OAuthConfig {
            authorization_endpoint: self
                .authorization_endpoint
                .unwrap_or_else(|| format!("{issuer}/authorize")),
            token_endpoint: self.token_endpoint.unwrap_or_else(|| format!("{issuer}/token")),
            device_authorization_endpoint: self.device_authorization_endpoint,
            revocation_endpoint: self.revocation_endpoint,
            issuer,
            client_id: self.client_id,
            redirect_uri: self.redirect_uri,
            scopes: self.scopes,
            install_id: self.install_id,
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl AuthManager {
    /// Deprecated: use `for_tenant`. Works for Al Ummah Now (`default`) only, with the same stored
    /// accounts as `for_tenant` with the tenant `default`.
    #[deprecated(note = "use AuthManager::for_tenant")]
    #[uniffi::constructor]
    pub fn new(config: AuthConfig, storage: Arc<dyn SecureStorage>) -> Result<Arc<Self>, AunError> {
        Self::build(None, config.into_core(), storage)
    }

    /// Sign-in for one tenant. `config.issuer` must be `tenant.auth_url()` and every endpoint on
    /// one of the tenant's hosts. The tenant's accounts are stored apart, a token or stored session
    /// of another tenant is refused (`wrong_tenant`), and clients from `api_client` send tokens to
    /// the tenant's hosts only. Switching brand: create another manager.
    #[uniffi::constructor]
    pub fn for_tenant(
        tenant: Arc<Tenant>,
        config: AuthConfig,
        storage: Arc<dyn SecureStorage>,
    ) -> Result<Arc<Self>, AunError> {
        Self::build(Some(tenant), config.into_core(), storage)
    }

    /// The tenant this manager signs in to.
    pub fn tenant_id(&self) -> String {
        self.inner
            .tenant()
            .map_or(aun_common::tenant::DEFAULT_TENANT_ID, |t| t.id())
            .to_owned()
    }

    pub fn add_listener(&self, listener: Arc<dyn AuthListener>) {
        self.inner.add_listener(Arc::new(ForeignAuthListener(listener)));
    }

    /// Step 1 of browser sign-in.
    pub fn begin_login(&self) -> Result<LoginRequest, AunError> {
        let p = self.inner.begin_login()?;
        Ok(LoginRequest {
            url: p.url,
            state: p.state,
        })
    }

    /// Step 1 with an explicit `prompt` (`Silent` re-authorizes without UI, `Login` adds an account).
    pub fn begin_login_with_prompt(&self, prompt: LoginPrompt) -> Result<LoginRequest, AunError> {
        let p = self.inner.begin_login_with_prompt(prompt.into())?;
        Ok(LoginRequest {
            url: p.url,
            state: p.state,
        })
    }

    /// Step 1 for desktop apps that receive the code on a loopback listener (RFC 8252 §7.3):
    /// `redirect_uri` is `http://127.0.0.1:{port}/…` with the port the listener got. Pass the
    /// request the listener received, as a full URL with that same origin, to `complete_login`.
    pub fn begin_login_with_redirect(
        &self,
        prompt: LoginPrompt,
        redirect_uri: String,
    ) -> Result<LoginRequest, AunError> {
        let p = self
            .inner
            .begin_login_with_redirect(prompt.into(), Some(&redirect_uri))?;
        Ok(LoginRequest {
            url: p.url,
            state: p.state,
        })
    }

    /// Step 2: pass the full redirect URL the app received.
    pub async fn complete_login(&self, redirect_url: String) -> Result<AccountInfo, AunError> {
        Ok(self.inner.complete_login(&redirect_url).await?.into())
    }

    /// Starts a device-code sign-in. Throws `Unsupported` until the auth server ships RFC 8628.
    pub async fn begin_device_login(&self) -> Result<Arc<DeviceLogin>, AunError> {
        Ok(Arc::new(DeviceLogin {
            inner: self.inner.begin_device_login().await?,
        }))
    }

    /// Polls until approved; throws `Cancelled` if denied or cancelled.
    pub async fn complete_device_login(&self, login: Arc<DeviceLogin>) -> Result<AccountInfo, AunError> {
        Ok(self.inner.complete_device_login(&login.inner).await?.into())
    }

    pub fn accounts(&self) -> Result<Vec<AccountInfo>, AunError> {
        Ok(self.inner.accounts()?.into_iter().map(Into::into).collect())
    }

    pub fn active_account(&self) -> Result<Option<AccountInfo>, AunError> {
        Ok(self.inner.active_account()?.map(Into::into))
    }

    pub fn switch_account(&self, user_id: String) -> Result<AccountInfo, AunError> {
        Ok(self.inner.switch_account(&user_id)?.into())
    }

    pub fn set_active_channel(&self, channel_id: Option<String>) -> Result<(), AunError> {
        Ok(self.inner.set_active_channel(channel_id)?)
    }

    /// Removes the account from this device at once, then revokes its refresh token on the
    /// server in the background (best effort; a failure never undoes the sign-out). Use
    /// `sign_out_and_revoke` to wait for the revocation.
    pub fn sign_out(&self, user_id: String) -> Result<(), AunError> {
        if let Some(rt) = self.inner.sign_out_taking_refresh_token(&user_id)? {
            let inner = self.inner.clone();
            crate::runtime::background()?.spawn(async move { inner.revoke_refresh_token(&rt).await });
        }
        Ok(())
    }

    /// Signs out on this device, then waits (up to 10 s) for the server to revoke the refresh
    /// token. Never fails because of the revocation.
    pub async fn sign_out_and_revoke(&self, user_id: String) -> Result<(), AunError> {
        Ok(self.inner.sign_out_and_revoke(&user_id).await?)
    }

    /// A fresh access token for the active account (refreshes when close to expiry).
    pub async fn access_token(&self) -> Result<Option<String>, AunError> {
        Ok(self.inner.access_token().await?)
    }

    /// A valid access token for the given account, even when another account is active.
    /// Set `force_refresh` to refresh after a 401. Returns `None` if the account is missing or
    /// needs sign-in again.
    pub async fn token_for_account(
        &self,
        user_id: String,
        force_refresh: bool,
    ) -> Result<Option<String>, AunError> {
        Ok(self.inner.token_for_account(&user_id, force_refresh).await?)
    }

    /// An API client bound to one account (`user_id`, or the active account when `None`): it
    /// keeps acting as that account after an account switch, and refreshes on 401. Create a new
    /// client after switching accounts.
    pub fn api_client(
        &self,
        config: ApiClientConfig,
        user_id: Option<String>,
    ) -> Result<Arc<ApiClient>, AunError> {
        let user_id = match user_id {
            Some(u) => u,
            None => {
                self.inner
                    .active_account()?
                    .map(|a| a.user_id)
                    .ok_or_else(|| AunError::Unauthorized {
                        code: None,
                        detail: "no signed-in account".into(),
                    })?
            }
        };
        let client = ApiClient::build(self.inner.tenant().cloned(), config, None)?;
        let tokens = aun_auth::AccountTokens::new(self.inner.clone(), user_id.clone());
        Ok(Arc::new(ApiClient {
            inner: client
                .inner
                .clone()
                .with_auth(Arc::new(tokens))
                .with_account(user_id),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aun_auth::accounts::StoredAccount;
    use aun_common::platform::MemorySecureStorage;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn token_for_account_keeps_the_requested_account_across_refresh() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("refresh_token=refresh-pinned"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "refreshed-pinned", "token_type": "bearer", "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        let storage = Arc::new(MemorySecureStorage::new());
        let store = aun_auth::AccountStore::new(storage.clone());
        for user_id in ["active", "pinned"] {
            store
                .put(&StoredAccount {
                    info: aun_auth::AccountInfo {
                        user_id: user_id.into(),
                        ..Default::default()
                    },
                    tokens: aun_auth::TokenSet {
                        access_token: format!("access-{user_id}"),
                        refresh_token: Some(format!("refresh-{user_id}")),
                        id_token: None,
                        expires_at_ms: None,
                        scope: None,
                    },
                    tenant: None,
                })
                .unwrap();
        }
        store.set_active(Some("active")).unwrap();
        let issuer = server.uri();
        let oauth = aun_auth::OAuthClient::new(
            aun_auth::OAuthConfig {
                authorization_endpoint: format!("{issuer}/authorize"),
                token_endpoint: format!("{issuer}/token"),
                device_authorization_endpoint: None,
                revocation_endpoint: None,
                issuer,
                client_id: "studio".into(),
                redirect_uri: "alummahnow://auth/callback".into(),
                scopes: vec![],
                install_id: None,
            },
            http().unwrap(),
        );
        let auth = AuthManager {
            inner: Arc::new(aun_auth::AuthManager::new(oauth, storage)),
        };

        assert_eq!(
            auth.token_for_account("missing".into(), true).await.unwrap(),
            None
        );
        assert_eq!(
            auth.token_for_account("pinned".into(), false)
                .await
                .unwrap()
                .as_deref(),
            Some("access-pinned")
        );
        assert_eq!(
            auth.token_for_account("pinned".into(), true)
                .await
                .unwrap()
                .as_deref(),
            Some("refreshed-pinned")
        );
        assert_eq!(
            auth.access_token().await.unwrap().as_deref(),
            Some("access-active")
        );
        assert_eq!(auth.active_account().unwrap().unwrap().user_id, "active");
    }
}
