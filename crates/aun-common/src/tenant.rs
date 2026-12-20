//! Tenants: one brand of the platform each (wiki AUN-TENANTS). The app says which tenant it runs
//! as and on which hosts; the core holds no brand. This module is the one place that decides where
//! a tenant's files and secrets live and which tokens it accepts.
//!
//! [`DEFAULT_TENANT_ID`] is the ID the servers already store for the first tenant. Its files and
//! secure-storage keys are exactly the ones used before tenants existed, so an update keeps every
//! sign-in, download and queued write. Every other tenant gets a folder and a key prefix of its own.

use std::path::{Component, Path, PathBuf};

use base64::Engine;

use crate::security::ensure_secure_url;
use crate::{Error, Result};

/// The first tenant's ID. Its storage layout has no tenant in it.
pub const DEFAULT_TENANT_ID: &str = "default";

/// The folder (and secure-storage prefix) that holds every other tenant's data.
pub const TENANTS_DIR: &str = "aun-tenants";

/// [`Error::code`] when a token, session, client or file belongs to another tenant.
pub const WRONG_TENANT: &str = "wrong_tenant";

/// What the app passes in, from its brand file. Hosts may be a host name (`videos.api.example.org`,
/// https) or an origin (`http://127.0.0.1:8787` for local development).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TenantConfig {
    pub id: String,
    pub auth: String,
    pub api: String,
    pub admin_api: Option<String>,
    pub web: Option<String>,
    pub short_links: Option<String>,
    /// Domains that are this tenant's alone: every host under one is its own.
    pub zones: Vec<String>,
}

/// A checked tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tenant {
    id: String,
    auth: url::Url,
    api: url::Url,
    admin_api: Option<url::Url>,
    web: Option<url::Url>,
    short_links: Option<url::Url>,
    zones: Vec<String>,
}

/// The error for anything that belongs to another tenant.
pub fn wrong_tenant(message: impl Into<String>) -> Error {
    Error::Unauthorized {
        code: Some(WRONG_TENANT.into()),
        message: message.into(),
    }
}

/// `[a-z][a-z0-9-]{1,30}`, the registry's rule (`packages/tenancy`). Safe as a folder name.
pub fn ensure_tenant_id(id: &str) -> Result<()> {
    let b = id.as_bytes();
    let ok = (2..=31).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-');
    if ok {
        Ok(())
    } else {
        Err(Error::invalid_input(format!(
            "tenant id {id:?} must be 2 to 31 lower-case letters, digits and dashes"
        )))
    }
}

fn parse_origin(value: &str, what: &str) -> Result<url::Url> {
    let v = value.trim();
    let full = if v.contains("://") {
        v.to_owned()
    } else {
        format!("https://{v}")
    };
    ensure_secure_url(&full)?;
    let u =
        url::Url::parse(&full).map_err(|_| Error::invalid_input(format!("tenant {what} host: {value:?}")))?;
    if u.path() != "/"
        || u.query().is_some()
        || u.fragment().is_some()
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return Err(Error::invalid_input(format!(
            "tenant {what} host must have no path: {value:?}"
        )));
    }
    Ok(u)
}

fn origin(u: &url::Url) -> String {
    u.origin().ascii_serialization()
}

