//! Who may use the service. Sign-in is outsourced to an OAuth 2.0 / OpenID
//! Connect provider through the device flow, run by the server so clients need
//! no provider configuration. Authorization is voiceapi's own: a signed-in
//! identity is mapped to a local user with a role, and voiceapi issues its own
//! session tokens.

use std::fs::File;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::store::{Store, User};

pub const USER_SESSION_DAYS: i64 = 30;
pub const DEFAULT_TOKEN_DAYS: u32 = 365;
pub const MAX_TOKEN_DAYS: u32 = 3650;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Admin,
    Reader,
}

impl Role {
    pub fn parse(s: &str) -> Option<Role> {
        match s {
            "admin" => Some(Role::Admin),
            "reader" => Some(Role::Reader),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Reader => "reader",
        }
    }
}

/// A signed-in identity as the provider vouches for it.
#[derive(Debug, PartialEq)]
pub struct Identity {
    pub issuer: String,
    pub subject: String,
    pub email: String,
}

/// An OAuth 2.0 device-flow provider whose ID tokens voiceapi accepts.
#[derive(Clone)]
pub struct Provider {
    pub name: &'static str,
    issuers: &'static [&'static str],
    device_endpoint: &'static str,
    token_endpoint: &'static str,
    client_id: String,
    client_secret: String,
}

pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_url: String,
    pub expires_in: u64,
    pub interval: u64,
}

pub enum Poll {
    Pending { slow_down: bool },
    Done(Identity),
    Denied,
    Expired,
}

impl Provider {
    pub fn google(client_id: String, client_secret: String) -> Self {
        Self {
            name: "google",
            issuers: &["https://accounts.google.com", "accounts.google.com"],
            device_endpoint: "https://oauth2.googleapis.com/device/code",
            token_endpoint: "https://oauth2.googleapis.com/token",
            client_id,
            client_secret,
        }
    }

