//! Native sign-in against Pocket ID, through dumpster-kit's OIDC module.
//!
//! Opt-in by configuration, exactly as [`crate::access`] is: setting any `PKDUMP_OIDC_*`
//! variable enables it, and an incomplete set is a startup failure rather than a quiet skip.
//! Unconfigured, the app serves as it always has (CI, tests, local development).
//!
//! When on, every human path — the SPA, its assets and `/api` — requires a session for a member
//! of `PKDUMP_OIDC_REQUIRED_GROUP` (`poke-users`). The machine paths in [`MACHINE_PATHS`] are
//! served without one, and are the only ones.
//!
//! A request that can change something must also come from the site's own origin; see
//! [`same_origin_layer`].
//!
//! # The automation paths
//!
//! * `/health` — liveness; returns `ok`.
//! * `/api/backup-status` — backup freshness timestamps, read by `alarm-status.sh` from plain
//!   localhost. It was already the one `/api` route outside authentication
//!   ([`crate::routes::public_api_router`]).
//!
//! Nothing here carries a Cloudflare service token, so there is no Access app to keep narrow and
//! no bearer token to mint: both paths expose no tenant data, were already unauthenticated, and
//! stay so. Anything added to this list must meet the same bar.
//!
//! The heartbeat (`deploy/heartbeat.sh`) probes `PKDUMP_HEARTBEAT_URL` and wants a 200; `/` now
//! answers a redirect to sign-in, so that host setting should name `/health`.
//!
//! # Closing `/health` (sp-8pjx8m)
//!
//! With `PKDUMP_HEALTH_REQUIRE_AUTH=1` (default `0`) `/health` leaves [`MACHINE_PATHS`] and needs
//! one of: a session in the required group, or a Pocket ID `client_credentials` bearer token whose
//! client id is on `PKDUMP_OIDC_BEARER_CLIENT_IDS` (see [`Machine`]). A bearer token reaches
//! `/health` and nothing else: on any other path it is a 401, so a machine credential can never
//! read user data.
//!
//! There is no loopback exemption, because it cannot hold: behind the rootless podman publish
//! (`127.0.0.1:8090:8080`) the container never sees a loopback peer, and the tunnel arrives from
//! the same host port, so an address cannot tell a host probe from the internet. Every host-local
//! probe (`deploy/heartbeat.sh`) carries a token from the host's machine client, through
//! `deploy/health-probe-lib.sh`.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use dumpster_kit_oidc::{Oidc, OidcConfig};
use dumpster_kit_tenancy::machine::{MachineConfig as KitMachineConfig, MachineVerifier};
use serde::Deserialize;

pub use dumpster_kit_oidc::SessionUser;

/// Path prefixes served without a session. See the module docs.
pub const MACHINE_PATHS: [&str; 2] = ["/health", "/api/backup-status"];

const PREFIX: &str = "PKDUMP";

/// The configuration, when any `PKDUMP_OIDC_*` variable is present. `Err` for an incomplete set.
pub fn config_if_configured() -> anyhow::Result<Option<OidcConfig>> {
    config_from(|k| std::env::var(k).ok(), std::env::vars().map(|(k, _)| k))
}

pub(crate) fn config_from(
    get: impl Fn(&str) -> Option<String>,
    names: impl Iterator<Item = String>,
) -> anyhow::Result<Option<OidcConfig>> {
    let marker = format!("{PREFIX}_OIDC_");
    if !names.into_iter().any(|n| n.starts_with(&marker)) {
        return Ok(None);
    }
    let health_closed = flag_from(&get, HEALTH_FLAG)?;
    let mut cfg = OidcConfig::from_lookup(PREFIX, get)?;
    for p in MACHINE_PATHS {
        if health_closed && p == "/health" {
            continue;
        }
        if !cfg.bypass_paths.iter().any(|b| b == p) {
            cfg.bypass_paths.push(p.to_string());
        }
    }
    Ok(Some(cfg))
}

const HEALTH_FLAG: &str = "PKDUMP_HEALTH_REQUIRE_AUTH";
const BEARER_IDS: &str = "PKDUMP_OIDC_BEARER_CLIENT_IDS";
const BEARER_AUDIENCE: &str = "PKDUMP_OIDC_BEARER_AUDIENCE";

