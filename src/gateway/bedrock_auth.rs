//! How the Bedrock gateways authenticate: `CreatesBedrockClient`, with the AWS SDK's Signature
//! Version 4 signing, its static and shared-file credentials, and its `AssumeRole` credential
//! provider written out.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::error::AiError;
use crate::lab::Provider;

/// AWS credentials: an access key, its secret, and the session token of temporary ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    /// When temporary credentials expire, as a Unix timestamp.
    pub expires: Option<i64>,
}

impl Credentials {
    /// `Credentials::isExpired()`.
    fn is_expired(&self) -> bool {
        self.expires.is_some_and(|expires| now_seconds() >= expires)
    }
}

/// How a request is authenticated: `resolveAuthConfig()`.
#[derive(Debug, Clone)]
pub(crate) enum Auth {
    /// The `key` option (`AWS_BEARER_TOKEN_BEDROCK`), sent as a bearer token.
    Bearer(String),
    /// Signed with Signature Version 4.
    Signed(Credentials),
    /// `'credentials' => false`: the default chain is disabled and no keys are configured, so
    /// the request goes unsigned.
    Anonymous,
}

/// The region: `bedrockRegion()`, `us-east-1` unless configured.
pub(crate) fn region(provider: &Provider) -> String {
    provider
        .config()
        .get("region")
        .and_then(Value::as_str)
        .unwrap_or("us-east-1")
        .to_owned()
}

/// A value as PHP's `empty()` sees it.
fn filled(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if !text.is_empty() && text != "0" => Some(text.clone()),
        Value::Number(number) if number.as_f64() != Some(0.0) => Some(number.to_string()),
        Value::Bool(true) => Some("1".to_owned()),
        _ => None,
    }
}

/// `providerCredentials()`: the non-empty `access_key_id`, `secret_access_key` and
/// `session_token`, with `key` from the provider's key.
struct ProviderCredentials {
    key: Option<String>,
    access_key_id: Option<String>,
    secret_access_key: Option<String>,
    session_token: Option<String>,
}

fn provider_credentials(provider: &Provider) -> ProviderCredentials {
    let config = provider.config();
    ProviderCredentials {
        key: config.key.clone().filter(|key| !key.is_empty() && key != "0"),
        access_key_id: filled(config.get("access_key_id")),
        secret_access_key: filled(config.get("secret_access_key")),
        session_token: filled(config.get("session_token")),
    }
}

/// `use_default_credential_provider`, `true` unless configured falsy.
fn use_default_credential_provider(provider: &Provider) -> bool {
    match provider.config().get("use_default_credential_provider") {
        None => true,
        Some(Value::Bool(value)) => *value,
        Some(Value::String(text)) => !text.is_empty() && text != "0",
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Null) => true,
    }
}

/// `resolveAuthConfig()`: the bearer token first, then an assumed role, then static or
/// discovered credentials.
pub(crate) async fn resolve(provider: &Provider, timeout: Option<u64>) -> laravel::Result<Auth> {
    let credentials = provider_credentials(provider);
    if let Some(key) = credentials.key.clone() {
        return Ok(Auth::Bearer(key));
    }
    if filled(provider.config().get("assume_role.arn")).is_some() {
        return Ok(Auth::Signed(assumed_role(provider, &credentials, timeout).await?));
    }
    source_auth(provider, &credentials)
}

/// `resolveSourceAuthConfig()`: static credentials, the default chain, or none at all.
fn source_auth(provider: &Provider, credentials: &ProviderCredentials) -> laravel::Result<Auth> {
    if let (Some(access_key_id), Some(secret_access_key)) =
        (credentials.access_key_id.clone(), credentials.secret_access_key.clone())
    {
        return Ok(Auth::Signed(Credentials {
            access_key_id,
            secret_access_key,
            session_token: credentials.session_token.clone(),
            expires: None,
        }));
    }
    if !use_default_credential_provider(provider) {
        return Ok(Auth::Anonymous);
    }
    default_chain().map(Auth::Signed)
}

