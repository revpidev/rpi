//! Port of `packages/ai/src/auth/oauth/google-ai-ultra.ts` @ pi v1.10.0
//! (23b38e60, #12614).
//!
//! Google AI Ultra plan sign-in: Google OAuth for a `Desktop app` client with
//! a loopback redirect, PKCE, and DPoP (RFC 9449). Google binds the refresh
//! token to a key pair created on this machine; every call to the token
//! endpoint carries a proof signed with that key. Model calls use the access
//! token as a plain Bearer token, without DPoP.
//!
//! **Red line**: the app's own Google `Desktop app` OAuth client is supplied
//! by the caller ([`GoogleAiUltraClient`]); rpi never embeds the upstream
//! Pi-specific client credentials (ADR-0054 decision 3).
//!
//! Intentional differences:
//! - DPoP keys are generated and signed with `ring` (P-256
//!   `ECDSA_P256_SHA256_FIXED_SIGNING` gives the 64-byte raw `R||S` signature
//!   Google requires) instead of WebCrypto; no new cryptography dependency.
//! - The token exchange finishes inside the loopback callback handler (like
//!   upstream, so the browser page shows exchange/check failures). The shared
//!   `CompleteFn` carries no `AuthInteraction`, so that path omits the
//!   `Finishing sign-in...` progress notice; the pasted-URL path emits it.
//! - `token_url`/`authorize_url`/`callback_port` are constructor seams for
//!   loopback tests (upstream stubs the global `fetch`).

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::super::interaction::{AuthEvent, AuthInfoLink, AuthInteraction};
use super::super::resolve::{ModelsError, ModelsErrorCode};
use super::super::types::{LoginOptions, ModelAuth, OAuthAuth, OAuthCredential};
use super::callback_server::{
    CallbackOrManual, CompleteFn, ManualPrompt, OAuthCallbackServer, OAuthCallbackServerOptions,
    wait_for_callback_or_manual_input,
};
use super::pkce::generate_pkce;

/// `GoogleAiUltraClient`: an app's own Google `Desktop app` OAuth client,
/// approved by Google for the AI Ultra plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleAiUltraClient {
    pub client_id: String,
    pub client_secret: String,
}

impl GoogleAiUltraClient {
    pub fn new(client_id: impl Into<String>, client_secret: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
        }
    }
}

const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const QUOTA_SCOPE: &str = "https://www.googleapis.com/auth/generative-language.peruserquota";
const SCOPES: &str =
    "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota";
const CALLBACK_PATH: &str = "/oauth2callback";
/// Long enough to finish a plan upgrade checkout in the browser.
const CALLBACK_TIMEOUT_MS: u64 = 10 * 60 * 1000;
const SIGN_IN_AGAIN: &str =
    "Your Google AI Ultra plan sign-in is no longer valid. Run /login to sign in again.";
const UNPAID_SERVICES_TERMS_URL: &str = "https://ai.google.dev/gemini-api/terms#unpaid-services";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// P-256 private key as stored in the credential. The DPoP header gets only
/// the public fields `kty`, `crv`, `x`, `y`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct EcPrivateJwk {
    kty: String,
    crv: String,
    x: String,
    y: String,
    d: String,
}

#[derive(Debug, Default, Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<f64>,
    scope: Option<String>,
    id_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

struct TokenResponseMeta {
    status: u16,
    body: TokenResponse,
    nonce: Option<String>,
    server_time: Option<i64>,
}

fn error(message: impl Into<String>) -> ModelsError {
    ModelsError::new(ModelsErrorCode::Oauth, message.into())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn base64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn decode_base64url(value: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value.as_bytes())
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(value.as_bytes()))
        .ok()
}

fn random_token(byte_length: usize) -> Result<String, ModelsError> {
    let rng = SystemRandom::new();
    let mut bytes = vec![0u8; byte_length];
    rng.fill(&mut bytes)
        .map_err(|_| error("Failed to generate a random sign-in token"))?;
    Ok(base64url(&bytes))
}

// ---------------------------------------------------------------------------
// DPoP key + proof
// ---------------------------------------------------------------------------

/// Minimal DER TLV reader for the PKCS#8 / SEC1 structures ring emits.
fn read_tlv(data: &[u8], offset: usize) -> Option<(u8, &[u8], usize)> {
    let tag = *data.get(offset)?;
    let len_byte = *data.get(offset + 1)?;
    let (len, header) = if len_byte & 0x80 == 0 {
        (len_byte as usize, 2)
    } else {
        let count = (len_byte & 0x7f) as usize;
        if count == 0 || count > 2 {
            return None;
        }
        let mut len = 0usize;
        for index in 0..count {
            len = (len << 8) | *data.get(offset + 2 + index)? as usize;
        }
        (len, 2 + count)
    };
    let start = offset + header;
    let end = start.checked_add(len)?;
    if end > data.len() {
        return None;
    }
    Some((tag, &data[start..end], end))
}

/// Extract the 32-byte P-256 private scalar from a PKCS#8 v2 document.
fn private_scalar_from_pkcs8(pkcs8: &[u8]) -> Option<[u8; 32]> {
    let (tag, body, _) = read_tlv(pkcs8, 0)?;
    if tag != 0x30 {
        return None;
    }
    let mut offset = 0;
    let (version_tag, _, next) = read_tlv(body, offset)?;
    if version_tag != 0x02 {
        return None;
    }
    offset = next;
    let (algorithm_tag, _, next) = read_tlv(body, offset)?;
    if algorithm_tag != 0x30 {
        return None;
    }
    offset = next;
    let (key_tag, sec1, _) = read_tlv(body, offset)?;
    if key_tag != 0x04 {
        return None;
    }
    let (sec1_tag, sec1_body, _) = read_tlv(sec1, 0)?;
    if sec1_tag != 0x30 {
        return None;
    }
    let (version_tag, _, next) = read_tlv(sec1_body, 0)?;
    if version_tag != 0x02 {
        return None;
    }
    let (scalar_tag, scalar, _) = read_tlv(sec1_body, next)?;
    if scalar_tag != 0x04 || scalar.len() != 32 {
        return None;
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(scalar);
    Some(out)
}

fn create_dpop_key() -> Result<EcPrivateJwk, ModelsError> {
    let rng = SystemRandom::new();
    let document = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
        .map_err(|_| error("Failed to generate the Google AI Ultra DPoP key"))?;
    let pkcs8 = document.as_ref();
    let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8, &rng)
        .map_err(|_| error("Failed to load the Google AI Ultra DPoP key"))?;
    let public = key_pair.public_key().as_ref();
    if public.len() != 65 || public[0] != 0x04 {
        return Err(error("Failed to export the Google AI Ultra DPoP key"));
    }
    let scalar = private_scalar_from_pkcs8(pkcs8)
        .ok_or_else(|| error("Failed to export the Google AI Ultra DPoP key"))?;
    Ok(EcPrivateJwk {
        kty: "EC".to_owned(),
        crv: "P-256".to_owned(),
        x: base64url(&public[1..33]),
        y: base64url(&public[33..65]),
        d: base64url(&scalar),
    })
}

