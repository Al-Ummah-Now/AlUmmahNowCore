//! FFI facade for `aun_common::tenant`: which brand the app runs as, its hosts, and where its
//! files, keys and tokens belong. Every `for_tenant` / `open_for_tenant` constructor takes one.

use std::sync::Arc;

use aun_common::tenant as core;

use crate::{AunError, ShortLinkOptions, ShortLinkTarget};

/// The app's brand, from its checked copy of `brands.json`. A host is a name
/// (`videos.api.example.org`, https) or an origin (`http://127.0.0.1:8787` for local development).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TenantConfig {
    /// The tenant's ID. Al Ummah Now is `default`: its files, keys and sign-ins stay where they are.
    pub id: String,
    /// The sign-in host (the OAuth issuer).
    pub auth: String,
    /// The videos API host.
    pub api: String,
    /// The admin API host, for staff apps.
    #[uniffi(default = None)]
    pub admin_api: Option<String>,
    /// The videos site host.
    #[uniffi(default = None)]
    pub web: Option<String>,
    /// The short-link domain. `None`: the brand has no short links.
    #[uniffi(default = None)]
    pub short_links: Option<String>,
    /// Domains that are this brand's alone (`zones` in the registry): every host under one is its
    /// own, so a client may call it.
    #[uniffi(default = [])]
    pub zones: Vec<String>,
}

/// One brand. Create it once at start (or when staff switch brand) and pass it to the `for_tenant`
/// constructors. Anything of another tenant is refused with `Unauthorized`, code `wrong_tenant`.
#[derive(Debug, uniffi::Object)]
pub struct Tenant {
    pub(crate) inner: Arc<core::Tenant>,
}

#[uniffi::export]
impl Tenant {
    /// Throws `InvalidInput` for a bad ID or host.
    #[uniffi::constructor]
    pub fn new(config: TenantConfig) -> Result<Arc<Self>, AunError> {
        Ok(Arc::new(Self {
            inner: Arc::new(core::Tenant::new(core::TenantConfig {
                id: config.id,
                auth: config.auth,
                api: config.api,
                admin_api: config.admin_api,
                web: config.web,
                short_links: config.short_links,
                zones: config.zones,
            })?),
        }))
    }

    pub fn id(&self) -> String {
        self.inner.id().to_owned()
    }

    /// Whether this is `default` (Al Ummah Now), whose paths and keys have no tenant in them.
    pub fn is_default(&self) -> bool {
        self.inner.is_default()
    }

    /// The sign-in origin, e.g. for `AuthConfig.issuer`. No trailing slash.
    pub fn auth_url(&self) -> String {
        self.inner.auth_url()
    }

    /// The videos API origin, e.g. for `ApiClientConfig.base_url`.
    pub fn api_url(&self) -> String {
        self.inner.api_url()
    }

    pub fn admin_api_url(&self) -> Option<String> {
        self.inner.admin_api_url()
    }

    pub fn web_url(&self) -> Option<String> {
        self.inner.web_url()
    }

    /// Whether `url` is on one of this tenant's hosts.
    pub fn owns_url(&self, url: String) -> bool {
        self.inner.owns_url(&url)
    }

    /// Where this tenant keeps one of the app's own files or folders (caches, downloaded videos,
    /// drafts). Pass the path the app has always used: `default` gets it back unchanged, another
    /// tenant gets `<folder>/aun-tenants/<id>/<name>`. The `open_for_tenant` constructors do this
    /// themselves; a path that already went through here is accepted and not moved twice.
    pub fn path(&self, path: String) -> Result<String, AunError> {
        Ok(self.inner.path(&path)?.to_string_lossy().into_owned())
    }

    /// The same for a key in secure storage or preferences: unchanged for `default`,
    /// `aun-tenants/<id>/<key>` for another tenant.
    pub fn storage_key(&self, key: String) -> Result<String, AunError> {
        Ok(self.inner.storage_key(&key)?)
    }

    /// Throws `Unauthorized` (`wrong_tenant`) unless `token` is this tenant's. `default` also
    /// accepts a token that names no tenant; every other tenant needs the `tenant_id` claim.
    pub fn check_token(&self, token: String) -> Result<(), AunError> {
        Ok(self.inner.check_token(&token)?)
    }

    /// A short link for `target`, or `None` when the brand has no short links or the ID is invalid.
    pub fn short_link(&self, target: ShortLinkTarget, options: ShortLinkOptions) -> Option<String> {
        aun_common::short_links::short_link_url_at(
            &self.inner.short_link_origin()?,
            &target.into(),
            &options.into(),
        )
    }

    /// What a link on this brand's short domain opens; `None` for any other link.
    pub fn parse_short_link(&self, url: String) -> Option<ShortLinkTarget> {
        let url = reqwest::Url::parse(url.trim()).ok()?;
        if url.origin().ascii_serialization() != self.inner.short_link_origin()? {
            return None;
        }
        aun_common::short_links::parse_short_link_path(url.path()).map(Into::into)
    }
}
