// ──────────────────────────────────────────────────────────────
// auth.rs — Google OAuth2 flow with refresh token persistence
// ──────────────────────────────────────────────────────────────
//
// Flow:
//   1. First launch → open browser for consent → localhost:8080 callback
//      → exchange code → store refresh_token in auth.json
//   2. Subsequent launches → read auth.json → refresh access_token silently

use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointSet,
    PkceCodeChallenge, RedirectUrl, RefreshToken, Scope, TokenResponse, TokenUrl,
    basic::{BasicClient, BasicErrorResponseType, BasicTokenType},
    StandardErrorResponse, StandardRevocableToken, StandardTokenIntrospectionResponse,
    StandardTokenResponse, EmptyExtraTokenFields, EndpointNotSet,
    RevocationErrorResponseType,
};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// How long to wait for the user to finish Google sign-in in the browser.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);

// Concrete type for our configured client (auth_uri=Set, token_uri=Set)
type ConfiguredClient = oauth2::Client<
    StandardErrorResponse<BasicErrorResponseType>,
    StandardTokenResponse<EmptyExtraTokenFields, BasicTokenType>,
    StandardTokenIntrospectionResponse<EmptyExtraTokenFields, BasicTokenType>,
    StandardRevocableToken,
    StandardErrorResponse<RevocationErrorResponseType>,
    EndpointSet,    // auth_uri
    EndpointNotSet, // device_auth_uri
    EndpointNotSet, // introspection_uri
    EndpointNotSet, // revocation_uri
    EndpointSet,    // token_uri
>;

// ─── Persisted token file ──────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
pub struct StoredAuth {
    pub refresh_token: String,
    pub access_token: String,
    /// Unix timestamp (seconds) when access_token expires
    pub expires_at: i64,
}

/// Path to the auth.json file inside the AppLocalDataDir.
pub fn auth_file_path(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("auth.json")
}

