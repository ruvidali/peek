//! Service-account key custody and OAuth tokens. The key file is checked the way ssh checks a
//! private key, the token endpoint is a compiled-in constant, and the private key, the signed
//! assertion, and every token are `SecretString`s that no error variant carries.

use crate::config::Home;
use crate::net::{self, NetError};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use secrecy::zeroize::Zeroizing;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

/// The only place a key's signed assertion is ever sent. A key file naming another `token_uri`
/// is refused, and this constant is what peek posts to either way.
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const TOKEN_HOST: &str = "oauth2.googleapis.com";
const KEY_FILE: &str = "service-account.json";
/// A real key file is about 2.3 KB.
const MAX_KEY_FILE: u64 = 64 << 10;
const TOKEN_LIFETIME: u64 = 3600;
const REFRESH_EARLY: Duration = Duration::from_secs(300);

/// Sheets scopes only. peek never asks for Drive, since it neither lists nor searches files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    ReadOnly,
    ReadWrite,
}

impl Scope {
    pub fn url(self) -> &'static str {
        match self {
            Scope::ReadOnly => "https://www.googleapis.com/auth/spreadsheets.readonly",
            Scope::ReadWrite => "https://www.googleapis.com/auth/spreadsheets",
        }
    }

    fn slot(self) -> usize {
        match self {
            Scope::ReadOnly => 0,
            Scope::ReadWrite => 1,
        }
    }
}

/// The address users share spreadsheets with. Safe to print.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceAccountEmail(String);

impl ServiceAccountEmail {
    pub fn parse(s: &str) -> Option<Self> {
        let (name, domain) = s.split_once('@')?;
        let ok = !name.is_empty() && domain.ends_with(".gserviceaccount.com");
        ok.then(|| ServiceAccountEmail(s.to_owned()))
    }
}

impl fmt::Display for ServiceAccountEmail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `$PEEK_CREDENTIALS`, else `service-account.json` in peek's home. `GOOGLE_APPLICATION_CREDENTIALS`
/// is ignored on purpose, so a broader key set up for another tool is never picked up.
#[cfg_attr(
    test,
    expect(dead_code, reason = "the auth CLI calls this in a later commit")
)]
pub fn key_path(home: &Home) -> PathBuf {
    std::env::var_os("PEEK_CREDENTIALS")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.dir().join(KEY_FILE))
}

/// A parsed key. Only `parse` builds one, so holding one means the file was a service-account
/// key for Google's token endpoint with a usable RSA private key. `Debug` redacts the key.
#[derive(Clone, Debug)]
pub struct ServiceAccountKey {
    email: ServiceAccountEmail,
    key_id: String,
    private_key: SecretString,
}

/// Every field optional, so a missing one is reported by name rather than through serde's
/// message, which can quote the offending value.
#[derive(Deserialize)]
struct KeyFile {
    #[serde(rename = "type")]
    kind: Option<String>,
    client_email: Option<String>,
    private_key_id: Option<String>,
    private_key: Option<SecretString>,
    token_uri: Option<String>,
}

impl ServiceAccountKey {
    pub fn parse(json: &[u8]) -> Result<Self, AuthError> {
        let file: KeyFile = serde_json::from_slice(json).map_err(|e| AuthError::NotJson {
            problem: match e.classify() {
                serde_json::error::Category::Data => "a field has the wrong type",
                _ => "invalid JSON",
            },
            line: e.line(),
            column: e.column(),
        })?;
        let missing = |field| AuthError::Malformed(field);
        if file.kind.as_deref() != Some("service_account") {
            return Err(AuthError::Malformed(
                "\"type\" is not \"service_account\", so this is some other kind of credential",
            ));
        }
        let token_uri = file.token_uri.ok_or(missing("token_uri is missing"))?;
        if token_uri != TOKEN_URL {
            return Err(AuthError::TokenUri {
                found: token_uri.chars().take(80).collect(),
            });
        }
        let email = file
            .client_email
            .as_deref()
            .and_then(ServiceAccountEmail::parse)
            .ok_or(missing(
                "client_email is missing or not a service-account address",
            ))?;
        let key_id = file
            .private_key_id
            .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
            .ok_or(missing("private_key_id is missing or malformed"))?;
        let private_key = file.private_key.ok_or(missing("private_key is missing"))?;
        encoding_key(&private_key)?;
        Ok(ServiceAccountKey {
            email,
            key_id,
            private_key,
        })
    }