/// The parts of the AWS SDK's default credential chain this release reads: the environment,
/// then the shared credentials file.
fn default_chain() -> laravel::Result<Credentials> {
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    if let (Some(access_key_id), Some(secret_access_key)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
        return Ok(Credentials {
            access_key_id,
            secret_access_key,
            session_token: env("AWS_SESSION_TOKEN"),
            expires: None,
        });
    }
    let path =
        env("AWS_SHARED_CREDENTIALS_FILE").or_else(|| env("HOME").map(|home| format!("{home}/.aws/credentials")));
    let profile = env("AWS_PROFILE").unwrap_or_else(|| "default".to_owned());
    if let Some(credentials) = path
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|ini| shared_file_credentials(&ini, &profile))
    {
        return Ok(credentials);
    }
    Err(AiError::Unsupported(format!(
        "No AWS credentials were found for Bedrock: set AWS_BEARER_TOKEN_BEDROCK, AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or the [{profile}] profile of the shared credentials file. Web identity, SSO, process, container and instance profile credentials are not supported in this release of laravel-ai."
    ))
    .into())
}

/// A profile's keys in a shared credentials file.
fn shared_file_credentials(ini: &str, profile: &str) -> Option<Credentials> {
    let mut section = String::new();
    let mut values: HashMap<String, String> = HashMap::new();
    for line in ini.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|line| line.strip_suffix(']')) {
            section = name.trim().to_owned();
            continue;
        }
        if section != profile {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            values.insert(key.trim().to_owned(), value.trim().to_owned());
        }
    }
    let get = |key: &str| values.get(key).filter(|value| !value.is_empty()).cloned();
    Some(Credentials {
        access_key_id: get("aws_access_key_id")?,
        secret_access_key: get("aws_secret_access_key")?,
        session_token: get("aws_session_token"),
        expires: None,
    })
}

/// The memoized assumed-role credentials, by the configuration that produced them:
/// `$assumeRoleProviders` with `CredentialProvider::memoize()`.
fn assumed_roles() -> &'static Mutex<HashMap<String, Credentials>> {
    static ROLES: OnceLock<Mutex<HashMap<String, Credentials>>> = OnceLock::new();
    ROLES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `assumeRoleCredentialProvider()`: the role's temporary credentials from STS, reused until they
/// expire.
async fn assumed_role(
    provider: &Provider,
    credentials: &ProviderCredentials,
    timeout: Option<u64>,
) -> laravel::Result<Credentials> {
    let config = provider.config();
    let key = json!([
        credentials.access_key_id,
        credentials.secret_access_key,
        credentials.session_token,
        config.options,
    ])
    .to_string();
    if let Some(cached) = assumed_roles()
        .lock()
        .ok()
        .and_then(|roles| roles.get(&key).cloned())
        .filter(|cached| !cached.is_expired())
    {
        return Ok(cached);
    }

    // `AssumeRoleCredentialProvider` wraps every failure in a `CredentialsException`.
    let failed =
        || -> laravel::Error { AiError::Provider("Error in retrieving assume role credentials.".into()).into() };
    let source = source_auth(provider, credentials).map_err(|_| failed())?;
    let assumed = assume_role(provider, &source, timeout).await.ok_or_else(failed)?;
    if let Ok(mut roles) = assumed_roles().lock() {
        roles.insert(key, assumed.clone());
    }
    Ok(assumed)
}

/// `assumeRoleParameters()`: the role, the session name (`laravel-ai-bedrock` by default), and
/// the duration and external ID when given.
pub(crate) fn assume_role_parameters(provider: &Provider) -> Vec<(&'static str, String)> {
    let config = provider.config();
    let mut parameters = vec![
        ("Action", "AssumeRole".to_owned()),
        ("Version", "2011-06-15".to_owned()),
        ("RoleArn", filled(config.get("assume_role.arn")).unwrap_or_default()),
        (
            "RoleSessionName",
            filled(config.get("assume_role.session_name")).unwrap_or_else(|| "laravel-ai-bedrock".to_owned()),
        ),
    ];
    let duration = match config.get("assume_role.duration_seconds") {
        Some(Value::Number(number)) => number.as_i64().unwrap_or(0),
        Some(Value::String(text)) => php_int(text),
        Some(Value::Bool(true)) => 1,
        _ => 0,
    };
    if duration != 0 {
        parameters.push(("DurationSeconds", duration.to_string()));
    }
    if let Some(external_id) = filled(config.get("assume_role.external_id")) {
        parameters.push(("ExternalId", external_id));
    }
    parameters
}

/// PHP's `(int)` cast of a string: its leading integer, or 0.
fn php_int(text: &str) -> i64 {
    let text = text.trim_start();
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, text.strip_prefix('+').unwrap_or(text)),
    };
    let digits: String = digits.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<i64>().map(|value| sign * value).unwrap_or(0)
}