    /// Providers configured through the environment.
    pub fn from_env() -> Vec<Provider> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let mut out = Vec::new();
        if let (Some(id), Some(secret)) = (
            var("VOICEAPI_GOOGLE_CLIENT_ID"),
            var("VOICEAPI_GOOGLE_CLIENT_SECRET"),
        ) {
            out.push(Provider::google(id, secret));
        }
        out
    }

    pub fn start(&self) -> Result<DeviceCode, String> {
        #[derive(Deserialize)]
        struct Resp {
            device_code: String,
            user_code: String,
            #[serde(alias = "verification_uri")]
            verification_url: String,
            expires_in: u64,
            #[serde(default = "default_interval")]
            interval: u64,
        }
        fn default_interval() -> u64 {
            5
        }
        let mut resp = http()
            .post(self.device_endpoint)
            .send_form([
                ("client_id", self.client_id.as_str()),
                ("scope", "openid email"),
            ])
            .map_err(|e| format!("{}: {e}", self.name))?;
        if !resp.status().is_success() {
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            return Err(format!(
                "{} refused the sign-in request: {}",
                self.name,
                body.trim()
            ));
        }
        let r: Resp = resp
            .body_mut()
            .read_json()
            .map_err(|e| format!("{}: unexpected device code response: {e}", self.name))?;
        Ok(DeviceCode {
            device_code: r.device_code,
            user_code: r.user_code,
            verification_url: r.verification_url,
            expires_in: r.expires_in,
            interval: r.interval.max(1),
        })
    }

    pub fn poll(&self, device_code: &str) -> Result<Poll, String> {
        #[derive(Deserialize)]
        struct Resp {
            id_token: Option<String>,
            error: Option<String>,
            error_description: Option<String>,
        }
        let mut resp = http()
            .post(self.token_endpoint)
            .send_form([
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("device_code", device_code),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])
            .map_err(|e| format!("{}: {e}", self.name))?;
        let r: Resp = resp
            .body_mut()
            .read_json()
            .map_err(|e| format!("{}: unexpected token response: {e}", self.name))?;
        match r.error.as_deref() {
            Some("authorization_pending") => Ok(Poll::Pending { slow_down: false }),
            Some("slow_down") => Ok(Poll::Pending { slow_down: true }),
            Some("access_denied") => Ok(Poll::Denied),
            Some("expired_token") => Ok(Poll::Expired),
            Some(other) => Err(format!(
                "{}: {other}: {}",
                self.name,
                r.error_description.unwrap_or_default()
            )),
            None => {
                let token = r
                    .id_token
                    .ok_or_else(|| format!("{}: no ID token", self.name))?;
                Ok(Poll::Done(
                    self.verify_id_token(&token, chrono::Utc::now().timestamp())?,
                ))
            }
        }
    }

    /// Check an ID token's claims. Its signature is not checked: the token
    /// comes straight from the provider's token endpoint over TLS, which OpenID
    /// Connect Core 3.1.3.7 accepts in its place.
    pub fn verify_id_token(&self, jwt: &str, now: i64) -> Result<Identity, String> {
        #[derive(Deserialize)]
        struct Claims {
            iss: String,
            aud: Value,
            exp: i64,
            sub: String,
            email: Option<String>,
            #[serde(default)]
            email_verified: Value,
        }
        let payload = jwt.split('.').nth(1).ok_or("malformed ID token")?;
        let bytes = URL_SAFE_NO_PAD
            .decode(payload.trim_end_matches('='))
            .map_err(|_| "malformed ID token")?;
        let c: Claims = serde_json::from_slice(&bytes).map_err(|_| "malformed ID token")?;

        if !self.issuers.contains(&c.iss.as_str()) {
            return Err("ID token is from another issuer".into());
        }
        let audience_ok = match &c.aud {
            Value::String(a) => *a == self.client_id,
            Value::Array(list) => list.iter().any(|a| a.as_str() == Some(&self.client_id)),
            _ => false,
        };
        if !audience_ok {
            return Err("ID token is for another client".into());
        }
        if c.exp <= now {
            return Err("ID token has expired".into());
        }
        let verified = matches!(&c.email_verified, Value::Bool(true))
            || matches!(&c.email_verified, Value::String(s) if s == "true");
        let email = c
            .email
            .filter(|_| verified)
            .ok_or("the account has no verified email")?;
        Ok(Identity {
            issuer: self.issuers[0].to_string(),
            subject: c.sub,
            email: email.to_lowercase(),
        })
    }
}

// ring rather than rustls' default aws-lc-rs, which is slow and heavy to build on
// the device. ring has no post-quantum key exchange; acceptable for these calls.
#[allow(deprecated)]
fn http() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build();
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .tls_config(tls)
        .build()
        .into()
}

/// Map a signed-in identity to a local user. A known identity is its user. An
/// unknown one is bound to the user an admin added for its email, or, for an
/// address in `admin_emails`, to a new admin. Anyone else is refused.
pub fn authorize(store: &Store, id: &Identity, admin_emails: &[String]) -> Result<User, String> {
    if let Some(user) = store.user_by_identity(&id.issuer, &id.subject)? {
        return Ok(user);
    }
    let user = match store.user_by_email(&id.email)? {
        Some(user) => {
            if store.user_has_identity(user.id, &id.issuer)? {
                return Err(format!(
                    "{} is already linked to another {} account",
                    id.email, id.issuer
                ));
            }
            user
        }
        None if admin_emails
            .iter()
            .any(|a| a.eq_ignore_ascii_case(&id.email)) =>
        {
            store.add_user(&id.email, Role::Admin)?
        }
        None => {
            return Err(format!(
                "{} is not a user of this service; ask an admin",
                id.email
            ));
        }
    };
    store.bind_identity(user.id, &id.issuer, &id.subject)?;
    Ok(user)
}