/// Sign a DPoP proof for the token endpoint. `ring`'s FIXED_SIGNING produces
/// the raw 64-byte `R||S` signature format Google requires (DER signatures
/// are rejected).
fn create_dpop_proof(
    key: &EcPrivateJwk,
    jti: &str,
    nonce: Option<&str>,
    iat: Option<i64>,
) -> Result<String, ModelsError> {
    let header = serde_json::json!({
        "typ": "dpop+jwt",
        "alg": "ES256",
        "jwk": {
            "kty": key.kty,
            "crv": key.crv,
            "x": key.x,
            "y": key.y,
        }
    });
    let mut payload = Map::new();
    payload.insert("jti".to_owned(), Value::String(jti.to_owned()));
    if let Some(nonce) = nonce {
        payload.insert("nonce".to_owned(), Value::String(nonce.to_owned()));
    }
    payload.insert("htm".to_owned(), Value::String("POST".to_owned()));
    payload.insert("htu".to_owned(), Value::String(TOKEN_URL.to_owned()));
    let iat = iat.unwrap_or_else(|| now_ms() / 1000);
    payload.insert("iat".to_owned(), Value::from(iat));

    let header_json =
        serde_json::to_vec(&header).map_err(|json_error| error(json_error.to_string()))?;
    let payload_json = serde_json::to_vec(&Value::Object(payload))
        .map_err(|json_error| error(json_error.to_string()))?;
    let signing_input = format!("{}.{}", base64url(&header_json), base64url(&payload_json));

    let x = decode_base64url(&key.x)
        .filter(|bytes| bytes.len() == 32)
        .ok_or_else(|| error(SIGN_IN_AGAIN))?;
    let y = decode_base64url(&key.y)
        .filter(|bytes| bytes.len() == 32)
        .ok_or_else(|| error(SIGN_IN_AGAIN))?;
    let d = decode_base64url(&key.d)
        .filter(|bytes| bytes.len() == 32)
        .ok_or_else(|| error(SIGN_IN_AGAIN))?;
    let mut public = Vec::with_capacity(65);
    public.push(0x04);
    public.extend_from_slice(&x);
    public.extend_from_slice(&y);
    let rng = SystemRandom::new();
    let key_pair = EcdsaKeyPair::from_private_key_and_public_key(
        &ECDSA_P256_SHA256_FIXED_SIGNING,
        &d,
        &public,
        &rng,
    )
    .map_err(|_| error(SIGN_IN_AGAIN))?;
    let signature = key_pair
        .sign(&rng, signing_input.as_bytes())
        .map_err(|_| error("Failed to sign the Google AI Ultra DPoP proof"))?;
    Ok(format!("{signing_input}.{}", base64url(signature.as_ref())))
}

// ---------------------------------------------------------------------------
// OAuth flow
// ---------------------------------------------------------------------------

/// `createGoogleAiUltraOAuth(client)` — the Google AI Ultra plan sign-in for
/// the app's own Google client.
pub fn create_google_ai_ultra_oauth(client: GoogleAiUltraClient) -> Arc<dyn OAuthAuth> {
    Arc::new(GoogleAiUltraOAuth::new(client))
}

/// Google AI Ultra OAuth (`OAuthAuth`) implementation.
#[derive(Clone)]
pub struct GoogleAiUltraOAuth {
    client: GoogleAiUltraClient,
    http: reqwest::Client,
    authorize_url: String,
    token_url: String,
    callback_port: u16,
}

impl GoogleAiUltraOAuth {
    pub fn new(client: GoogleAiUltraClient) -> Self {
        Self::with_endpoints(client, AUTHORIZE_URL, TOKEN_URL, 0)
    }