/// Calls STS `AssumeRole` in the provider's region with the source credentials.
async fn assume_role(provider: &Provider, source: &Auth, timeout: Option<u64>) -> Option<Credentials> {
    let host = format!("sts.{}.amazonaws.com", region(provider));
    let body = assume_role_parameters(provider)
        .into_iter()
        .map(|(name, value)| format!("{name}={}", raw_url_encode(&value)))
        .collect::<Vec<_>>()
        .join("&");
    let mut request = laravel::http::client::post(format!("https://{host}/"));
    if let Auth::Signed(credentials) = source {
        let signed = sign(&SigningRequest {
            credentials,
            method: "POST",
            host: &host,
            path: "/",
            query: "",
            headers: &[],
            body: body.as_bytes(),
            region: &region(provider),
            service: "sts",
            amz_date: &amz_date(SystemTime::now()),
        });
        for (name, value) in signed {
            request = request.header(&name, value);
        }
    }
    if let Some(timeout) = timeout.filter(|timeout| *timeout > 0) {
        request = request.timeout(std::time::Duration::from_secs(timeout));
    }
    let response = request
        .body(body.into_bytes(), "application/x-www-form-urlencoded")
        .await
        .ok()?;
    if !response.successful() {
        return None;
    }
    let xml = response.text().into_owned();
    let tag = |name: &str| {
        let open = format!("<{name}>");
        let start = xml.find(&open)? + open.len();
        let end = xml[start..].find(&format!("</{name}>"))? + start;
        Some(xml[start..end].trim().to_owned())
    };
    Some(Credentials {
        access_key_id: tag("AccessKeyId")?,
        secret_access_key: tag("SecretAccessKey")?,
        session_token: tag("SessionToken"),
        expires: tag("Expiration").and_then(|expiration| parse_iso8601(&expiration)),
    })
}

// ---------------------------------------------------------------------------------------------
// Signature Version 4
// ---------------------------------------------------------------------------------------------

/// What [`sign`] signs.
pub(crate) struct SigningRequest<'a> {
    pub credentials: &'a Credentials,
    pub method: &'a str,
    pub host: &'a str,
    /// The path as sent, already URL-encoded.
    pub path: &'a str,
    /// The canonical query string.
    pub query: &'a str,
    /// The other headers sent.
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
    pub region: &'a str,
    pub service: &'a str,
    /// `YYYYMMDD'T'HHMMSS'Z'`.
    pub amz_date: &'a str,
}

/// The headers the AWS SDK's `SignatureV4` leaves unsigned.
const UNSIGNED_HEADERS: [&str; 23] = [
    "cache-control",
    "content-type",
    "content-length",
    "expect",
    "max-forwards",
    "pragma",
    "range",
    "te",
    "if-match",
    "if-none-match",
    "if-modified-since",
    "if-unmodified-since",
    "if-range",
    "accept",
    "authorization",
    "proxy-authorization",
    "from",
    "referer",
    "user-agent",
    "x-amz-user-agent",
    "x-amzn-trace-id",
    "aws-sdk-invocation-id",
    "aws-sdk-retry",
];

/// `SignatureV4::signRequest()`: the `X-Amz-Date`, `X-Amz-Security-Token` and `Authorization`
/// headers to send.
pub(crate) fn sign(request: &SigningRequest<'_>) -> Vec<(String, String)> {
    let credentials = request.credentials;
    let mut added = vec![("X-Amz-Date".to_owned(), request.amz_date.to_owned())];
    if let Some(token) = &credentials.session_token {
        added.push(("X-Amz-Security-Token".to_owned(), token.clone()));
    }

    let mut canonical: Vec<(String, String)> = Vec::new();
    let all = std::iter::once(("Host".to_owned(), request.host.to_owned()))
        .chain(request.headers.iter().cloned())
        .chain(added.iter().cloned());
    for (name, value) in all {
        let name = name.to_ascii_lowercase();
        if UNSIGNED_HEADERS.contains(&name.as_str()) {
            continue;
        }
        let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
        canonical.retain(|(existing, _)| *existing != name);
        canonical.push((name, value));
    }
    canonical.sort_by(|a, b| a.0.cmp(&b.0));
    let signed_headers = canonical
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_headers = canonical
        .iter()
        .map(|(name, value)| format!("{name}:{value}"))
        .collect::<Vec<_>>()
        .join("\n");

    let canonical_request = format!(
        "{}\n{}\n{}\n{canonical_headers}\n\n{signed_headers}\n{}",
        request.method,
        canonical_path(request.path),
        request.query,
        hex(&Sha256::digest(request.body)),
    );
    let date = &request.amz_date[..8];
    let scope = format!("{date}/{}/{}/aws4_request", request.region, request.service);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{scope}\n{}",
        request.amz_date,
        hex(&Sha256::digest(canonical_request.as_bytes()))
    );
    let key = [request.region, request.service, "aws4_request"].iter().fold(
        hmac(
            format!("AWS4{}", credentials.secret_access_key).as_bytes(),
            date.as_bytes(),
        ),
        |key, part| hmac(&key, part.as_bytes()),
    );
    let signature = hex(&hmac(&key, string_to_sign.as_bytes()));
    added.push((
        "Authorization".to_owned(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            credentials.access_key_id
        ),
    ));
    added
}

