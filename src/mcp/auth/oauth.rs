//! MCP OAuth resource server. Only a trusted, operator-configured RFC 7662
//! endpoint receives tokens. Never cache verdicts or forward tokens to RustGrid.
use anyhow::{Context, Result, ensure};
use reqwest::{Url, blocking::Client, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::Read,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

const READ: &str = "rustgrid:read";
const LIMIT: u64 = 64 * 1024;

#[derive(Clone)]
pub struct OAuth {
    resource: Url,
    issuer: String,
    endpoint: Url,
    client_id: String,
    secret: Arc<Zeroizing<String>>,
    http: Client,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct Identity {
    pub issuer: String,
    pub subject: String,
    pub tenant: String,
    pub client_id: String,
}

#[derive(Debug, Eq, PartialEq)]
pub enum AuthError {
    Invalid,
    Forbidden,
    Unavailable,
}

fn https(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).context("invalid OAuth URL")?;
    ensure!(
        url.scheme() == "https"
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.query().is_none()
            && !raw.chars().any(|c| c.is_control() || c.is_whitespace()),
        "expected absolute HTTPS URL with no credentials, query or fragment"
    );
    Ok(url)
}

fn setting(name: &str) -> Result<String> {
    let key = format!("RUSTGRID_MCP_{name}");
    std::env::var(&key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .with_context(|| format!("missing {key}"))
}

impl OAuth {
    /// Build outside an async runtime. Issuer and introspection endpoint are
    /// configured independently, never derived from any incoming claim.
    pub fn from_env() -> Result<Self> {
        let resource = https(&setting("RESOURCE")?)?;
        let issuer = setting("ISSUER")?;
        https(&issuer)?;
        let endpoint = https(&setting("INTROSPECTION_URL")?)?;
        let client_id = setting("CLIENT_ID")?;
        let secret = Arc::new(Zeroizing::new(setting("CLIENT_SECRET")?));
        let http = Client::builder()
            .https_only(true)
            .redirect(Policy::none())
            .timeout(Duration::from_secs(8))
            .connect_timeout(Duration::from_secs(3))
            .build()?;
        Ok(Self {
            resource,
            issuer,
            endpoint,
            client_id,
            secret,
            http,
        })
    }
    pub fn resource(&self) -> &str {
        self.resource.as_str()
    }
    pub fn metadata_path(&self) -> String {
        format!(
            "/.well-known/oauth-protected-resource{}",
            self.resource
                .path()
                .strip_suffix('/')
                .unwrap_or(self.resource.path())
        )
    }
    pub fn metadata(&self) -> Value {
        json!({"resource":self.resource(),"authorization_servers":[self.issuer],"scopes_supported":[READ],"bearer_methods_supported":["header"]})
    }
    pub fn challenge(&self) -> String {
        format!(
            r#"Bearer resource_metadata="{}{}", scope="{READ}""#,
            self.resource.origin().ascii_serialization(),
            self.metadata_path()
        )
    }
    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self {
            resource: https("https://resource.example/mcp").unwrap(),
            issuer: "https://issuer.example".to_owned(),
            endpoint: https("https://issuer.example/check").unwrap(),
            client_id: "fixture".to_owned(),
            secret: Arc::new(Zeroizing::new(String::new())),
            http: Client::new(),
        }
    }
    pub fn verify(&self, authorization: &str) -> Result<Identity, AuthError> {
        let token = bearer(authorization)?;
        let response = self
            .http
            .post(self.endpoint.clone())
            .basic_auth(form(&self.client_id), Some(form(self.secret.as_str())))
            .header("Accept", "application/json")
            .header("Cache-Control", "no-store")
            .form(&[("token", token), ("token_type_hint", "access_token")])
            .send()
            .map_err(|_| AuthError::Unavailable)?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(AuthError::Unavailable);
        }
        let mut bytes = Zeroizing::new(Vec::new());
        response
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| AuthError::Unavailable)?;
        if bytes.len() as u64 > LIMIT {
            return Err(AuthError::Unavailable);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| AuthError::Unavailable)?
            .as_secs();
        validate(&bytes, &self.issuer, self.resource(), now)
    }
}

// RFC 6749 section 2.3.1 requires form encoding before Basic auth.
fn form(value: &str) -> String {
    use std::fmt::Write;
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b' ' => encoded.push('+'),
            b'-' | b'.' | b'_' | b'*' | b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => {
                encoded.push(char::from(byte))
            }
            _ => write!(&mut encoded, "%{byte:02X}").expect("writing to a String"),
        }
    }
    encoded
}
fn bearer(header: &str) -> Result<&str, AuthError> {
    let (scheme, token) = header.split_once(' ').ok_or(AuthError::Invalid)?;
    let raw = token.trim_end_matches('=');
    if !scheme.eq_ignore_ascii_case("bearer")
        || raw.is_empty()
        || token.len() > 8192
        || !raw
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._~+/".contains(&c))
    {
        return Err(AuthError::Invalid);
    }
    Ok(token)
}