    /// Test seam: override the authorize/token endpoints and callback port.
    pub fn with_endpoints(
        client: GoogleAiUltraClient,
        authorize_url: impl Into<String>,
        token_url: impl Into<String>,
        callback_port: u16,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            http,
            authorize_url: authorize_url.into(),
            token_url: token_url.into(),
            callback_port,
        }
    }

    async fn post_token(
        &self,
        params: &[(&str, &str)],
        dpop: &str,
        signal: Option<&CancellationToken>,
    ) -> Result<TokenResponseMeta, ModelsError> {
        let body = {
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            for (key, value) in params {
                form.append_pair(key, value);
            }
            form.append_pair("client_id", &self.client.client_id);
            form.append_pair("client_secret", &self.client.client_secret);
            form.finish()
        };
        let send = self
            .http
            .post(&self.token_url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(reqwest::header::ACCEPT, "application/json")
            .header("DPoP", dpop)
            .body(body)
            .send();
        let response = match signal {
            Some(token) => tokio::select! {
                () = token.cancelled() => {
                    return Err(error(super::device_code::CANCEL_MESSAGE));
                }
                response = send => response,
            },
            None => send.await,
        }
        .map_err(|request_error| error(request_error.to_string()))?;
        let status = response.status().as_u16();
        let nonce = response
            .headers()
            .get("dpop-nonce")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        // Google's clock in Unix seconds, from the `Date` header; used when
        // our clock is off.
        let server_time = response
            .headers()
            .get(reqwest::header::DATE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| httpdate::parse_http_date(value).ok())
            .and_then(|date| date.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64);
        let text_future = response.text();
        let text = match signal {
            Some(token) => tokio::select! {
                () = token.cancelled() => {
                    return Err(error(super::device_code::CANCEL_MESSAGE));
                }
                text = text_future => text,
            },
            None => text_future.await,
        }
        .map_err(|body_error| error(body_error.to_string()))?;
        let body = serde_json::from_str::<TokenResponse>(&text).unwrap_or_else(|_| TokenResponse {
            error: Some(format!("HTTP {status}")),
            error_description: Some(text.clone()),
            ..Default::default()
        });
        Ok(TokenResponseMeta {
            status,
            body,
            nonce,
            server_time,
        })
    }

    async fn post_refresh(
        &self,
        refresh_token: &str,
        dpop_key: &EcPrivateJwk,
        nonce: Option<&str>,
        iat: Option<i64>,
        signal: Option<&CancellationToken>,
    ) -> Result<TokenResponseMeta, ModelsError> {
        let jti = random_token(24)?;
        let proof = create_dpop_proof(dpop_key, &jti, nonce, iat)?;
        self.post_token(
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ],
            &proof,
            signal,
        )
        .await
    }

    async fn finish_sign_in(
        &self,
        code: &str,
        session: &SignInSession,
        interaction: Option<&dyn AuthInteraction>,
        signal: Option<&CancellationToken>,
    ) -> Result<OAuthCredential, ModelsError> {
        if let Some(interaction) = interaction {
            interaction.notify(AuthEvent::Progress {
                message: "Finishing sign-in...".to_owned(),
            });
        }
        // The code-exchange proof uses the code's hash as jti; a random jti
        // fails and burns the single-use code.
        let mut hasher = Sha256::new();
        hasher.update(code.as_bytes());
        let jti = base64url(&hasher.finalize());
        let proof = create_dpop_proof(&session.dpop_key, &jti, None, None)?;
        let signal = interaction
            .and_then(|interaction| interaction.signal())
            .or_else(|| signal.cloned());
        // The exchange also returns a `DPoP-Nonce`, but refreshes use a
        // separate nonce, so it is not kept.
        let result = self
            .post_token(
                &[
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("code_verifier", &session.verifier),
                    ("redirect_uri", &session.redirect_uri),
                ],
                &proof,
                signal.as_ref(),
            )
            .await?;
        let body = result.body;
        if result.status != 200 || body.access_token.is_none() || body.refresh_token.is_none() {
            return Err(error(describe_token_error(
                "Google sign-in failed",
                result.status,
                &body,
            )));
        }
        if !body
            .scope
            .as_deref()
            .unwrap_or_default()
            .split(' ')
            .any(|scope| scope == QUOTA_SCOPE)
        {
            return Err(error(
                "Google did not grant access to the Google AI Ultra plan. Try signing in again.",
            ));
        }
        check_id_token(
            body.id_token.as_deref(),
            &session.nonce,
            &self.client.client_id,
        )?;
        let mut extra = Map::new();
        extra.insert(
            "dpopKey".to_owned(),
            serde_json::to_value(&session.dpop_key)
                .map_err(|json_error| error(json_error.to_string()))?,
        );
        let expires = access_expiry(&body);
        Ok(OAuthCredential {
            refresh: body.refresh_token.unwrap_or_default(),
            access: body.access_token.unwrap_or_default(),
            expires,
            extra,
        })
    }

    async fn login_flow(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<OAuthCredential, ModelsError> {
        let pkce = generate_pkce();
        let state = random_token(32)?;
        let nonce = random_token(32)?;
        let dpop_key = create_dpop_key()?;

        // Finishing inside the callback lets the browser page show a failed
        // exchange or check instead of "Signed in".
        let redirect_uri_slot = Arc::new(std::sync::OnceLock::<String>::new());
        let slot = redirect_uri_slot.clone();
        let oauth_for_complete = self.clone();
        let signal_for_complete = interaction.signal();
        let verifier_for_complete = pkce.verifier.clone();
        let nonce_for_complete = nonce.clone();
        let dpop_key_for_complete = dpop_key.clone();
        let complete: CompleteFn<OAuthCredential> = Arc::new(move |code| {
            let oauth = oauth_for_complete.clone();
            let slot = slot.clone();
            let verifier = verifier_for_complete.clone();
            let nonce = nonce_for_complete.clone();
            let dpop_key = dpop_key_for_complete.clone();
            let signal = signal_for_complete.clone();
            Box::pin(async move {
                let redirect_uri = slot.get().cloned().unwrap_or_default();
                let session = SignInSession {
                    verifier,
                    nonce,
                    dpop_key,
                    redirect_uri,
                };
                let _ = &signal;
                oauth
                    .finish_sign_in(&code, &session, None, signal.as_ref())
                    .await
            })
        });

        // Loopback only, on a free port: Desktop app clients accept any port,
        // and 0.0.0.0 is not allowed.
        let callback = OAuthCallbackServer::start(OAuthCallbackServerOptions {
            provider_name: "Google AI Ultra plan".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: self.callback_port,
            path: CALLBACK_PATH.to_owned(),
            redirect_host: None,
            state: Some(state.clone()),
            complete,
            signal: interaction.signal(),
            timeout: Some(Duration::from_millis(CALLBACK_TIMEOUT_MS)),
        })
        .await?;
        let redirect_uri = callback.redirect_uri();
        let _ = redirect_uri_slot.set(redirect_uri.clone());

        let result = async {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs([
                    ("client_id", self.client.client_id.as_str()),
                    ("redirect_uri", redirect_uri.as_str()),
                    ("response_type", "code"),
                    ("scope", SCOPES),
                    ("code_challenge", pkce.challenge.as_str()),
                    ("code_challenge_method", "S256"),
                    ("state", state.as_str()),
                    ("nonce", nonce.as_str()),
                ])
                .finish();
            interaction.notify(AuthEvent::AuthUrl {
                url: format!("{}?{query}", self.authorize_url),
                instructions: None,
            });
            // Google's branding rules ask for this notice at sign-in. It comes
            // after the link because clients may clear earlier output when
            // they show the link.
            interaction.notify(AuthEvent::Info {
                message: "Requests on the Google AI Ultra plan follow Google's Unpaid Services terms: Google may log and review prompts and responses.".to_owned(),
                links: Some(vec![AuthInfoLink {
                    url: UNPAID_SERVICES_TERMS_URL.to_owned(),
                    label: Some("Unpaid Services terms".to_owned()),
                }]),
            });

            let outcome = wait_for_callback_or_manual_input(
                interaction,
                Some(&callback),
                ManualPrompt {
                    message: "Continue with Google in your browser. If the browser is on another machine, paste the final URL from its address bar here:".to_owned(),
                    placeholder: redirect_uri.clone(),
                },
            )
            .await?;
            let code = match outcome {
                // The callback server already exchanged the code inside the
                // browser request (`complete`).
                CallbackOrManual::Callback(credential) => return Ok(credential),
                CallbackOrManual::Manual(input) => {
                    // The URL the browser was sent to after consent (Google's
                    // remote-host "Option B"); a matching `state` proves it
                    // belongs to this sign-in.
                    let url = url::Url::parse(input.trim())
                        .map_err(|parse_error| error(parse_error.to_string()))?;
                    let mut received_state = None;
                    let mut received_error = None;
                    let mut received_code = None;
                    for (key, value) in url.query_pairs() {
                        match key.as_ref() {
                            "state" if received_state.is_none() => {
                                received_state = Some(value.into_owned())
                            }
                            "error" if received_error.is_none() => {
                                received_error = Some(value.into_owned())
                            }
                            "code" if received_code.is_none() => {
                                received_code = Some(value.into_owned())
                            }
                            _ => {}
                        }
                    }
                    if received_state.as_deref() != Some(state.as_str()) {
                        return Err(error("Sign-in state mismatch"));
                    }
                    if let Some(received_error) =
                        received_error.filter(|received_error| !received_error.is_empty())
                    {
                        if received_error == "access_denied" {
                            return Err(error("Sign-in was canceled"));
                        }
                        return Err(error(format!("Google sign-in failed: {received_error}")));
                    }
                    received_code
                        .filter(|code| !code.is_empty())
                        .ok_or_else(|| error("Missing authorization code"))?
                }
            };
            let session = SignInSession {
                verifier: pkce.verifier,
                nonce,
                dpop_key,
                redirect_uri,
            };
            self.finish_sign_in(&code, &session, Some(interaction), None).await
        }
        .await;

        callback.close().await;
        result
    }

    async fn refresh_token(
        &self,
        credential: &OAuthCredential,
        signal: Option<&CancellationToken>,
    ) -> Result<OAuthCredential, ModelsError> {
        let dpop_key = read_dpop_key(credential)?;
        let mut nonce = credential
            .extra
            .get("dpopNonce")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut iat: Option<i64> = None;
        let mut result = self
            .post_refresh(
                &credential.refresh,
                &dpop_key,
                nonce.as_deref(),
                iat,
                signal,
            )
            .await?;
        // Two rejections are fixed by retrying once each, in either order. A
        // stale nonce (and none at all after sign-in) gets `use_dpop_nonce`
        // with a fresh nonce. A clock more than 10 s ahead of Google's gets
        // `invalid_dpop_proof`; the retry takes the proof time from the
        // response's `Date` header.
        for _ in 0..2 {
            let error_code = result.body.error.as_deref();
            if error_code == Some("use_dpop_nonce")
                && result.nonce.is_some()
                && nonce != result.nonce
            {
                nonce = result.nonce.clone();
            } else if error_code == Some("invalid_dpop_proof")
                && iat.is_none()
                && result.server_time.is_some()
            {
                iat = result.server_time;
            } else {
                break;
            }
            result = self
                .post_refresh(
                    &credential.refresh,
                    &dpop_key,
                    nonce.as_deref(),
                    iat,
                    signal,
                )
                .await?;
        }
        let TokenResponseMeta {
            status,
            body,
            nonce: response_nonce,
            ..
        } = result;
        if status != 200 || body.access_token.is_none() {
            // Google's docs name these two as final: the grant expired (7
            // days) or was revoked, or the client is no longer allowed for
            // this token.
            if matches!(
                body.error.as_deref(),
                Some("invalid_grant") | Some("unauthorized_client")
            ) {
                return Err(error(SIGN_IN_AGAIN));
            }
            return Err(error(describe_token_error(
                "Google token refresh failed",
                status,
                &body,
            )));
        }
        // Keep Google's newest nonce, else the one this request just used
        // successfully.
        let dpop_nonce = response_nonce.or(nonce);
        let mut next = credential.clone();
        let expires = access_expiry(&body);
        next.access = body.access_token.unwrap_or_default();
        next.expires = expires;
        if let Some(dpop_nonce) = dpop_nonce {
            next.extra
                .insert("dpopNonce".to_owned(), Value::String(dpop_nonce));
        }
        Ok(next)
    }
}