/// `0` or `1`; unset is `0`. Anything else is a startup error, because a typo on a switch that
/// opens or closes a route must not be read as either.
fn flag_from(get: &impl Fn(&str) -> Option<String>, name: &str) -> anyhow::Result<bool> {
    match get(name).as_deref().map(str::trim) {
        None | Some("") | Some("0") => Ok(false),
        Some("1") => Ok(true),
        Some(v) => anyhow::bail!("{name} must be 0 or 1, got {v:?}"),
    }
}

/// Machine-caller settings: whether `/health` is closed, and which Pocket ID clients may reach it.
#[derive(Clone, Debug, Default)]
pub struct MachineConfig {
    pub health_requires_auth: bool,
    pub client_ids: Vec<String>,
    pub audience: Option<String>,
}

pub fn machine_config() -> anyhow::Result<MachineConfig> {
    machine_config_from(|k| std::env::var(k).ok())
}

pub(crate) fn machine_config_from(
    get: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<MachineConfig> {
    let client_ids: Vec<String> = get(BEARER_IDS)
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let audience = get(BEARER_AUDIENCE)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if !client_ids.is_empty() && audience.is_none() {
        anyhow::bail!("{BEARER_IDS} is set, so {BEARER_AUDIENCE} is required");
    }
    Ok(MachineConfig {
        health_requires_auth: flag_from(&get, HEALTH_FLAG)?,
        client_ids,
        audience,
    })
}

/// Verifier for `client_credentials` access tokens, and the `/health` gate built on it.
pub struct Machine {
    cfg: MachineConfig,
    required_group: String,
    verifier: Option<Arc<MachineVerifier>>,
}

#[derive(Deserialize)]
struct Discovery {
    jwks_uri: String,
}

impl Machine {
    /// Fetch discovery and prime the JWKS when any client is allow-listed. A failure is a
    /// failed startup.
    pub async fn connect(
        cfg: MachineConfig,
        issuer: &str,
        required_group: &str,
    ) -> anyhow::Result<Arc<Machine>> {
        let issuer = issuer.trim_end_matches('/').to_string();
        let verifier = if cfg.client_ids.is_empty() {
            None
        } else {
            let http = reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()?;
            let url = format!("{issuer}/.well-known/openid-configuration");
            let disc: Discovery = http
                .get(&url)
                .send()
                .await
                .and_then(|r| r.error_for_status())?
                .json()
                .await?;
            let audience = cfg.audience.clone().unwrap_or_default();
            Some(
                MachineVerifier::new(KitMachineConfig {
                    issuer: issuer.clone(),
                    audience,
                    jwks_url: disc.jwks_uri,
                    allowed_clients: cfg.client_ids.clone(),
                })
                .await?,
            )
        };
        Ok(Arc::new(Machine {
            cfg,
            required_group: required_group.to_string(),
            verifier,
        }))
    }

    /// The client id of a valid, unexpired token for our audience and issuer, if allow-listed.
    /// The client id of a token the kit's verifier admits: signature, issuer, expiry, audience
    /// and the allow-list. Every refusal is the same answer here.
    async fn admit(&self, token: &str) -> Option<String> {
        let id = self.verifier.as_ref()?.verify(token).await.ok()?;
        Some(id.client_id().to_string())
    }

    fn synthetic_user(&self, id: String) -> dumpster_kit_oidc::SessionUser {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        dumpster_kit_oidc::SessionUser {
            sub: id.clone(),
            email: String::new(),
            name: id,
            groups: vec![self.required_group.clone()],
            exp: now + 60,
            // Never sealed into a cookie, so nothing renews it: its life is the 60s above.
            signed_in: now,
        }
    }

    /// Outermost auth layer, wrapped around [`Oidc::layer`]. See the module docs.
    pub async fn layer(State(m): State<Arc<Machine>>, mut req: Request, next: Next) -> Response {
        let is_health = req.uri().path() == "/health";
        let bearer = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::to_string);
        if let Some(token) = bearer {
            if !is_health {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            return match m.admit(&token).await {
                Some(id) => {
                    req.extensions_mut().insert(m.synthetic_user(id));
                    next.run(req).await
                }
                None => StatusCode::UNAUTHORIZED.into_response(),
            };
        }
        if is_health && m.cfg.health_requires_auth {
            let r = next.run(req).await;
            // The session layer answers a signed-out GET with a redirect to sign-in; a probe
            // has no browser to send there.
            return if r.status().is_redirection() {
                StatusCode::UNAUTHORIZED.into_response()
            } else {
                r
            };
        }
        next.run(req).await
    }
}

/// The site's own origin (scheme, host and any non-default port), as a browser spells it in
/// `Origin`, taken from the configured redirect URL.
pub(crate) fn own_origin(redirect_url: &str) -> anyhow::Result<Arc<str>> {
    let origin = reqwest::Url::parse(redirect_url)?.origin();
    if !origin.is_tuple() {
        // An opaque origin is spelled `null`, which any sandboxed page can send.
        anyhow::bail!("{PREFIX}_OIDC_REDIRECT_URL must be an http or https URL");
    }
    Ok(origin.ascii_serialization().into())
}

/// Refuse, with a 403, a request that can change something unless it came from this site's own
/// origin: a session cookie is sent from any site under the same domain. `Origin` decides; where
/// it is missing, `Sec-Fetch-Site: same-origin` is accepted; with neither it is refused. The
/// request's `Host` is never consulted.
///
/// Mounted inside the session layer, so a signed-out request is still a 401, and not over
/// `/auth/*`, which the OIDC module mounts itself.
pub(crate) async fn same_origin_layer(
    State(own): State<Arc<str>>,
    req: Request,
    next: Next,
) -> Response {
    let reads_only = [Method::GET, Method::HEAD, Method::OPTIONS].contains(req.method());
    let headers = req.headers();
    let from_here = match headers.get(header::ORIGIN) {
        Some(origin) => origin.as_bytes() == own.as_bytes(),
        None => headers
            .get("sec-fetch-site")
            .is_some_and(|v| v == "same-origin"),
    };
    if reads_only || from_here {
        next.run(req).await
    } else {
        (StatusCode::FORBIDDEN, "cross-origin request refused").into_response()
    }
}

/// Fetch discovery and prime the JWKS. A failure is a failed startup.
pub async fn connect(cfg: OidcConfig) -> anyhow::Result<Arc<Oidc>> {
    Ok(Oidc::discover(cfg).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn nothing_set_is_not_configured() {
        let r = config_from(lookup(&[]), ["PATH".to_string()].into_iter()).unwrap();
        assert!(r.is_none());
    }

    #[test]
    fn the_own_origin_is_the_redirect_urls_as_a_browser_spells_it() {
        for (url, origin) in [
            (
                "https://Poke.Example:443/auth/callback",
                "https://poke.example",
            ),
            (
                "http://localhost:8090/auth/callback",
                "http://localhost:8090",
            ),
        ] {
            assert_eq!(&*own_origin(url).unwrap(), origin);
        }
        assert!(own_origin("app:/auth/callback").is_err());
    }

    #[test]
    fn a_partial_set_is_a_startup_error_naming_what_is_missing() {
        let err = config_from(
            lookup(&[("PKDUMP_OIDC_ISSUER", "https://id.example")]),
            ["PKDUMP_OIDC_ISSUER".to_string()].into_iter(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("PKDUMP_OIDC_CLIENT_ID"), "{err}");
    }

    #[test]
    fn a_full_set_always_carries_the_machine_paths() {
        let cfg = config_from(
            lookup(&[
                ("PKDUMP_OIDC_ISSUER", "https://id.example"),
                ("PKDUMP_OIDC_CLIENT_ID", "c"),
                ("PKDUMP_OIDC_CLIENT_SECRET", "s"),
                (
                    "PKDUMP_OIDC_REDIRECT_URL",
                    "https://poke.example/auth/callback",
                ),
                ("PKDUMP_OIDC_REQUIRED_GROUP", "poke-users"),
                (
                    "PKDUMP_OIDC_COOKIE_KEY",
                    "0000000000000000000000000000000000000000000000000000000000000000",
                ),
            ]),
            ["PKDUMP_OIDC_ISSUER".to_string()].into_iter(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(cfg.required_group, "poke-users");
        for p in MACHINE_PATHS {
            assert!(cfg.bypass_paths.iter().any(|b| b == p), "{p}");
        }
    }
}