/// Comma-separated admin emails from `VOICEAPI_ADMIN_EMAILS`.
pub fn admin_emails_from_env() -> Vec<String> {
    std::env::var("VOICEAPI_ADMIN_EMAILS")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// A fresh bearer token: 256 random bits.
pub fn new_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("cannot read randomness: {e}"))?;
    Ok(format!("va_{}", hex(&bytes)))
}

/// Tokens are stored only as this hash.
pub fn token_hash(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(claims: Value) -> String {
        format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()))
    }

    fn google() -> Provider {
        Provider::google("client-1".into(), "secret".into())
    }

    fn claims() -> Value {
        serde_json::json!({
            "iss": "https://accounts.google.com",
            "aud": "client-1",
            "exp": 2000,
            "sub": "1234567890",
            "email": "Someone@Example.com",
            "email_verified": true
        })
    }

    #[test]
    fn accepts_a_valid_id_token() {
        let id = google().verify_id_token(&jwt(claims()), 1000).unwrap();
        assert_eq!(
            id,
            Identity {
                issuer: "https://accounts.google.com".into(),
                subject: "1234567890".into(),
                email: "someone@example.com".into(),
            }
        );
    }

    #[test]
    fn accepts_the_short_issuer_and_an_audience_list() {
        let mut c = claims();
        c["iss"] = "accounts.google.com".into();
        c["aud"] = serde_json::json!(["other", "client-1"]);
        let id = google().verify_id_token(&jwt(c), 1000).unwrap();
        assert_eq!(id.issuer, "https://accounts.google.com");
    }

    #[test]
    fn rejects_bad_id_tokens() {
        let p = google();
        for (field, value) in [
            ("iss", Value::from("https://evil.example")),
            ("aud", Value::from("client-2")),
            ("exp", Value::from(999)),
            ("email_verified", Value::from(false)),
        ] {
            let mut c = claims();
            c[field] = value;
            assert!(p.verify_id_token(&jwt(c), 1000).is_err(), "{field}");
        }
        assert!(p.verify_id_token("not-a-jwt", 1000).is_err());
        assert!(p.verify_id_token("a.!!!.c", 1000).is_err());
    }

    fn identity(sub: &str, email: &str) -> Identity {
        Identity {
            issuer: "https://accounts.google.com".into(),
            subject: sub.into(),
            email: email.into(),
        }
    }

    #[test]
    fn first_login_of_a_listed_admin_creates_the_admin() {
        let store = Store::open_in_memory().unwrap();
        let admins = vec!["boss@example.com".to_string()];
        let user = authorize(&store, &identity("1", "boss@example.com"), &admins).unwrap();
        assert_eq!(user.role, Role::Admin);
        let again = authorize(&store, &identity("1", "boss@example.com"), &admins).unwrap();
        assert_eq!(again.id, user.id);
    }

    #[test]
    fn unknown_people_are_refused_and_not_created() {
        let store = Store::open_in_memory().unwrap();
        assert!(authorize(&store, &identity("9", "stranger@example.com"), &[]).is_err());
        assert!(
            store
                .user_by_email("stranger@example.com")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn an_added_user_is_bound_by_subject_on_first_login() {
        let store = Store::open_in_memory().unwrap();
        let added = store.add_user("friend@example.com", Role::Reader).unwrap();
        let user = authorize(&store, &identity("42", "friend@example.com"), &[]).unwrap();
        assert_eq!(user.id, added.id);
        // The binding is by subject: the same account under a changed email is still the user.
        let renamed = authorize(&store, &identity("42", "renamed@example.com"), &[]).unwrap();
        assert_eq!(renamed.id, added.id);
        // A different account claiming the email cannot take the user over.
        assert!(authorize(&store, &identity("43", "friend@example.com"), &[]).is_err());
    }

    #[test]
    fn tokens_are_random_and_hashed() {
        let a = new_token().unwrap();
        let b = new_token().unwrap();
        assert_ne!(a, b);
        assert!(a.starts_with("va_") && a.len() == 3 + 64);
        assert_eq!(token_hash(&a).len(), 64);
        assert_ne!(token_hash(&a), a);
    }
}