/// `createCanonicalizedPath()`: the path encoded once more, slashes kept.
fn canonical_path(path: &str) -> String {
    format!("/{}", raw_url_encode(path.trim_start_matches('/')).replace("%2F", "/"))
}

/// PHP's `rawurlencode()`: everything but letters, digits and `-_.~` percent-encoded.
pub(crate) fn raw_url_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// HMAC-SHA256.
fn hmac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|byte| byte ^ 0x36));
    inner.update(data);
    let mut outer = Sha256::new();
    outer.update(block.map(|byte| byte ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

// ---------------------------------------------------------------------------------------------
// Time
// ---------------------------------------------------------------------------------------------

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// The time as `YYYYMMDD'T'HHMMSS'Z'` in UTC.
pub(crate) fn amz_date(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(0))
        .unwrap_or(0);
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let rest = seconds.rem_euclid(86_400);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// A `YYYY-MM-DDTHH:MM:SS[.fff]Z` time as a Unix timestamp.
fn parse_iso8601(text: &str) -> Option<i64> {
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let days = days_from_civil(number(0..4)?, number(5..7)?, number(8..10)?);
    Some(days * 86_400 + number(11..13)? * 3600 + number(14..16)? * 60 + number(17..19)?)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Credentials {
        Credentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
            expires: None,
        }
    }

    fn authorization(method: &str) -> String {
        let credentials = example();
        let headers = sign(&SigningRequest {
            credentials: &credentials,
            method,
            host: "example.amazonaws.com",
            path: "/",
            query: "",
            headers: &[],
            body: b"",
            region: "us-east-1",
            service: "service",
            amz_date: "20150830T123600Z",
        });
        headers
            .into_iter()
            .find(|(name, _)| name == "Authorization")
            .map(|(_, value)| value)
            .unwrap_or_default()
    }

    /// The `get-vanilla` case of AWS's Signature Version 4 test suite.
    #[test]
    fn signs_the_get_vanilla_test_vector() {
        assert_eq!(
            authorization("GET"),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    /// The `post-vanilla` case of AWS's Signature Version 4 test suite.
    #[test]
    fn signs_the_post_vanilla_test_vector() {
        assert_eq!(
            authorization("POST"),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5da7c1a2acd57cee7505fc6676e4e544621c30862966e37dddb68e92efbe5d6b"
        );
    }

    #[test]
    fn hmac_matches_rfc_4231() {
        // RFC 4231, test case 2.
        assert_eq!(
            hex(&hmac(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn paths_are_encoded_twice() {
        assert_eq!(
            canonical_path("/model/amazon.titan%3A0/invoke"),
            "/model/amazon.titan%253A0/invoke"
        );
    }

    #[test]
    fn dates_round_trip() {
        let time = UNIX_EPOCH + std::time::Duration::from_secs(1_440_938_160);
        assert_eq!(amz_date(time), "20150830T123600Z");
        assert_eq!(parse_iso8601("2015-08-30T12:36:00Z"), Some(1_440_938_160));
    }

    #[test]
    fn shared_files_are_read_by_profile() {
        let ini = "[default]\naws_access_key_id = A\naws_secret_access_key = B\n[other]\naws_access_key_id=C\naws_secret_access_key=D\naws_session_token=E\n";
        assert_eq!(
            shared_file_credentials(ini, "other").map(|c| c.session_token),
            Some(Some("E".into()))
        );
        assert_eq!(
            shared_file_credentials(ini, "default").map(|c| c.access_key_id),
            Some("A".into())
        );
        assert!(shared_file_credentials(ini, "missing").is_none());
    }
}