impl Tenant {
    pub fn new(config: TenantConfig) -> Result<Self> {
        ensure_tenant_id(&config.id)?;
        let optional = |v: &Option<String>, what: &str| -> Result<Option<url::Url>> {
            v.as_deref().map(|v| parse_origin(v, what)).transpose()
        };
        let zones = config
            .zones
            .iter()
            .map(|z| {
                let host = parse_origin(z, "zone")?
                    .host_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                // A bare suffix such as `net` would make every site on it this tenant's.
                if !host.contains('.') || z.contains("://") || z.contains(':') {
                    return Err(Error::invalid_input(format!("tenant zone {z:?} is not a domain")));
                }
                Ok(host)
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            auth: parse_origin(&config.auth, "auth")?,
            api: parse_origin(&config.api, "api")?,
            admin_api: optional(&config.admin_api, "admin API")?,
            web: optional(&config.web, "web")?,
            short_links: optional(&config.short_links, "short-link")?,
            zones,
            id: config.id,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether files and keys are the ones used before tenants existed.
    pub fn is_default(&self) -> bool {
        self.id == DEFAULT_TENANT_ID
    }

    pub fn auth_url(&self) -> String {
        origin(&self.auth)
    }

    pub fn api_url(&self) -> String {
        origin(&self.api)
    }

    pub fn admin_api_url(&self) -> Option<String> {
        self.admin_api.as_ref().map(origin)
    }

    pub fn web_url(&self) -> Option<String> {
        self.web.as_ref().map(origin)
    }

    pub fn short_link_origin(&self) -> Option<String> {
        self.short_links.as_ref().map(origin)
    }

    /// Whether `url` is on one of this tenant's hosts. Tokens go nowhere else.
    pub fn owns_url(&self, url: &str) -> bool {
        let Ok(u) = url::Url::parse(url.trim()) else {
            return false;
        };
        if !crate::security::is_secure(&u) || !u.username().is_empty() || u.password().is_some() {
            return false;
        }
        let known = [
            Some(&self.auth),
            Some(&self.api),
            self.admin_api.as_ref(),
            self.web.as_ref(),
            self.short_links.as_ref(),
        ];
        if known.into_iter().flatten().any(|k| k.origin() == u.origin()) {
            return true;
        }
        let host = u.host_str().unwrap_or_default();
        self.zones
            .iter()
            .any(|z| host == z || host.strip_suffix(z.as_str()).is_some_and(|h| h.ends_with('.')))
    }

    /// Errors with [`WRONG_TENANT`] when `url` is not on one of this tenant's hosts.
    pub fn ensure_owns(&self, url: &str) -> Result<()> {
        if self.owns_url(url) {
            return Ok(());
        }
        Err(wrong_tenant(format!(
            "{url:?} is not a host of tenant {}",
            self.id
        )))
    }

    /// Where this tenant keeps `path`. Pass the same path for every tenant: see [`tenant_path`].
    pub fn path(&self, path: impl AsRef<Path>) -> Result<PathBuf> {
        tenant_path(&self.id, path.as_ref())
    }

    /// The secure-storage (or preferences) key for `key`: see [`tenant_key`].
    pub fn storage_key(&self, key: &str) -> Result<String> {
        tenant_key(&self.id, key)
    }

    /// Errors with [`WRONG_TENANT`] unless `token` is this tenant's: see [`check_token`].
    pub fn check_token(&self, token: &str) -> Result<()> {
        check_token(&self.id, token)
    }
}

/// `default` keeps `path` as it is. Another tenant's is moved into a folder of its own next to it:
/// `/data/uploads` → `/data/aun-tenants/<id>/uploads`. A path already in this tenant's folder is
/// returned unchanged; one in another tenant's folder is refused.
pub fn tenant_path(tenant_id: &str, path: &Path) -> Result<PathBuf> {
    ensure_tenant_id(tenant_id)?;
    let mut parts = path.components();
    while let Some(part) = parts.next() {
        // Case-insensitive: Windows and macOS file systems are.
        let is_tenants = matches!(part, Component::Normal(p) if p.eq_ignore_ascii_case(TENANTS_DIR));
        if !is_tenants {
            continue;
        }
        if tenant_id != DEFAULT_TENANT_ID
            && parts.next().is_some_and(|p| p.as_os_str() == tenant_id)
            && !parts.any(|p| p == Component::ParentDir)
        {
            return Ok(path.to_owned());
        }
        return Err(wrong_tenant(format!(
            "a path of tenant {tenant_id} points into another tenant's folder"
        )));
    }
    if tenant_id == DEFAULT_TENANT_ID {
        return Ok(path.to_owned());
    }
    let name = path
        .file_name()
        .ok_or_else(|| Error::invalid_input("path has no file or folder name".into()))?;
    Ok(path
        .parent()
        .unwrap_or(Path::new(""))
        .join(TENANTS_DIR)
        .join(tenant_id)
        .join(name))
}

/// `default` keeps `key` as it is; another tenant's is `aun-tenants/<id>/<key>`. A key already in
/// this tenant's space is returned unchanged; one in another's is refused.
pub fn tenant_key(tenant_id: &str, key: &str) -> Result<String> {
    ensure_tenant_id(tenant_id)?;
    let own = format!("{TENANTS_DIR}/{tenant_id}/");
    if tenant_id != DEFAULT_TENANT_ID && key.starts_with(&own) {
        return Ok(key.to_owned());
    }
    if key.strip_prefix(TENANTS_DIR).is_some_and(|r| r.starts_with('/')) {
        return Err(wrong_tenant(format!(
            "a key of tenant {tenant_id} is in another tenant's space"
        )));
    }
    Ok(if tenant_id == DEFAULT_TENANT_ID {
        key.to_owned()
    } else {
        format!("{own}{key}")
    })
}

/// The tenants a token names: the `tenant_id` claim, and the sign-in server's
/// `properties.tenantId`. Empty when it names none or is not a JWT.
fn token_tenants(token: &str) -> Vec<String> {
    let claims = token.split('.').nth(1).and_then(|payload| {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload.trim_end_matches('='))
            .ok()?;
        serde_json::from_slice::<serde_json::Value>(&bytes).ok()
    });
    let Some(claims) = claims else { return vec![] };
    [Some(&claims), claims.get("properties")]
        .into_iter()
        .flatten()
        .flat_map(|o| [o.get("tenant_id"), o.get("tenantId")])
        .flatten()
        .filter(|v| !v.is_null())
        // A claim that is not text can't be this tenant's
        .map(|v| v.as_str().unwrap_or("?").to_owned())
        .collect()
}

/// Errors with [`WRONG_TENANT`] when `token` belongs to another tenant. A token that names no
/// tenant is `default`'s: the ones issued before tenants existed are. The signature is not checked
/// here; the servers check it, and the tenant again, on every request.
pub fn check_token(tenant_id: &str, token: &str) -> Result<()> {
    let named = token_tenants(token);
    let ok = if named.is_empty() {
        tenant_id == DEFAULT_TENANT_ID
    } else {
        named.iter().all(|t| t == tenant_id)
    };
    if ok {
        return Ok(());
    }
    Err(wrong_tenant(match named.first() {
        Some(_) => format!("the token belongs to another tenant, not {tenant_id}"),
        None => format!("the token names no tenant; {tenant_id} needs one that does"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(payload: serde_json::Value) -> String {
        let e = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
        format!("{}.{}.sig", e(b"{}"), e(payload.to_string().as_bytes()))
    }

    fn config(id: &str, domain: &str) -> TenantConfig {
        TenantConfig {
            id: id.into(),
            auth: format!("auth.{domain}"),
            api: format!("https://api.{domain}/"),
            admin_api: Some(format!("admin.api.{domain}")),
            web: Some(format!("videos.{domain}")),
            short_links: None,
            zones: vec![domain.into()],
        }
    }

    #[test]
    fn hosts_come_from_the_config() {
        let t = Tenant::new(config("testbrand", "testbrand.test")).unwrap();
        assert_eq!(t.auth_url(), "https://auth.testbrand.test");
        assert_eq!(t.api_url(), "https://api.testbrand.test");
        assert_eq!(
            t.admin_api_url().as_deref(),
            Some("https://admin.api.testbrand.test")
        );
        assert_eq!(t.short_link_origin(), None);
        for ok in [
            "https://api.testbrand.test/api/x",
            "https://old.testbrand.test",
            "https://testbrand.test",
        ] {
            assert!(t.owns_url(ok), "{ok}");
        }
        for bad in [
            "http://api.testbrand.test",
            "https://eviltestbrand.test",
            "https://testbrand.test.evil.example",
            "https://api.other.test",
            "https://a@api.testbrand.test",
            "testbrand.test",
        ] {
            assert!(!t.owns_url(bad), "{bad}");
        }
    }

    #[test]
    fn refuses_bad_configs() {
        for id in ["", "a", "A1", "../x", "a/b", "a.b", "1a", &"a".repeat(32)] {
            assert!(Tenant::new(config(id, "testbrand.test")).is_err(), "{id}");
        }
        let with = |f: fn(&mut TenantConfig)| {
            let mut c = config("testbrand", "testbrand.test");
            f(&mut c);
            Tenant::new(c)
        };
        assert!(with(|c| c.api = String::new()).is_err());
        assert!(with(|c| c.api = "http://api.testbrand.test".into()).is_err());
        assert!(with(|c| c.api = "https://api.testbrand.test/api".into()).is_err());
        assert!(with(|c| c.zones = vec!["test".into()]).is_err());
        assert!(with(|c| c.api = "http://127.0.0.1:8787".into()).is_ok());
    }

    #[test]
    fn default_keeps_its_paths_and_keys_and_others_are_apart() {
        let p = Path::new("/data/downloads/manifest.json");
        assert_eq!(tenant_path("default", p).unwrap(), p);
        assert_eq!(tenant_path("default", Path::new("")).unwrap(), Path::new(""));
        let own = tenant_path("testbrand", p).unwrap();
        assert_eq!(
            own,
            Path::new("/data/downloads/aun-tenants/testbrand/manifest.json")
        );
        assert_eq!(tenant_path("testbrand", &own).unwrap(), own);
        for (tenant, path) in [
            ("default", own.clone()),
            ("other", own.clone()),
            ("testbrand", "/data/aun-tenants/testbrand/../other/x".into()),
            ("other", "/data/AUN-Tenants/testbrand/x".into()),
        ] {
            assert_eq!(
                tenant_path(tenant, &path).unwrap_err().code(),
                Some(WRONG_TENANT),
                "{tenant} {path:?}"
            );
        }
        assert!(tenant_path("testbrand", Path::new("/")).is_err());

        assert_eq!(
            tenant_key("default", "aun/auth/active").unwrap(),
            "aun/auth/active"
        );
        let key = tenant_key("testbrand", "aun/auth/active").unwrap();
        assert_eq!(key, "aun-tenants/testbrand/aun/auth/active");
        assert_eq!(tenant_key("testbrand", &key).unwrap(), key);
        assert!(tenant_key("default", &key).is_err());
        assert!(tenant_key("other", &key).is_err());
    }

    #[test]
    fn tokens_belong_to_one_tenant() {
        use serde_json::json;
        let old = jwt(json!({"sub": "u"}));
        let default = jwt(json!({"sub": "u", "properties": {"tenantId": "default"}}));
        let brand = jwt(json!({"sub": "u", "tenant_id": "testbrand"}));
        let mixed = jwt(json!({"tenant_id": "testbrand", "properties": {"tenantId": "default"}}));
        let odd = jwt(json!({"tenant_id": 7}));
        let nothing = jwt(json!({"tenant_id": null}));
        for (tenant, token, ok) in [
            ("default", &old, true),
            ("default", &default, true),
            ("default", &nothing, true),
            ("default", &brand, false),
            ("default", &mixed, false),
            ("default", &odd, false),
            ("testbrand", &brand, true),
            ("testbrand", &old, false),
            ("testbrand", &default, false),
            ("testbrand", &mixed, false),
            ("testbrand", &"opaque".to_owned(), false),
            ("default", &"opaque".to_owned(), true),
        ] {
            assert_eq!(check_token(tenant, token).is_ok(), ok, "{tenant} {token}");
        }
    }
}