    pub fn email(&self) -> &ServiceAccountEmail {
        &self.email
    }

    /// Google's id for this key, as the Keys tab shows it. Not secret.
    pub fn key_id(&self) -> &str {
        &self.key_id
    }
}

fn encoding_key(pem: &SecretString) -> Result<EncodingKey, AuthError> {
    EncodingKey::from_rsa_pem(pem.expose_secret().as_bytes())
        .map_err(|_| AuthError::Malformed("private_key is not an RSA private key in PEM form"))
}

/// Reads and parses the key at `path`, refusing it unless the file and its directory are
/// owned by this user and closed to everyone else.
pub fn load(path: &Path) -> Result<ServiceAccountKey, AuthError> {
    let file = match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(AuthError::Missing {
                path: path.to_owned(),
            });
        }
        other => other.map_err(io_at(path))?,
    };
    let dir = parent(path);
    let dir_meta = fs::metadata(dir).map_err(io_at(dir))?;
    check_private(dir, Kind::Dir, dir_meta.uid(), dir_meta.mode())?;
    let meta = file.metadata().map_err(io_at(path))?;
    check_private(path, Kind::File, meta.uid(), meta.mode())?;
    ServiceAccountKey::parse(&read_capped(file, path)?)
}

/// Validates the key at `source`, proves it by minting a read token, then installs it at
/// `dest`. The copy is created at 0600 under a temporary name and renamed into place, so the
/// key is never readable by others, even briefly.
#[cfg_attr(
    test,
    expect(dead_code, reason = "the auth CLI calls this in a later commit")
)]
pub async fn import(
    source: &Path,
    dest: &Path,
    remove_source: bool,
) -> Result<ServiceAccountKey, AuthError> {
    let file = File::open(source).map_err(io_at(source))?;
    let bytes = read_capped(file, source)?;
    let key = ServiceAccountKey::parse(&bytes)?;
    TokenSource::new(key.clone(), Scope::ReadOnly)?
        .bearer(Scope::ReadOnly)
        .await?;
    install(&bytes, dest)?;
    if remove_source {
        fs::remove_file(source).map_err(io_at(source))?;
    }
    Ok(key)
}

fn install(bytes: &[u8], dest: &Path) -> Result<(), AuthError> {
    let dir = parent(dest);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(io_at(dir))?;
    let dir_meta = fs::metadata(dir).map_err(io_at(dir))?;
    check_private(dir, Kind::Dir, dir_meta.uid(), dir_meta.mode())?;
    let tmp = dir.join(format!(
        ".{KEY_FILE}.{}.{}.tmp",
        std::process::id(),
        fastrand::u32(..)
    ));
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            f.sync_all()
        })
        .and_then(|()| fs::rename(&tmp, dest));
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(io_at(dest)(e));
    }
    Ok(())
}