struct SignInSession {
    verifier: String,
    nonce: String,
    dpop_key: EcPrivateJwk,
    redirect_uri: String,
}

/// The DPoP key from a stored credential. auth.json is read from disk, so its
/// shape is checked here.
fn read_dpop_key(credential: &OAuthCredential) -> Result<EcPrivateJwk, ModelsError> {
    let Some(value) = credential.extra.get("dpopKey") else {
        return Err(error(SIGN_IN_AGAIN));
    };
    let object = value.as_object().ok_or_else(|| error(SIGN_IN_AGAIN))?;
    let fields = ["kty", "crv", "x", "y", "d"];
    if !fields
        .iter()
        .all(|field| object.get(*field).is_some_and(Value::is_string))
    {
        return Err(error(SIGN_IN_AGAIN));
    }
    serde_json::from_value::<EcPrivateJwk>(value.clone()).map_err(|_| error(SIGN_IN_AGAIN))
}

fn describe_token_error(prefix: &str, status: u16, body: &TokenResponse) -> String {
    format!(
        "{prefix}: {status} {} {}",
        body.error.as_deref().unwrap_or(""),
        body.error_description.as_deref().unwrap_or("")
    )
    .trim()
    .to_owned()
}

/// Check the ID token's issuer, audience, expiry and nonce, as Google's docs
/// require.
fn check_id_token(id_token: Option<&str>, nonce: &str, client_id: &str) -> Result<(), ModelsError> {
    let Some(id_token) = id_token else {
        return Err(error("Google sign-in returned no ID token"));
    };
    // The token comes straight from Google's token endpoint over TLS, so the
    // claims are read without verifying the signature (OpenID Connect Core
    // 3.1.3.7).
    let payload = id_token.split('.').nth(1).unwrap_or_default();
    let claims = decode_base64url(payload)
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .unwrap_or(Value::Null);
    let issuer = claims.get("iss").and_then(Value::as_str);
    let issuer_ok =
        issuer == Some("https://accounts.google.com") || issuer == Some("accounts.google.com");
    let audience_ok = claims.get("aud").and_then(Value::as_str) == Some(client_id);
    let nonce_ok = claims.get("nonce").and_then(Value::as_str) == Some(nonce);
    let expires = claims
        .get("exp")
        .and_then(|value| value.as_f64())
        .unwrap_or(0.0);
    let not_expired = expires * 1000.0 > (now_ms() - 60_000) as f64;
    if !issuer_ok || !audience_ok || !nonce_ok || !not_expired {
        return Err(error(
            "Google sign-in returned an ID token that failed validation",
        ));
    }
    Ok(())
}

/// When the access token really expires. rpi refreshes 5 minutes before that
/// (`resolve.rs`), which is what Google's docs ask for.
fn access_expiry(body: &TokenResponse) -> i64 {
    now_ms() + (body.expires_in.unwrap_or(3599.0) * 1000.0) as i64
}

#[async_trait::async_trait]
impl OAuthAuth for GoogleAiUltraOAuth {
    fn name(&self) -> &str {
        "Google AI Ultra plan"
    }

    fn is_subscription(&self) -> bool {
        true
    }

    fn login_label(&self) -> Option<&str> {
        Some("Sign in with Google (AI Ultra)")
    }

    fn signed_in_label(&self) -> Option<&str> {
        Some("Google AI Ultra plan connected")
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        _options: Option<&LoginOptions>,
    ) -> Result<OAuthCredential, ModelsError> {
        self.login_flow(interaction).await
    }

    async fn refresh(
        &self,
        credential: &OAuthCredential,
        signal: Option<&CancellationToken>,
    ) -> Result<OAuthCredential, ModelsError> {
        self.refresh_token(credential, signal).await
    }