#[derive(Deserialize)]
struct Verdict {
    active: bool,
    iss: Option<String>,
    aud: Option<Value>,
    exp: Option<u64>,
    nbf: Option<u64>,
    sub: Option<String>,
    tenant_id: Option<String>,
    client_id: Option<String>,
    scope: Option<String>,
    token_type: Option<String>,
}
fn required(s: Option<String>) -> Result<String, AuthError> {
    s.filter(|v| {
        !v.is_empty() && v.len() <= 512 && !v.chars().any(|c| c.is_control() || c.is_whitespace())
    })
    .ok_or(AuthError::Invalid)
}
pub(crate) fn validate(
    bytes: &[u8],
    issuer: &str,
    resource: &str,
    now: u64,
) -> Result<Identity, AuthError> {
    let v: Verdict = serde_json::from_slice(bytes).map_err(|_| AuthError::Unavailable)?;
    let audience = match v.aud {
        Some(Value::String(s)) => s == resource,
        Some(Value::Array(a)) => a.iter().all(Value::is_string) && a.iter().any(|x| x == resource),
        _ => false,
    };
    if !v.active
        || v.iss.as_deref() != Some(issuer)
        || !audience
        || v.exp.unwrap_or(0) <= now
        || v.nbf.is_some_and(|t| t > now)
        || !v
            .token_type
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("Bearer"))
    {
        return Err(AuthError::Invalid);
    }
    let identity = Identity {
        issuer: issuer.to_owned(),
        subject: required(v.sub)?,
        tenant: required(v.tenant_id)?,
        client_id: required(v.client_id)?,
    };
    if !v
        .scope
        .as_deref()
        .is_some_and(|s| s.split(' ').any(|v| v == READ))
    {
        return Err(AuthError::Forbidden);
    }
    Ok(identity)
}

#[cfg(test)]
mod tests {
    use super::*;
    const ISS: &str = "https://issuer.example";
    const AUD: &str = "https://resource.example/mcp";
    fn claims() -> Value {
        json!({"active":true,"iss":ISS,"aud":[AUD],"exp":101,"nbf":100,"sub":"alice","client_id":"client","tenant_id":"tenant","token_type":"Bearer","scope":"basic rustgrid:read"})
    }
    fn check(v: Value) -> Result<Identity, AuthError> {
        validate(v.to_string().as_bytes(), ISS, AUD, 100)
    }
    #[test]
    fn checks_expiry_audience_issuer_and_session_binding() {
        let accepted = check(claims()).unwrap();
        let mut v = claims();
        v["aud"] = json!(AUD);
        assert_eq!(accepted, check(v).unwrap());
        for key in ["tenant_id", "sub", "client_id"] {
            let mut other = claims();
            other[key] = json!("other");
            assert_ne!(accepted, check(other).unwrap());
        }
        for (k, v) in [
            ("active", json!(false)),
            ("exp", json!(100)),
            ("nbf", json!(101)),
            ("iss", json!("https://other.example")),
            ("aud", json!([ISS])),
            ("token_type", json!("refresh_token")),
            ("tenant_id", json!(" ")),
            ("sub", Value::Null),
            ("client_id", json!("")),
        ] {
            let mut other = claims();
            other[k] = v;
            assert_eq!(check(other), Err(AuthError::Invalid), "{k}");
        }
        assert_eq!(check(json!({"active":false})), Err(AuthError::Invalid));
        assert_eq!(check(json!({})), Err(AuthError::Unavailable));
    }
    #[test]
    fn revoked_token_is_denied_even_with_valid_claims() {
        // RFC 7662 reports a revoked token as inactive; nothing is cached.
        let mut v = claims();
        v["active"] = json!(false);
        v["exp"] = json!(u64::MAX);
        assert_eq!(check(v), Err(AuthError::Invalid));
    }
    #[test]
    fn scope_is_an_exact_grant() {
        for scope in [
            Value::Null,
            json!("rustgrid:read_all"),
            json!("rustgrid:write"),
        ] {
            let mut v = claims();
            v["scope"] = scope;
            assert_eq!(check(v), Err(AuthError::Forbidden));
        }
    }
    #[test]
    fn rejects_ambiguous_headers_and_insecure_urls() {
        assert_eq!(bearer("bearer a.b_c+/=="), Ok("a.b_c+/=="));
        for bad in [
            "Basic xyz",
            "Bearer a b",
            "Bearer a,b",
            "Bearer a\r\n",
            "Bearer ===",
            "Bearer a=b",
        ] {
            assert_eq!(bearer(bad), Err(AuthError::Invalid));
        }
        for bad in [
            "http://localhost",
            "https://user@example.com",
            "https://host/?query",
            "https://host/#part",
        ] {
            assert!(https(bad).is_err());
        }
        assert_eq!(form("a:b+ %"), "a%3Ab%2B+%25");
    }
    #[test]
    fn discovery_uses_resource_origin_and_path() {
        let oauth = OAuth::fixture();
        assert_eq!(oauth.metadata()["resource"], AUD);
        assert_eq!(oauth.metadata()["authorization_servers"], json!([ISS]));
        assert_eq!(
            oauth.challenge(),
            r#"Bearer resource_metadata="https://resource.example/.well-known/oauth-protected-resource/mcp", scope="rustgrid:read""#
        );
        assert_eq!(oauth.verify(""), Err(AuthError::Invalid));
    }
}