fn read_capped(file: File, path: &Path) -> Result<Zeroizing<Vec<u8>>, AuthError> {
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(MAX_KEY_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(io_at(path))?;
    if bytes.len() as u64 > MAX_KEY_FILE {
        return Err(AuthError::Malformed(
            "the file is far larger than a service-account key",
        ));
    }
    Ok(bytes)
}

fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> AuthError + '_ {
    move |source| AuthError::Io {
        path: path.to_owned(),
        source,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
}

/// Refuses a key file or directory that another user owns or that group or other can reach.
fn check_private(path: &Path, kind: Kind, owner: u32, mode: u32) -> Result<(), AuthError> {
    let me = rustix::process::geteuid().as_raw();
    if owner != me {
        return Err(AuthError::ForeignOwner {
            path: path.to_owned(),
            owner,
            me,
        });
    }
    if mode & 0o077 != 0 {
        return Err(AuthError::Exposed {
            path: path.to_owned(),
            kind,
            mode: mode & 0o777,
        });
    }
    Ok(())
}

/// Hands out bearer tokens no wider than the ceiling fixed at construction. Each scope is
/// minted on first use and cached in memory only, so a process that only reads never holds a
/// write token. Tokens are refreshed five minutes before Google expires them.
pub struct TokenSource {
    key: ServiceAccountKey,
    ceiling: Scope,
    http: reqwest::Client,
    slots: [Mutex<Option<Token>>; 2],
}

struct Token {
    value: SecretString,
    refresh_at: Instant,
}

impl TokenSource {
    pub fn new(key: ServiceAccountKey, ceiling: Scope) -> Result<Self, AuthError> {
        Ok(TokenSource {
            key,
            ceiling,
            http: net::client()?,
            slots: Default::default(),
        })
    }

    /// Never mints: both scopes up to the ceiling hold `token` for a day.
    #[cfg(test)]
    pub fn seeded(key: ServiceAccountKey, ceiling: Scope, token: &str) -> Self {
        let seed = |scope: Scope| {
            let allowed = scope == Scope::ReadOnly || ceiling == Scope::ReadWrite;
            Mutex::new(allowed.then(|| Token {
                value: SecretString::from(token),
                refresh_at: Instant::now() + Duration::from_secs(86_400),
            }))
        };
        TokenSource {
            key,
            ceiling,
            http: net::plain_http_client(),
            slots: [seed(Scope::ReadOnly), seed(Scope::ReadWrite)],
        }
    }

    #[cfg_attr(
        test,
        expect(dead_code, reason = "the auth CLI calls this in a later commit")
    )]
    pub fn email(&self) -> &ServiceAccountEmail {
        &self.key.email
    }

    pub async fn bearer(&self, scope: Scope) -> Result<SecretString, AuthError> {
        if scope == Scope::ReadWrite && self.ceiling == Scope::ReadOnly {
            return Err(AuthError::ScopeCeiling);
        }
        // Held across the mint, so concurrent callers wait for one token instead of each
        // minting their own.
        let mut slot = self.slots[scope.slot()].lock().await;
        if let Some(token) = slot.as_ref().filter(|t| Instant::now() < t.refresh_at) {
            return Ok(token.value.clone());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let assertion = sign(&self.key, &claims(&self.key.email, scope, now))?;
        let minted = self.exchange(&assertion).await?;
        let early = REFRESH_EARLY.min(minted.lifetime / 2);
        let value = minted.token.clone();
        *slot = Some(Token {
            value: minted.token,
            refresh_at: Instant::now() + minted.lifetime - early,
        });
        Ok(value)
    }

    async fn exchange(&self, assertion: &SecretString) -> Result<Minted, AuthError> {
        let form = [
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", assertion.expose_secret()),
        ];
        let response = self
            .http
            .post(TOKEN_URL)
            .form(&form)
            .send()
            .await
            .map_err(|e| NetError::from_reqwest(TOKEN_HOST, &e))?;
        let status = response.status().as_u16();
        let body =
            Zeroizing::new(net::read_capped(response, net::MAX_ERROR_BODY, TOKEN_HOST).await?);
        parse_token_response(status, &body)
    }
}

/// The JWT claims Google's token endpoint verifies for a service account.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Claims {
    iss: String,
    scope: String,
    aud: String,
    iat: u64,
    exp: u64,
}

fn claims(email: &ServiceAccountEmail, scope: Scope, now: u64) -> Claims {
    Claims {
        iss: email.to_string(),
        scope: scope.url().to_owned(),
        aud: TOKEN_URL.to_owned(),
        iat: now,
        exp: now + TOKEN_LIFETIME,
    }
}

/// The signed assertion is itself a credential for the next hour, so it is a secret too.
fn sign(key: &ServiceAccountKey, claims: &Claims) -> Result<SecretString, AuthError> {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(key.key_id.clone());
    jsonwebtoken::encode(&header, claims, &encoding_key(&key.private_key)?)
        .map(SecretString::from)
        .map_err(|_| AuthError::Sign)
}

#[derive(Debug)]
struct Minted {
    token: SecretString,
    lifetime: Duration,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<SecretString>,
    expires_in: Option<u64>,
    token_type: Option<String>,
    error: Option<String>,
}