    async fn to_auth(&self, credential: &OAuthCredential) -> Result<ModelAuth, ModelsError> {
        let mut headers = crate::types::ProviderHeaders::new();
        headers.insert(
            "Authorization".to_owned(),
            Some(format!("Bearer {}", credential.access)),
        );
        Ok(ModelAuth {
            api_key: None,
            headers: Some(headers),
            base_url: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use futures::future::BoxFuture;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::auth::interaction::{AuthEvent, AuthPrompt};

    fn client() -> GoogleAiUltraClient {
        GoogleAiUltraClient::new("app-client", "app-secret")
    }

    fn now_seconds() -> i64 {
        now_ms() / 1000
    }

    fn id_token(nonce: &str, aud: &str, iss: &str, exp: i64) -> String {
        let header = base64url(br#"{"alg":"none","typ":"JWT"}"#);
        let payload = base64url(
            &serde_json::to_vec(&json!({
                "iss": iss,
                "aud": aud,
                "nonce": nonce,
                "exp": exp
            }))
            .expect("claims"),
        );
        format!("{header}.{payload}.sig")
    }

    // ---- scripted loopback token server ----

    #[derive(Debug, Clone)]
    struct CapturedTokenRequest {
        headers: Vec<(String, String)>,
        body: String,
    }

    impl CapturedTokenRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        }

        fn form(&self) -> HashMap<String, String> {
            url::form_urlencoded::parse(self.body.as_bytes())
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect()
        }
    }

    struct ScriptedTokenResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl ScriptedTokenResponse {
        fn json(status: u16, body: Value) -> Self {
            Self {
                status,
                headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                body: body.to_string(),
            }
        }

        fn with_header(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.to_owned(), value.to_owned()));
            self
        }
    }

    #[derive(Clone)]
    struct TokenServerHandle {
        url: String,
        requests: Arc<Mutex<Vec<CapturedTokenRequest>>>,
        responses: Arc<Mutex<Vec<ScriptedTokenResponse>>>,
    }

    impl TokenServerHandle {
        fn push_response(&self, response: ScriptedTokenResponse) {
            self.responses
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(response);
        }

        fn requests(&self) -> Vec<CapturedTokenRequest> {
            self.requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }
    }

    struct TokenServer {
        handle: TokenServerHandle,
        shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl Drop for TokenServer {
        fn drop(&mut self) {
            if let Some(shutdown) = self.shutdown.take() {
                let _ = shutdown.send(());
            }
        }
    }