pub fn load_stored_auth(data_dir: &std::path::Path) -> Option<StoredAuth> {
    let path = auth_file_path(data_dir);
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

pub fn save_stored_auth(data_dir: &std::path::Path, auth: &StoredAuth) -> Result<(), String> {
    let path = auth_file_path(data_dir);
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let json = serde_json::to_string_pretty(auth).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| e.to_string())?;
    // The refresh token grants ongoing access to the user's sheets: keep the
    // file readable by the current user only (Windows ACLs already scope
    // AppData to the user).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ─── OAuth client builder ──────────────────────────────────────────────────
//
// Credentials are injected at compile time from environment variables.
// Set them in your shell, in `.cargo/config.toml` under [env], or via your
// CI/CD secrets manager before running `cargo build` or `npm run tauri dev`.
//
// Required environment variables:
//   GOOGLE_CLIENT_ID      — from Google Cloud Console → APIs & Services → Credentials
//   GOOGLE_CLIENT_SECRET  — from the same OAuth 2.0 Client ID entry
//
// See docs/security.md for the full setup guide.
const GOOGLE_CLIENT_ID: &str = env!("GOOGLE_CLIENT_ID",
    "Set the GOOGLE_CLIENT_ID environment variable before building. \
     See docs/security.md for Google OAuth setup instructions.");
const GOOGLE_CLIENT_SECRET: &str = env!("GOOGLE_CLIENT_SECRET",
    "Set the GOOGLE_CLIENT_SECRET environment variable before building. \
     See docs/security.md for Google OAuth setup instructions.");
const AUTH_URL: &str     = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str    = "https://oauth2.googleapis.com/token";
const REDIRECT_URI: &str = "http://localhost:8080";

fn build_oauth_client() -> Result<ConfiguredClient, String> {
    let client = BasicClient::new(ClientId::new(GOOGLE_CLIENT_ID.to_string()))
        .set_client_secret(ClientSecret::new(GOOGLE_CLIENT_SECRET.to_string()))
        .set_auth_uri(AuthUrl::new(AUTH_URL.to_string()).map_err(|e| e.to_string())?)
        .set_token_uri(TokenUrl::new(TOKEN_URL.to_string()).map_err(|e| e.to_string())?)
        .set_redirect_uri(
            RedirectUrl::new(REDIRECT_URI.to_string()).map_err(|e| e.to_string())?,
        );
    Ok(client)
}

/// Build the reqwest HTTP client used for OAuth token requests.
fn build_http_client() -> Result<oauth2::reqwest::Client, String> {
    oauth2::reqwest::ClientBuilder::new()
        .redirect(oauth2::reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {}", e))
}

// ─── Initial auth (browser-based) ─────────────────────────────────────────

/// Opens the default browser for Google consent.  Blocks until the user
/// completes the flow and the localhost redirect is captured.
pub async fn run_initial_auth_flow(data_dir: &std::path::Path) -> Result<StoredAuth, String> {
    let client = build_oauth_client()?;
    let http_client = build_http_client()?;

    // PKCE binds the code to this app instance; the state value ties the
    // redirect to this sign-in attempt (protects against login CSRF).
    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();
    let (auth_url, csrf_token) = client
        .authorize_url(CsrfToken::new_random)
        .add_scope(Scope::new(
            "https://www.googleapis.com/auth/spreadsheets.readonly".to_string(),
        ))
        .add_extra_param("access_type", "offline")
        .add_extra_param("prompt", "consent")
        .set_pkce_challenge(pkce_challenge)
        .url();

    // Bind before opening the browser so the redirect cannot arrive first.
    let listener =
        TcpListener::bind("127.0.0.1:8080").map_err(|e| format!("Could not listen on port 8080 for the Google redirect: {}", e))?;

    let url_str: String = auth_url.to_string();
    let _ = open::that(&url_str);
    log::info!("Opened browser for Google sign-in");

    // Wait for the redirect on a blocking thread so the async runtime stays free.
    let expected_state = csrf_token.secret().clone();
    let code = tokio::task::spawn_blocking(move || {
        capture_redirect_code(listener, &expected_state, SIGN_IN_TIMEOUT)
    })
    .await
    .map_err(|e| format!("Sign-in listener stopped: {}", e))?
    .map_err(|e| format!("Google sign-in failed: {}", e))?;

    // Exchange the authorisation code for tokens
    let token_result = client
        .exchange_code(AuthorizationCode::new(code))
        .set_pkce_verifier(pkce_verifier)
        .request_async(&http_client)
        .await
        .map_err(|e| format!("Token exchange failed: {}", e))?;

    let access_token: String = token_result.access_token().secret().to_string();
    let refresh_token: String = token_result
        .refresh_token()
        .ok_or_else(|| "Google did not return a refresh token".to_string())?
        .secret()
        .to_string();

    let expires_in = token_result
        .expires_in()
        .unwrap_or(std::time::Duration::from_secs(3600));

    let stored = StoredAuth {
        refresh_token,
        access_token,
        expires_at: chrono::Utc::now().timestamp() + expires_in.as_secs() as i64,
    };

    save_stored_auth(data_dir, &stored)?;

    Ok(stored)
}

/// Outcome of reading one request on the redirect listener.
#[derive(Debug, PartialEq)]
enum RedirectOutcome {
    Code(String),
    Denied(String),
    /// Not the OAuth redirect (e.g. /favicon.ico) or a mismatched state.
    Ignore,
}

/// Parse the request line of a redirect, e.g. "GET /?state=..&code=.. HTTP/1.1".
fn parse_redirect(request_line: &str, expected_state: &str) -> RedirectOutcome {
    let Some(url) = request_line
        .split_whitespace()
        .nth(1)
        .and_then(|path| url::Url::parse(&format!("http://localhost{}", path)).ok())
    else {
        return RedirectOutcome::Ignore;
    };
    let param = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.to_string())
    };
    if param("state").as_deref() != Some(expected_state) {
        return RedirectOutcome::Ignore;
    }
    if let Some(error) = param("error") {
        return RedirectOutcome::Denied(error);
    }
    match param("code") {
        Some(code) if !code.is_empty() => RedirectOutcome::Code(code),
        _ => RedirectOutcome::Ignore,
    }
}