fn parse_token_response(status: u16, body: &[u8]) -> Result<Minted, AuthError> {
    let parsed: Option<TokenResponse> = serde_json::from_slice(body).ok();
    if !(200..300).contains(&status) {
        let error = parsed
            .and_then(|r| r.error)
            .filter(|e| e.len() <= 40 && e.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
            .unwrap_or_default();
        return Err(AuthError::Rejected { status, error });
    }
    let response = parsed.ok_or(AuthError::BadTokenResponse)?;
    let bearer = response
        .token_type
        .is_some_and(|t| t.eq_ignore_ascii_case("bearer"));
    match (response.access_token, response.expires_in) {
        (Some(token), Some(secs)) if bearer && secs > 0 && !token.expose_secret().is_empty() => {
            Ok(Minted {
                token,
                lifetime: Duration::from_secs(secs),
            })
        }
        _ => Err(AuthError::BadTokenResponse),
    }
}

/// Wraps a path in single quotes for a command the user pastes into a shell.
fn shell_quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error(
        "no service-account key at {}. Run `peek auth guide` for the setup steps, then \
         `peek auth import <downloaded-key.json>`",
        path.display()
    )]
    Missing { path: PathBuf },
    #[error(
        "{} is owned by uid {owner}, not you (uid {me}). Run `sudo chown {me} {}`, or re-import the key",
        path.display(),
        shell_quoted(path)
    )]
    ForeignOwner { path: PathBuf, owner: u32, me: u32 },
    #[error(
        "{} is open to other users (mode {mode:o}). Run `chmod {} {}`",
        path.display(),
        if *kind == Kind::Dir { "700" } else { "600" },
        shell_quoted(path)
    )]
    Exposed {
        path: PathBuf,
        kind: Kind,
        mode: u32,
    },
    #[error(
        "not a service-account key: {problem} at line {line}, column {column}. Download a JSON \
         key from the service account's Keys tab"
    )]
    NotJson {
        problem: &'static str,
        line: usize,
        column: usize,
    },
    #[error(
        "not a usable service-account key: {0}. Download a JSON key from the service account's \
         Keys tab"
    )]
    Malformed(&'static str),
    #[error(
        "the key's token_uri is {found:?}, not {TOKEN_URL}. peek sends key assertions only to \
         Google's token endpoint"
    )]
    TokenUri { found: String },
    #[error("this process may only read, so it cannot mint a write token")]
    ScopeCeiling,
    #[error("could not sign the token request with this key; re-import it")]
    Sign,
    #[error("Google refused the key ({status}{}). {}", if error.is_empty() { String::new() } else { format!(" {error}") }, rejection_hint(error))]
    Rejected { status: u16, error: String },
    #[error("Google's token endpoint sent an unexpected response; retry in a minute")]
    BadTokenResponse,
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Net(#[from] NetError),
}