    impl TokenServer {
        async fn start(responses: Vec<ScriptedTokenResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let responses = Arc::new(Mutex::new(responses));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let handler_responses = responses.clone();
            let handler_requests = requests.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = &mut shutdown_rx => break,
                        accepted = listener.accept() => {
                            let Ok((mut socket, _)) = accepted else { break };
                            let responses = handler_responses.clone();
                            let requests = handler_requests.clone();
                            tokio::spawn(async move {
                                let mut buffer = Vec::new();
                                let mut chunk = [0u8; 1024];
                                let header_end = loop {
                                    let Ok(read) = socket.read(&mut chunk).await else { return };
                                    if read == 0 {
                                        return;
                                    }
                                    buffer.extend_from_slice(&chunk[..read]);
                                    if let Some(position) = buffer
                                        .windows(4)
                                        .position(|window| window == b"\r\n\r\n")
                                    {
                                        break position + 4;
                                    }
                                };
                                let head =
                                    String::from_utf8_lossy(&buffer[..header_end]).to_string();
                                let mut lines = head.lines();
                                let _request_line = lines.next().unwrap_or_default();
                                let mut headers = Vec::new();
                                let mut content_length = 0usize;
                                for line in lines {
                                    if let Some((name, value)) = line.split_once(':') {
                                        let name = name.trim().to_ascii_lowercase();
                                        let value = value.trim().to_owned();
                                        if name == "content-length" {
                                            content_length = value.parse().unwrap_or(0);
                                        }
                                        headers.push((name, value));
                                    }
                                }
                                while buffer.len() < header_end + content_length {
                                    let Ok(read) = socket.read(&mut chunk).await else { return };
                                    if read == 0 {
                                        break;
                                    }
                                    buffer.extend_from_slice(&chunk[..read]);
                                }
                                let body = String::from_utf8_lossy(
                                    &buffer[header_end
                                        ..buffer.len().min(header_end + content_length)],
                                )
                                .to_string();
                                requests
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push(CapturedTokenRequest { headers, body });
                                let response = {
                                    let mut queue =
                                        responses.lock().unwrap_or_else(|e| e.into_inner());
                                    if queue.is_empty() {
                                        ScriptedTokenResponse::json(
                                            500,
                                            json!({"error": "unexpected"}),
                                        )
                                    } else {
                                        queue.remove(0)
                                    }
                                };
                                let mut raw = format!(
                                    "HTTP/1.1 {} OK\r\ncontent-length: {}\r\nconnection: close\r\n",
                                    response.status,
                                    response.body.len()
                                );
                                for (name, value) in &response.headers {
                                    raw.push_str(&format!("{name}: {value}\r\n"));
                                }
                                raw.push_str("\r\n");
                                raw.push_str(&response.body);
                                let _ = socket.write_all(raw.as_bytes()).await;
                            });
                        }
                    }
                }
            });
            Self {
                handle: TokenServerHandle {
                    url: format!("http://{addr}/token"),
                    requests,
                    responses,
                },
                shutdown: Some(shutdown_tx),
            }
        }

        fn handle(&self) -> TokenServerHandle {
            self.handle.clone()
        }
    }

    fn proof_header(dpop: &str) -> Value {
        let header = dpop.split('.').next().expect("header segment");
        let bytes = decode_base64url(header).expect("base64url header");
        serde_json::from_slice(&bytes).expect("header json")
    }

    fn proof_claims(dpop: &str) -> Value {
        let payload = dpop.split('.').nth(1).expect("payload segment");
        let bytes = decode_base64url(payload).expect("base64url payload");
        serde_json::from_slice(&bytes).expect("claims json")
    }

    fn proof_signature(dpop: &str) -> Vec<u8> {
        let signature = dpop.split('.').nth(2).expect("signature segment");
        decode_base64url(signature).expect("signature bytes")
    }

    fn dpop_proof(request: &CapturedTokenRequest) -> String {
        request.header("dpop").expect("DPoP header").to_owned()
    }

    fn credential_with_key(dpop_nonce: Option<&str>) -> OAuthCredential {
        let key = create_dpop_key().expect("key");
        let mut extra = Map::new();
        extra.insert(
            "dpopKey".to_owned(),
            serde_json::to_value(&key).expect("key json"),
        );
        if let Some(nonce) = dpop_nonce {
            extra.insert("dpopNonce".to_owned(), Value::String(nonce.to_owned()));
        }
        OAuthCredential {
            refresh: "refresh-token".to_owned(),
            access: "old".to_owned(),
            expires: 0,
            extra,
        }
    }

    // ---- DPoP key + proof ----

    #[test]
    fn dpop_key_exports_only_public_jwk_fields_and_signs_64_byte_es256() {
        let key = create_dpop_key().expect("key");
        assert_eq!(key.kty, "EC");
        assert_eq!(key.crv, "P-256");
        assert_eq!(decode_base64url(&key.x).expect("x").len(), 32);
        assert_eq!(decode_base64url(&key.y).expect("y").len(), 32);
        assert_eq!(decode_base64url(&key.d).expect("d").len(), 32);

        let proof = create_dpop_proof(&key, "jti-1", None, Some(1_700_000_000)).expect("proof");
        let header = proof_header(&proof);
        assert_eq!(header["typ"], json!("dpop+jwt"));
        assert_eq!(header["alg"], json!("ES256"));
        let jwk = header["jwk"].as_object().expect("jwk");
        let mut keys: Vec<&str> = jwk.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["crv", "kty", "x", "y"]);
        assert_eq!(jwk["kty"], json!("EC"));
        assert_eq!(jwk["crv"], json!("P-256"));

        let claims = proof_claims(&proof);
        assert_eq!(claims["jti"], json!("jti-1"));
        assert_eq!(claims["htm"], json!("POST"));
        assert_eq!(claims["htu"], json!(TOKEN_URL));
        assert_eq!(claims["iat"], json!(1_700_000_000));
        assert!(claims.get("nonce").is_none());

        let signature = proof_signature(&proof);
        assert_eq!(signature.len(), 64);
        let mut public = Vec::with_capacity(65);
        public.push(0x04);
        public.extend_from_slice(&decode_base64url(&key.x).expect("x"));
        public.extend_from_slice(&decode_base64url(&key.y).expect("y"));
        let public_key = ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_FIXED,
            &public,
        );
        let signing_input = proof.rsplit_once('.').expect("signature split").0;
        public_key
            .verify(signing_input.as_bytes(), &signature)
            .expect("DPoP signature verifies");
    }

    // ---- login ----

    struct ManualInteraction {
        events: Mutex<Vec<AuthEvent>>,
        auth_url: Mutex<Option<String>>,
        build_input: Box<dyn Fn(&url::Url) -> String + Send + Sync>,
    }

    impl AuthInteraction for ManualInteraction {
        fn prompt<'a>(
            &'a self,
            _prompt: AuthPrompt,
        ) -> crate::auth::types::BoxFutureSend<'a, Result<String, ModelsError>> {
            let auth_url = self
                .auth_url
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let url = url::Url::parse(auth_url.as_deref().unwrap_or_default()).expect("auth url");
            let input = (self.build_input)(&url);
            Box::pin(async move { Ok(input) })
        }

        fn notify(&self, event: AuthEvent) {
            if let AuthEvent::AuthUrl { url, .. } = &event {
                *self.auth_url.lock().unwrap_or_else(|e| e.into_inner()) = Some(url.clone());
            }
            self.events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(event);
        }
    }

    fn pasted_url_builder(
        build: impl Fn(&url::Url) -> String + Send + Sync + 'static,
    ) -> Box<dyn Fn(&url::Url) -> String + Send + Sync> {
        Box::new(build)
    }

    fn auth_params(auth_url: &url::Url) -> HashMap<String, String> {
        auth_url.query_pairs().into_owned().collect()
    }

    #[tokio::test]
    async fn rejects_a_pasted_url_without_the_sign_in_state_before_exchanging() {
        let server = TokenServer::start(Vec::new()).await;
        let oauth =
            GoogleAiUltraOAuth::with_endpoints(client(), AUTHORIZE_URL, &server.handle.url, 0);
        for build in [
            |params: &HashMap<String, String>| format!("{}?code=4%2F0Aabc", params["redirect_uri"]),
            |params: &HashMap<String, String>| {
                format!(
                    "{}?code=4%2F0Aabc&state=someone-else",
                    params["redirect_uri"]
                )
            },
        ] {
            let interaction = ManualInteraction {
                events: Mutex::new(Vec::new()),
                auth_url: Mutex::new(None),
                build_input: pasted_url_builder(move |url| build(&auth_params(url))),
            };
            let error = oauth
                .login(&interaction, None)
                .await
                .expect_err("state mismatch");
            assert_eq!(error.message, "Sign-in state mismatch");
        }
        assert!(server.handle.requests().is_empty());
    }

    #[tokio::test]
    async fn exchanges_the_decoded_code_from_a_matching_url_with_the_apps_client() {
        let server = TokenServer::start(vec![ScriptedTokenResponse::json(
            400,
            json!({"error": "invalid_grant"}),
        )])
        .await;
        let oauth =
            GoogleAiUltraOAuth::with_endpoints(client(), AUTHORIZE_URL, &server.handle.url, 0);
        let interaction = ManualInteraction {
            events: Mutex::new(Vec::new()),
            auth_url: Mutex::new(None),
            build_input: pasted_url_builder(|url| {
                let params = auth_params(url);
                format!(
                    "{}?state={}&code=4%2F0Aabc",
                    params["redirect_uri"], params["state"]
                )
            }),
        };
        let error = oauth
            .login(&interaction, None)
            .await
            .expect_err("token error");
        assert_eq!(error.message, "Google sign-in failed: 400 invalid_grant");

        let requests = server.handle.requests();
        assert_eq!(requests.len(), 1);
        let form = requests[0].form();
        assert_eq!(form.get("code").map(String::as_str), Some("4/0Aabc"));
        assert_eq!(
            form.get("client_id").map(String::as_str),
            Some("app-client")
        );
        assert_eq!(
            form.get("client_secret").map(String::as_str),
            Some("app-secret")
        );
        // The code-exchange proof uses the code's hash as jti.
        let proof = dpop_proof(&requests[0]);
        let mut hasher = Sha256::new();
        hasher.update(b"4/0Aabc");
        assert_eq!(
            proof_claims(&proof)["jti"],
            json!(base64url(&hasher.finalize()))
        );
    }

    #[tokio::test]
    async fn login_returns_credential_when_scope_and_id_token_are_valid() {
        let server = TokenServer::start(Vec::new()).await;
        let handle = server.handle();
        let response_handle = handle.clone();
        let oauth = GoogleAiUltraOAuth::with_endpoints(client(), AUTHORIZE_URL, &handle.url, 0);
        let interaction = ManualInteraction {
            events: Mutex::new(Vec::new()),
            auth_url: Mutex::new(None),
            build_input: pasted_url_builder(move |url| {
                let params = auth_params(url);
                let nonce = params["nonce"].clone();
                response_handle.push_response(ScriptedTokenResponse::json(
                    200,
                    json!({
                        "access_token": "new-access",
                        "refresh_token": "new-refresh",
                        "expires_in": 3599,
                        "scope": format!("openid email profile {QUOTA_SCOPE}"),
                        "id_token": id_token(
                            &nonce,
                            "app-client",
                            "https://accounts.google.com",
                            now_seconds() + 3600
                        )
                    }),
                ));
                format!(
                    "{}?state={}&code=code-ok",
                    params["redirect_uri"], params["state"]
                )
            }),
        };
        let credential = oauth.login(&interaction, None).await.expect("credential");
        assert_eq!(credential.access, "new-access");
        assert_eq!(credential.refresh, "new-refresh");
        assert!(credential.expires > now_ms());
        assert!(credential.extra.contains_key("dpopKey"));
        let requests = server.handle.requests();
        assert_eq!(requests.len(), 1);
        let proof = dpop_proof(&requests[0]);
        assert_eq!(proof_header(&proof)["alg"], json!("ES256"));
        assert_eq!(proof_signature(&proof).len(), 64);
    }

    #[test]
    fn id_token_validation_checks_issuer_audience_nonce_and_expiry() {
        let nonce = "nonce-1";
        let valid = id_token(
            nonce,
            "app-client",
            "https://accounts.google.com",
            now_seconds() + 3600,
        );
        check_id_token(Some(&valid), nonce, "app-client").expect("valid id token");
        for bad in [
            id_token(
                nonce,
                "other-client",
                "https://accounts.google.com",
                now_seconds() + 3600,
            ),
            id_token(
                nonce,
                "app-client",
                "https://evil.example",
                now_seconds() + 3600,
            ),
            id_token(
                "other-nonce",
                "app-client",
                "https://accounts.google.com",
                now_seconds() + 3600,
            ),
            id_token(
                nonce,
                "app-client",
                "https://accounts.google.com",
                now_seconds() - 3600,
            ),
        ] {
            assert_eq!(
                check_id_token(Some(&bad), nonce, "app-client")
                    .expect_err("bad id token")
                    .message,
                "Google sign-in returned an ID token that failed validation"
            );
        }
        assert_eq!(
            check_id_token(None, nonce, "app-client")
                .expect_err("missing id token")
                .message,
            "Google sign-in returned no ID token"
        );
        let short_issuer = id_token(
            nonce,
            "app-client",
            "accounts.google.com",
            now_seconds() + 3600,
        );
        check_id_token(Some(&short_issuer), nonce, "app-client").expect("short issuer");
    }

    #[tokio::test]
    async fn login_requires_the_peruserquota_scope() {
        let server = TokenServer::start(Vec::new()).await;
        let handle = server.handle();
        let response_handle = handle.clone();
        let oauth = GoogleAiUltraOAuth::with_endpoints(client(), AUTHORIZE_URL, &handle.url, 0);
        let interaction = ManualInteraction {
            events: Mutex::new(Vec::new()),
            auth_url: Mutex::new(None),
            build_input: pasted_url_builder(move |url| {
                let params = auth_params(url);
                response_handle.push_response(ScriptedTokenResponse::json(
                    200,
                    json!({
                        "access_token": "new-access",
                        "refresh_token": "new-refresh",
                        "expires_in": 3599,
                        "scope": "openid email profile"
                    }),
                ));
                format!(
                    "{}?state={}&code=code-ok",
                    params["redirect_uri"], params["state"]
                )
            }),
        };
        let error = oauth.login(&interaction, None).await.expect_err("scope");
        assert_eq!(
            error.message,
            "Google did not grant access to the Google AI Ultra plan. Try signing in again."
        );
    }

    #[tokio::test]
    async fn shows_the_unpaid_services_terms_right_after_the_sign_in_link() {
        let interaction = ManualInteraction {
            events: Mutex::new(Vec::new()),
            auth_url: Mutex::new(None),
            build_input: pasted_url_builder(|url| {
                let params = auth_params(url);
                format!("{}?state=other", params["redirect_uri"])
            }),
        };
        let oauth = GoogleAiUltraOAuth::with_endpoints(
            client(),
            AUTHORIZE_URL,
            "http://127.0.0.1:1/token",
            0,
        );
        let error = oauth
            .login(&interaction, None)
            .await
            .expect_err("state mismatch");
        assert_eq!(error.message, "Sign-in state mismatch");
        let events = interaction
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let kinds: Vec<&str> = events
            .iter()
            .map(|event| match event {
                AuthEvent::AuthUrl { .. } => "auth_url",
                AuthEvent::Info { .. } => "info",
                AuthEvent::DeviceCode { .. } => "device_code",
                AuthEvent::Progress { .. } => "progress",
            })
            .collect();
        assert_eq!(&kinds[..2], &["auth_url", "info"]);
        let AuthEvent::Info { links, .. } = &events[1] else {
            panic!("expected info event");
        };
        assert_eq!(
            links.as_deref(),
            Some(
                &[AuthInfoLink {
                    url: UNPAID_SERVICES_TERMS_URL.to_owned(),
                    label: Some("Unpaid Services terms".to_owned()),
                }][..]
            )
        );
    }

    #[derive(Default)]
    struct PendingInteraction {
        auth_url: Mutex<Option<String>>,
        notify: tokio::sync::Notify,
    }

    impl PendingInteraction {
        async fn wait_for_auth_url(&self) -> String {
            loop {
                if let Some(url) = self
                    .auth_url
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                {
                    return url;
                }
                self.notify.notified().await;
            }
        }
    }

    impl AuthInteraction for PendingInteraction {
        fn prompt<'a>(&'a self, _prompt: AuthPrompt) -> BoxFuture<'a, Result<String, ModelsError>> {
            Box::pin(async move { std::future::pending().await })
        }

        fn notify(&self, event: AuthEvent) {
            if let AuthEvent::AuthUrl { url, .. } = &event {
                *self.auth_url.lock().unwrap_or_else(|e| e.into_inner()) = Some(url.clone());
            }
            self.notify.notify_waiters();
        }
    }

    #[tokio::test]
    async fn loopback_callback_completes_the_sign_in() {
        let server = TokenServer::start(Vec::new()).await;
        let handle = server.handle();
        let response_handle = handle.clone();
        let oauth = Arc::new(GoogleAiUltraOAuth::with_endpoints(
            client(),
            AUTHORIZE_URL,
            &handle.url,
            0,
        ));
        let interaction = Arc::new(PendingInteraction::default());
        let login_handle = {
            let oauth = oauth.clone();
            let interaction = interaction.clone();
            tokio::spawn(async move { oauth.login(interaction.as_ref(), None).await })
        };
        let auth_url = interaction.wait_for_auth_url().await;
        let parsed = url::Url::parse(&auth_url).expect("auth url");
        let params = auth_params(&parsed);
        let redirect_uri = params["redirect_uri"].clone();
        let state = params["state"].clone();
        let nonce = params["nonce"].clone();
        response_handle.push_response(ScriptedTokenResponse::json(
            200,
            json!({
                "access_token": "cb-access",
                "refresh_token": "cb-refresh",
                "expires_in": 3599,
                "scope": format!("openid email profile {QUOTA_SCOPE}"),
                "id_token": id_token(
                    &nonce,
                    "app-client",
                    "https://accounts.google.com",
                    now_seconds() + 3600
                )
            }),
        ));
        let response = reqwest::get(format!("{redirect_uri}?code=cb-code&state={state}"))
            .await
            .expect("callback request");
        assert!(response.status().is_success());
        let credential = login_handle.await.expect("join").expect("callback login");
        assert_eq!(credential.access, "cb-access");
        assert_eq!(credential.refresh, "cb-refresh");
        let requests = server.handle.requests();
        assert_eq!(requests.len(), 1);
        let form = requests[0].form();
        assert_eq!(form.get("code").map(String::as_str), Some("cb-code"));
        assert_eq!(
            form.get("redirect_uri").map(String::as_str),
            Some(redirect_uri.as_str())
        );
    }

    // ---- refresh ----

    const SERVER_DATE: &str = "Wed, 25 Nov 2026 12:00:00 GMT";

    fn server_date_seconds() -> i64 {
        httpdate::parse_http_date(SERVER_DATE)
            .expect("date")
            .duration_since(std::time::UNIX_EPOCH)
            .expect("epoch")
            .as_secs() as i64
    }

    fn tokens_response() -> ScriptedTokenResponse {
        ScriptedTokenResponse::json(200, json!({"access_token": "new", "expires_in": 3599}))
    }

    #[tokio::test]
    async fn refresh_retries_once_with_googles_time_when_the_local_clock_is_ahead() {
        let server = TokenServer::start(vec![
            ScriptedTokenResponse::json(400, json!({"error": "invalid_dpop_proof"}))
                .with_header("date", SERVER_DATE),
            tokens_response().with_header("dpop-nonce", "n1"),
        ])
        .await;
        let oauth =
            GoogleAiUltraOAuth::with_endpoints(client(), AUTHORIZE_URL, &server.handle.url, 0);
        let credential = credential_with_key(None);
        let next = oauth.refresh(&credential, None).await.expect("refresh");
        let requests = server.handle.requests();
        assert_eq!(requests.len(), 2);
        let first = proof_claims(&dpop_proof(&requests[0]));
        let second = proof_claims(&dpop_proof(&requests[1]));
        assert_eq!(second["iat"], json!(server_date_seconds()));
        assert_ne!(first["jti"], second["jti"]);
        assert_eq!(next.access, "new");
        assert_eq!(
            next.extra.get("dpopNonce").and_then(Value::as_str),
            Some("n1")
        );
    }

    #[tokio::test]
    async fn refresh_handles_a_nonce_rejection_and_a_clock_rejection_in_one_refresh() {
        let server = TokenServer::start(vec![
            ScriptedTokenResponse::json(400, json!({"error": "use_dpop_nonce"}))
                .with_header("dpop-nonce", "n1")
                .with_header("date", SERVER_DATE),
            ScriptedTokenResponse::json(400, json!({"error": "invalid_dpop_proof"}))
                .with_header("date", SERVER_DATE),
            tokens_response(),
        ])
        .await;
        let oauth =
            GoogleAiUltraOAuth::with_endpoints(client(), AUTHORIZE_URL, &server.handle.url, 0);
        let credential = credential_with_key(None);
        let next = oauth.refresh(&credential, None).await.expect("refresh");
        let requests = server.handle.requests();
        assert_eq!(requests.len(), 3);
        let proofs: Vec<Value> = requests
            .iter()
            .map(|request| proof_claims(&dpop_proof(request)))
            .collect();
        assert!(proofs[0].get("nonce").is_none());
        assert_eq!(proofs[1]["nonce"], json!("n1"));
        assert_eq!(proofs[2]["nonce"], json!("n1"));
        assert_eq!(proofs[2]["iat"], json!(server_date_seconds()));
        assert_eq!(next.access, "new");
    }

    #[tokio::test]
    async fn refresh_keeps_the_nonce_that_worked_when_the_response_sends_none() {
        let server = TokenServer::start(vec![
            ScriptedTokenResponse::json(400, json!({"error": "use_dpop_nonce"}))
                .with_header("dpop-nonce", "n2"),
            tokens_response(),
        ])
        .await;
        let oauth =
            GoogleAiUltraOAuth::with_endpoints(client(), AUTHORIZE_URL, &server.handle.url, 0);
        let credential = credential_with_key(Some("n1"));
        let next = oauth.refresh(&credential, None).await.expect("refresh");
        assert_eq!(
            next.extra.get("dpopNonce").and_then(Value::as_str),
            Some("n2")
        );
        let requests = server.handle.requests();
        assert_eq!(
            proof_claims(&dpop_proof(&requests[0]))["nonce"],
            json!("n1")
        );
        assert_eq!(
            proof_claims(&dpop_proof(&requests[1]))["nonce"],
            json!("n2")
        );
    }

    #[tokio::test]
    async fn refresh_asks_to_sign_in_again_on_invalid_grant_and_unauthorized_client() {
        for error_code in ["invalid_grant", "unauthorized_client"] {
            let server = TokenServer::start(vec![ScriptedTokenResponse::json(
                400,
                json!({"error": error_code}),
            )])
            .await;
            let oauth =
                GoogleAiUltraOAuth::with_endpoints(client(), AUTHORIZE_URL, &server.handle.url, 0);
            let error = oauth
                .refresh(&credential_with_key(None), None)
                .await
                .expect_err("final error");
            assert_eq!(error.message, SIGN_IN_AGAIN);
        }
    }

    #[tokio::test]
    async fn refresh_gives_up_after_one_clock_retry() {
        let server = TokenServer::start(vec![
            ScriptedTokenResponse::json(400, json!({"error": "invalid_dpop_proof"}))
                .with_header("date", SERVER_DATE),
            ScriptedTokenResponse::json(400, json!({"error": "invalid_dpop_proof"}))
                .with_header("date", SERVER_DATE),
        ])
        .await;
        let oauth =
            GoogleAiUltraOAuth::with_endpoints(client(), AUTHORIZE_URL, &server.handle.url, 0);
        let error = oauth
            .refresh(&credential_with_key(None), None)
            .await
            .expect_err("gives up");
        assert_eq!(
            error.message,
            "Google token refresh failed: 400 invalid_dpop_proof"
        );
        assert_eq!(server.handle.requests().len(), 2);
    }

    #[tokio::test]
    async fn refresh_rejects_a_stored_credential_without_a_valid_dpop_key() {
        let credential = OAuthCredential {
            refresh: "refresh-token".to_owned(),
            access: "old".to_owned(),
            expires: 0,
            extra: Map::new(),
        };
        let oauth = GoogleAiUltraOAuth::new(client());
        let error = oauth
            .refresh(&credential, None)
            .await
            .expect_err("missing key");
        assert_eq!(error.message, SIGN_IN_AGAIN);
    }

    #[tokio::test]
    async fn to_auth_returns_a_plain_bearer_header_without_dpop() {
        let oauth = GoogleAiUltraOAuth::new(client());
        let credential = credential_with_key(None);
        let auth = oauth.to_auth(&credential).await.expect("auth");
        assert!(auth.api_key.is_none());
        assert_eq!(
            auth.headers
                .as_ref()
                .and_then(|headers| headers.get("Authorization"))
                .and_then(|value| value.as_deref()),
            Some("Bearer old")
        );
        assert!(
            auth.headers
                .as_ref()
                .is_some_and(|headers| !headers.keys().any(|key| key.eq_ignore_ascii_case("dpop")))
        );
    }
}