fn respond(stream: &mut std::net::TcpStream, status: &str, title: &str, message: &str) {
    let body = format!(
        r#"<!DOCTYPE html>
<html><body style="font-family:system-ui;display:flex;justify-content:center;align-items:center;height:100vh;margin:0;background:#1a1713;color:#e8e4de">
<div style="text-align:center"><h2>{}</h2><p>{}</p></div>
</body></html>"#,
        title, message
    );
    let response = format!(
        "HTTP/1.1 {}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
}

/// Waits on the bound listener for the OAuth redirect that carries our state
/// value, answering and skipping any other request (favicon, stray local
/// traffic). Gives up after `timeout`.
fn capture_redirect_code(
    listener: TcpListener,
    expected_state: &str,
    timeout: Duration,
) -> Result<String, String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("Listener setup failed: {}", e))?;
    let deadline = Instant::now() + timeout;
    log::info!("Waiting for OAuth redirect on http://127.0.0.1:8080 …");

    loop {
        if Instant::now() >= deadline {
            return Err("Timed out waiting for Google sign-in. Please try again.".into());
        }
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(e) => return Err(format!("Accept failed: {}", e)),
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));

        let mut request_line = String::new();
        if BufReader::new(&stream).read_line(&mut request_line).is_err() {
            continue;
        }

        match parse_redirect(&request_line, expected_state) {
            RedirectOutcome::Code(code) => {
                respond(&mut stream, "200 OK", "Signed in", "You can close this tab and return to ProgressLens.");
                return Ok(code);
            }
            RedirectOutcome::Denied(error) => {
                respond(&mut stream, "200 OK", "Sign-in cancelled", "You can close this tab and return to ProgressLens.");
                return Err(format!("Google returned '{}'", error));
            }
            RedirectOutcome::Ignore => {
                respond(&mut stream, "404 Not Found", "Not found", "");
            }
        }
    }
}

// ─── Refresh token silently ────────────────────────────────────────────────

/// Uses a stored refresh token to get a fresh access token without opening
/// the browser.  Updates auth.json on success.
pub async fn refresh_access_token(data_dir: &std::path::Path) -> Result<StoredAuth, String> {
    let mut stored = load_stored_auth(data_dir)
        .ok_or_else(|| "No stored auth found — run initial auth first".to_string())?;

    // If token hasn't expired yet (with 60 s buffer), reuse it
    let now = chrono::Utc::now().timestamp();
    if stored.expires_at > now + 60 {
        return Ok(stored);
    }

    let client = build_oauth_client()?;
    let http_client = build_http_client()?;

    let token_result = client
        .exchange_refresh_token(&RefreshToken::new(stored.refresh_token.clone()))
        .request_async(&http_client)
        .await
        .map_err(|e| format!("Refresh failed: {}", e))?;

    stored.access_token = token_result.access_token().secret().to_string();
    stored.expires_at = chrono::Utc::now().timestamp()
        + token_result
            .expires_in()
            .unwrap_or(std::time::Duration::from_secs(3600))
            .as_secs() as i64;

    // If Google rotated the refresh token, update it
    if let Some(rt) = token_result.refresh_token() {
        let new_rt: String = rt.secret().to_string();
        stored.refresh_token = new_rt;
    }

    save_stored_auth(data_dir, &stored)?;

    Ok(stored)
}

// ─── Public helper ─────────────────────────────────────────────────────────

/// Returns a valid access token without ever opening the browser. Used by
/// background and webhook syncs, which have nobody to complete a sign-in.
pub async fn get_access_token_noninteractive(data_dir: &std::path::Path) -> Result<String, String> {
    if load_stored_auth(data_dir).is_none() {
        return Err("Not signed in to Google. Use \"Sign in with Google\" first.".into());
    }
    Ok(refresh_access_token(data_dir).await?.access_token)
}

/// Returns a valid access token — refreshing or running the initial flow
/// as needed.
pub async fn get_access_token(data_dir: &std::path::Path) -> Result<String, String> {
    if load_stored_auth(data_dir).is_some() {
        let auth = refresh_access_token(data_dir).await?;
        Ok(auth.access_token)
    } else {
        let auth = run_initial_auth_flow(data_dir).await?;
        Ok(auth.access_token)
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_redirect, RedirectOutcome};

    #[test]
    fn accepts_code_with_matching_state() {
        assert_eq!(
            parse_redirect("GET /?state=abc&code=4%2F0Ax&scope=x HTTP/1.1", "abc"),
            RedirectOutcome::Code("4/0Ax".into())
        );
    }

    #[test]
    fn ignores_wrong_or_missing_state() {
        assert_eq!(parse_redirect("GET /?state=evil&code=x HTTP/1.1", "abc"), RedirectOutcome::Ignore);
        assert_eq!(parse_redirect("GET /?code=x HTTP/1.1", "abc"), RedirectOutcome::Ignore);
    }

    #[test]
    fn ignores_unrelated_requests() {
        assert_eq!(parse_redirect("GET /favicon.ico HTTP/1.1", "abc"), RedirectOutcome::Ignore);
        assert_eq!(parse_redirect("", "abc"), RedirectOutcome::Ignore);
    }

    #[test]
    fn reports_denied_consent() {
        assert_eq!(
            parse_redirect("GET /?state=abc&error=access_denied HTTP/1.1", "abc"),
            RedirectOutcome::Denied("access_denied".into())
        );
    }
}