fn rejection_hint(error: &str) -> &'static str {
    match error {
        "invalid_grant" => {
            "The key was deleted or disabled, or this machine's clock is off. Check the service \
             account's Keys tab, then re-import"
        }
        "invalid_client" | "unauthorized_client" => {
            "The service account or its key no longer exists. Create a new key and re-import"
        }
        _ => "Check the service account in Cloud Console, then retry",
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use jsonwebtoken::{DecodingKey, Validation};
    use std::os::unix::fs::PermissionsExt;

    const PRIVATE_PEM: &str = include_str!("testdata/throwaway-test-key.pem");
    const PUBLIC_PEM: &str = include_str!("testdata/throwaway-test-key.pub.pem");
    const EMAIL: &str = "peek-bot@acme-prod.iam.gserviceaccount.com";

    pub fn key_json(token_uri: &str) -> String {
        serde_json::json!({
            "type": "service_account",
            "project_id": "acme-prod",
            "private_key_id": "0123abcd",
            "private_key": PRIVATE_PEM,
            "client_email": EMAIL,
            "token_uri": token_uri,
        })
        .to_string()
    }

    pub fn test_key() -> ServiceAccountKey {
        ServiceAccountKey::parse(key_json(TOKEN_URL).as_bytes()).unwrap()
    }

    #[test]
    fn a_key_parses_and_never_shows_its_private_part() {
        let key = test_key();
        assert_eq!(key.email().to_string(), EMAIL);
        assert_eq!(key.key_id(), "0123abcd");
        let debug = format!("{key:?}");
        assert!(!debug.contains("PRIVATE KEY"), "{debug}");
        assert!(debug.contains("REDACTED"), "{debug}");
    }

    #[test]
    fn a_key_for_another_token_endpoint_is_refused() {
        let err = ServiceAccountKey::parse(key_json("https://evil.example/token").as_bytes())
            .unwrap_err();
        assert!(matches!(err, AuthError::TokenUri { .. }));
        assert_eq!(
            err.to_string(),
            "the key's token_uri is \"https://evil.example/token\", not \
             https://oauth2.googleapis.com/token. peek sends key assertions only to Google's token \
             endpoint"
        );
    }

    #[test]
    fn malformed_keys_name_the_problem_without_quoting_the_file() {
        let with = |edit: &dyn Fn(&mut serde_json::Value)| {
            let mut v: serde_json::Value = serde_json::from_str(&key_json(TOKEN_URL)).unwrap();
            edit(&mut v);
            ServiceAccountKey::parse(v.to_string().as_bytes()).unwrap_err()
        };
        let cases: [(&str, AuthError); 5] = [
            (
                "other kind",
                with(&|v| v["type"] = "authorized_user".into()),
            ),
            (
                "no key",
                with(&|v| {
                    v.as_object_mut()
                        .unwrap()
                        .remove("private_key")
                        .map(drop)
                        .unwrap()
                }),
            ),
            (
                "not pem",
                with(&|v| {
                    v["private_key"] =
                        "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n".into()
                }),
            ),
            (
                "bad email",
                with(&|v| v["client_email"] = "me@gmail.com".into()),
            ),
            (
                "key in a number field",
                with(&|v| v["private_key_id"] = 5.into()),
            ),
        ];
        for (label, err) in cases {
            let text = err.to_string();
            assert!(
                matches!(err, AuthError::Malformed(_) | AuthError::NotJson { .. }),
                "{label}: {text}"
            );
            assert!(!text.contains("BEGIN"), "{label}: {text}");
        }
        let truncated = &key_json(TOKEN_URL)[..200];
        let err = ServiceAccountKey::parse(truncated.as_bytes()).unwrap_err();
        assert!(matches!(err, AuthError::NotJson { line: 1, .. }), "{err}");
        assert!(!err.to_string().contains("BEGIN"));
    }

    /// Decodes with the public half, the way Google verifies the assertion.
    #[test]
    fn the_assertion_is_an_rs256_jwt_for_googles_token_endpoint() {
        let key = test_key();
        let email = key.email().clone();
        let jwt = sign(&key, &claims(&email, Scope::ReadOnly, 1_700_000_000)).unwrap();
        let header = jsonwebtoken::decode_header(jwt.expose_secret()).unwrap();
        assert_eq!(header.alg, Algorithm::RS256);
        assert_eq!(header.kid.as_deref(), Some("0123abcd"));
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[TOKEN_URL]);
        validation.validate_exp = false;
        let decoded = jsonwebtoken::decode::<Claims>(
            jwt.expose_secret(),
            &DecodingKey::from_rsa_pem(PUBLIC_PEM.as_bytes()).unwrap(),
            &validation,
        )
        .unwrap();
        assert_eq!(
            decoded.claims,
            Claims {
                iss: EMAIL.to_owned(),
                scope: "https://www.googleapis.com/auth/spreadsheets.readonly".to_owned(),
                aud: TOKEN_URL.to_owned(),
                iat: 1_700_000_000,
                exp: 1_700_003_600,
            }
        );
        let write = claims(&email, Scope::ReadWrite, 0);
        assert_eq!(write.scope, "https://www.googleapis.com/auth/spreadsheets");
    }

    #[test]
    fn token_responses_parse_to_a_secret_and_a_lifetime() {
        let ok = br#"{"access_token":"ya29.abc","expires_in":3599,"token_type":"Bearer"}"#;
        let minted = parse_token_response(200, ok).unwrap();
        assert_eq!(minted.token.expose_secret(), "ya29.abc");
        assert_eq!(minted.lifetime, Duration::from_secs(3599));
        assert!(!format!("{minted:?}").contains("ya29"));
        for bad in [
            &br#"{"access_token":"ya29.abc","token_type":"Bearer"}"#[..],
            br#"{"access_token":"ya29.abc","expires_in":3599,"token_type":"mac"}"#,
            br#"{"access_token":"","expires_in":3599,"token_type":"Bearer"}"#,
            b"<html>",
        ] {
            assert!(
                matches!(
                    parse_token_response(200, bad),
                    Err(AuthError::BadTokenResponse)
                ),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn a_refused_key_keeps_only_googles_error_code() {
        let body = br#"{"error":"invalid_grant","error_description":"Invalid JWT Signature."}"#;
        let err = parse_token_response(400, body).unwrap_err();
        assert!(
            matches!(&err, AuthError::Rejected { status: 400, error } if error == "invalid_grant")
        );
        let text = err.to_string();
        assert!(
            text.starts_with("Google refused the key (400 invalid_grant). The key was deleted")
        );
        assert!(!text.contains("Signature"), "{text}");
        let html = parse_token_response(502, b"<html>bad gateway</html>").unwrap_err();
        assert_eq!(
            html.to_string(),
            "Google refused the key (502). Check the service account in Cloud Console, then retry"
        );
    }

    #[tokio::test]
    async fn a_read_only_source_never_mints_a_write_token() {
        let tokens = TokenSource::seeded(test_key(), Scope::ReadOnly, "t");
        assert!(matches!(
            tokens.bearer(Scope::ReadWrite).await,
            Err(AuthError::ScopeCeiling)
        ));
        assert_eq!(
            tokens
                .bearer(Scope::ReadOnly)
                .await
                .unwrap()
                .expose_secret(),
            "t"
        );
    }

    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn write_key(dir: &Path, mode: u32) -> PathBuf {
        let path = dir.join(KEY_FILE);
        fs::write(&path, key_json(TOKEN_URL)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn load_accepts_only_a_private_file_in_a_private_dir() {
        let dir = private_dir();
        let path = write_key(dir.path(), 0o600);
        assert_eq!(load(&path).unwrap().email().to_string(), EMAIL);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let err = load(&path).unwrap_err();
        assert!(matches!(
            err,
            AuthError::Exposed {
                kind: Kind::File,
                mode: 0o644,
                ..
            }
        ));
        assert_eq!(
            err.to_string(),
            format!(
                "{} is open to other users (mode 644). Run `chmod 600 '{}'`",
                path.display(),
                path.display()
            )
        );

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let err = load(&path).unwrap_err();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            err,
            AuthError::Exposed {
                kind: Kind::Dir,
                mode: 0o755,
                ..
            }
        ));
        assert!(
            err.to_string()
                .ends_with(&format!("Run `chmod 700 '{}'`", dir.path().display()))
        );
    }

    #[test]
    fn a_key_owned_by_someone_else_is_refused_with_the_fix() {
        let me = rustix::process::geteuid().as_raw();
        let path = Path::new("/keys/it's here.json");
        let err = check_private(path, Kind::File, me + 1, 0o600).unwrap_err();
        assert!(matches!(err, AuthError::ForeignOwner { .. }));
        assert!(
            err.to_string().ends_with(&format!(
                "Run `sudo chown {me} '/keys/it'\\''s here.json'`, or re-import the key"
            )),
            "{err}"
        );
        assert!(check_private(path, Kind::File, me, 0o400).is_ok());
    }

    #[test]
    fn a_missing_key_points_at_the_setup_steps() {
        let dir = private_dir();
        let err = load(&dir.path().join(KEY_FILE)).unwrap_err();
        assert!(err.to_string().contains("Run `peek auth guide`"), "{err}");
    }

    #[test]
    fn install_writes_0600_in_a_0700_dir_and_load_accepts_it() {
        let parent = private_dir();
        let dest = parent.path().join("peek").join(KEY_FILE);
        install(key_json(TOKEN_URL).as_bytes(), &dest).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
        assert_eq!((mode(&dest), mode(dest.parent().unwrap())), (0o600, 0o700));
        assert_eq!(load(&dest).unwrap().key_id(), "0123abcd");
        let leftovers = fs::read_dir(dest.parent().unwrap()).unwrap().count();
        assert_eq!(leftovers, 1, "no temporary file left behind");

        let exposed = private_dir();
        fs::set_permissions(exposed.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let err = install(b"{}", &exposed.path().join(KEY_FILE)).unwrap_err();
        fs::set_permissions(exposed.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            err,
            AuthError::Exposed {
                kind: Kind::Dir,
                ..
            }
        ));
    }
}
