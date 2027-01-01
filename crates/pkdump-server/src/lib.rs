//! `pkdump-server` — the Axum HTTP application for PokeDumpster.
//!
//! Holds one collection-database connection per tenant (with the shared
//! catalog attached) behind a mutex; a tenant's requests are serialised,
//! which is fine for a personal collection tracker. The JSON API lives under
//! `/api`; every other path is served from the SvelteKit static build,
//! falling back to `index.html` so the SPA handles client-side routing.
//!
//! Which tenant a request is served as is decided by [`tenant`], once, in a
//! middleware — and by default there is only one, exactly as before.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Router, middleware, routing::get};
use rusqlite::Connection;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{NotForContentType, Predicate, SizeAbove};
use tower_http::services::{ServeDir, ServeFile};

use pkdump_core::query::KeywordRegistry;
use pkdump_db::DbError;
use pkdump_db::search_meta::SearchFlag;

pub mod access;
pub mod oidc;
mod routes;
pub mod tenant;

use tenant::Tenants;

/// Shared application state: the collection databases this process may serve
/// plus the immutable search registry/flags loaded once at startup.
///
/// Note what is *not* here: a connection. Reaching a database goes through
/// [`Tenants::connection`] with a [`tenant::TenantId`] that only the
/// resolution middleware can mint, so there is no ambient default collection
/// for a handler to pick up by accident.
#[derive(Clone)]
pub struct AppState {
    tenants: Arc<Tenants>,
    registry: Arc<KeywordRegistry>,
    flags: Arc<Vec<SearchFlag>>,
    /// The data dir — read by `/api/backup-status` for the `.backup-last-ok`
    /// freshness marker the host-side Layer 1 checker writes (ivq.5).
    data_dir: Arc<PathBuf>,
    /// Cloudflare Access JWT validation state (JWKS cache + config). `None`
    /// when Access is not configured — the layer passes all requests through.
    pub(crate) access: Option<Arc<access::AccessState>>,
}

/// An error rendered as an HTTP response. `DbError::NotFound` → 404,
/// `DbError::Conflict` → 409, `DbError::Import` → 400, everything else → 500.
#[derive(Debug)]
pub struct AppError(StatusCode, String);

impl AppError {
    fn internal(msg: impl Into<String>) -> Self {
        AppError(StatusCode::INTERNAL_SERVER_ERROR, msg.into())
    }

    /// A 400 whose body is JSON the frontend reads: `{error, position}` for a
    /// query-language parse error, `{error}` alone for everything else.
    fn bad_request(body: impl Into<String>) -> Self {
        AppError(StatusCode::BAD_REQUEST, body.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

impl From<DbError> for AppError {
    fn from(e: DbError) -> Self {
        let code = match e {
            DbError::NotFound(_) => StatusCode::NOT_FOUND,
            DbError::Conflict(_) => StatusCode::CONFLICT,
            DbError::Import(_) => StatusCode::BAD_REQUEST,
            DbError::Invalid(_) => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        AppError(code, e.to_string())
    }
}

impl From<tokio::task::JoinError> for AppError {
    fn from(e: tokio::task::JoinError) -> Self {
        AppError::internal(format!("background task failed: {e}"))
    }
}

/// Run a blocking database closure on the connection without holding the
/// async executor. The closure receives `&mut Connection` so it works with
/// both read and write repository functions.
///
/// This is the only route from a handler to a database, and it takes the
/// tenant from the request scope rather than from anything the handler
/// passes in — that is what makes cross-tenant access unreachable from
/// route code rather than merely unusual. A request that never went through
/// the resolution middleware errors here; it does not get a default.
async fn blocking<T, F>(state: &AppState, f: F) -> Result<T, AppError>
where
    F: FnOnce(&mut Connection) -> Result<T, DbError> + Send + 'static,
    T: Send + 'static,
{
    let id = tenant::current()?;
    let tenants = state.tenants.clone();
    let result = tokio::task::spawn_blocking(move || {
        let conn = tenants.connection(&id)?;
        let mut guard = conn.lock().expect("connection mutex poisoned");
        f(&mut guard)
    })
    .await?;
    Ok(result?)
}

/// Responses smaller than this are sent uncompressed. (A response of exactly
/// this size is compressed — `SizeAbove` is inclusive — and a response whose
/// size is not known up front is compressed too, since there is nothing to
/// compare.)
///
/// Compression is not free — it costs CPU on this box and a decompress on the
/// client, and it replaces a known `content-length` with a chunked body. Under
/// ~1 KB there is nothing to buy with that: the response already fits inside a
/// single ~1460-byte TCP segment, so squeezing it does not remove a round trip,
/// and gzip's own header/trailer can make a very short body *larger*. 1 KB is
/// the first size where the saving is real, and it leaves every small JSON
/// answer in the API (`/api/backup-status`, a 204, an error envelope)
/// untouched.
///
/// The big payloads this exists for are three to four orders of magnitude
/// above it — the catalog-wide `/api/collection/search` is ~44 MB raw — so the
/// exact threshold only decides the fate of responses where it does not matter.
const COMPRESS_MIN_BYTES: u16 = 1024;

/// Response compression for the whole app.
///
/// Every response left this process uncompressed until now, including the
/// catalog-wide search body. JSON of that shape compresses about 9x, which is
/// the difference between a result set the browser can hold and one it cannot.
///
/// Three decisions are baked in here:
///
/// * **Algorithms: gzip and br, chosen by the client.** The layer reads
///   `Accept-Encoding` and picks; it never forces one. Brotli usually beats
///   gzip on JSON and every current browser offers it, while gzip is the
///   universal floor for anything else (`curl`, a script, an old client). A
///   request that offers neither — or no `Accept-Encoding` at all — gets the
///   same valid uncompressed bytes it got before. zstd and deflate are
///   deliberately absent: deflate is redundant with gzip and nothing prefers
///   it, and zstd's marginal win over br does not pay for a second native
///   dependency.
/// * **Never images.** `/sym`, `/rarity` and the rest serve PNG and JPEG,
///   which are already compressed; running them through gzip spends CPU to
///   make the payload *bigger*. `NotForContentType::IMAGES` excludes anything
///   `image/*`, which sweeps up `image/svg+xml` too — those are text and would
///   compress well, but every SVG shipped here is under a kilobyte and would
///   fall below the size floor anyway.
/// * **A size floor.** See [`COMPRESS_MIN_BYTES`].
///
/// It sits on the outermost router, so it covers the SPA shell and the
/// SvelteKit bundle under `/_app` as well as `/api`. Nothing here buffers a
/// whole body to compress it — the layer wraps the body and compresses as it
/// streams — so `/api/export/*`, which hands back a full collection dump,
/// costs no more memory than it did before.
// The predicate type is an opaque `And` tower of the four rules below; naming
// it buys nothing. `Clone`/`Send`/`Sync` come from `Predicate` itself.
fn compression() -> CompressionLayer<impl Predicate + 'static> {
    CompressionLayer::new().gzip(true).br(true).compress_when(
        SizeAbove::new(COMPRESS_MIN_BYTES)
            .and(NotForContentType::IMAGES)
            .and(NotForContentType::SSE)
            .and(NotForContentType::GRPC),
    )
}

/// Build the Axum router. `/health` and `/api/*` are handled by Rust; the
/// SvelteKit bundle under `/_app` and `/robots.txt` are served as files;
/// every other path returns the SPA's `index.html` so SvelteKit handles
/// client-side routing.
fn app(
    state: AppState,
    static_dir: PathBuf,
    data_dir: PathBuf,
    // The sign-in layer and the site's own origin (`oidc::own_origin`).
    oidc: Option<(Arc<dumpster_kit_oidc::Oidc>, Arc<str>)>,
    machine: Option<Arc<oidc::Machine>>,
) -> Router {
    let index_html = std::fs::read_to_string(static_dir.join("index.html")).unwrap_or_else(|_| {
        "<!doctype html><title>PokeDumpster</title><body>\
             Frontend not built — run <code>npm run build</code> in frontend/.\
             </body>"
            .to_string()
    });
    let spa = move || {
        let html = index_html.clone();
        async move { axum::response::Html(html) }
    };
    // `route_layer`, not `layer`: resolution runs for API routes that match,
    // and an unmatched `/api/...` path still falls through to the SPA
    // fallback exactly as it did before.
    //
    // The identity source decides the tenant layers (sp-xnr4k9). With native sign-in on, the
    // tenant resolves from the signed-in session the OIDC layer (wrapped around everything
    // below) put in the request, as dumpstar's `session_tenant` does, and the Cloudflare Access
    // layer is NOT mounted: Access is no longer in front of the site, so requiring its token
    // refused every signed-in call. With sign-in off, the Access layer (outermost `route_layer`,
    // so it runs first) verifies the JWT before the tenant layer reads the identity it scoped.
    //
    // Public `/api` routes (see `routes::public_api_router`) are mounted
    // separately, without the auth layers, so they remain reachable from
    // plain localhost — e.g. `alarm-status.sh` reading `/api/backup-status`.
    let authenticated_api = if oidc.is_some() {
        routes::authenticated_api_router().route_layer(middleware::from_fn_with_state(
            state.clone(),
            tenant::session_layer,
        ))
    } else {
        routes::authenticated_api_router()
            .route_layer(middleware::from_fn_with_state(state.clone(), tenant::layer))
            .route_layer(middleware::from_fn_with_state(state.clone(), access::layer))
    };
    let public_api = routes::public_api_router();
    let router = Router::new()
        .route("/health", get(|| async { "ok" }))
        .nest("/api", authenticated_api)
        .nest("/api", public_api)
        .nest_service("/_app", ServeDir::new(static_dir.join("_app")))
        // Static-asset directories carried in by adapter-static. Each needs
        // an explicit nest_service so they don't fall through to the SPA
        // fallback (which would return index.html and the browser would
        // render the icon as a broken HTML "image").
        .nest_service("/rarity", ServeDir::new(static_dir.join("rarity")))
        .nest_service("/energy", ServeDir::new(static_dir.join("energy")))
        .nest_service("/sets", ServeDir::new(static_dir.join("sets")))
        // Trimmed-and-resized set symbol glyphs written by the ingest
        // pipeline's symbols phase. Lives on the data volume so it
        // rebuilds from upstream alongside shared.sqlite, not in the
        // baked-in image static dir.
        .nest_service("/sym", ServeDir::new(data_dir.join("symbols")))
        .route_service("/robots.txt", ServeFile::new(static_dir.join("robots.txt")))
        // Without these the SPA fallback answers with index.html and the tab
        // icon is a broken HTML "image".
        .route_service(
            "/favicon.svg",
            ServeFile::new(static_dir.join("favicon.svg")),
        )
        .route_service(
            "/favicon-32.png",
            ServeFile::new(static_dir.join("favicon-32.png")),
        )
        .route_service(
            "/apple-touch-icon.png",
            ServeFile::new(static_dir.join("apple-touch-icon.png")),
        )
        .with_state(state)
        .fallback(get(spa));
    // Native sign-in, when configured: a session for every path but `oidc::MACHINE_PATHS`
    // (and `/auth/*`, which the module mounts). Wrapped around everything above, the SPA and
    // its assets included, so a signed-out browser never sees the app — only the redirect.
    let router = match oidc {
        Some((o, own)) => {
            // Inside the session layer, and over every route above (sp-iserli).
            let router = router.layer(middleware::from_fn_with_state(own, oidc::same_origin_layer));
            let router = router.layer(middleware::from_fn_with_state(o.clone(), sign_in_gate));
            // Outside the session layer: it decides bearer tokens and the closed `/health`.
            let router = match machine {
                Some(m) => router.layer(middleware::from_fn_with_state(m, oidc::Machine::layer)),
                None => router,
            };
            router.merge(o.router())
        }
        None => router,
    };
    // Outermost, so it sees the final response of every route above.
    router.layer(compression())
}

/// Require an OIDC session on every path but the bypass list and `/auth/*` (the kit's layer). An
/// `/api` call without a session is a 401, never the kit's redirect to sign-in, as in dumpstar's
/// `sign_in_gate`: the SPA's `fetch` cannot follow a cross-origin sign-in page, and a 401 is the
/// one answer that means "no session, no tenant".
async fn sign_in_gate(
    axum::extract::State(oidc): axum::extract::State<Arc<dumpster_kit_oidc::Oidc>>,
    req: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    let is_api = req.uri().path() == "/api" || req.uri().path().starts_with("/api/");
    let resp = dumpster_kit_oidc::Oidc::layer(axum::extract::State(oidc), req, next).await;
    if is_api && resp.status().is_redirection() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    resp
}

/// Everything `pkdump serve` needs to stand the HTTP app up.
pub struct ServeConfig {
    /// The tenant this process serves when `multi_tenant` is off — i.e.
    /// `$PKDUMP_USER` — and the collection database it resolves to.
    pub tenant: String,
    pub user_db: PathBuf,
    /// The directory holding one database per tenant, and the registry that
    /// says which of them a handle is served from. Read only when
    /// `multi_tenant` is on; `tenant`/`user_db` are ignored in that mode.
    pub tenants_dir: PathBuf,
    pub registry_db: PathBuf,
    pub shared_db: PathBuf,
    pub static_dir: PathBuf,
    pub data_dir: PathBuf,
    pub host: IpAddr,
    pub port: u16,
    /// Per-request tenant resolution. **Off unless explicitly switched on.**
    /// There is no authentication in front of it, so an instance with this
    /// on lets any caller name any tenant — see `deploy/TENANTS.md`.
    pub multi_tenant: bool,
    /// Cloudflare Access configuration. `None` when Access is not configured —
    /// the authentication layer is skipped and the server starts without it.
    /// When `Some`, all three fields are required and a JWKS fetch failure is a
    /// startup failure. See `access::config_if_configured`.
    pub access: Option<access::AccessConfig>,
    /// Pocket ID sign-in. `None` when no `PKDUMP_OIDC_*` variable is set. When `Some`, it is
    /// the identity source: `/api` resolves the tenant from the session and `access` is ignored
    /// (sp-xnr4k9). See `oidc::config_if_configured`.
    pub oidc: Option<dumpster_kit_oidc::OidcConfig>,
    /// Bearer tokens and the closed `/health` (sp-8pjx8m). Read only when `oidc` is on.
    pub machine: oidc::MachineConfig,
}

/// Refuse multi-tenant mode when no identity source is configured.
///
/// Multi-tenant resolution needs a verified email to look up in the registry. It comes from
/// one of two sources: an OIDC (Pocket ID) session when native sign-in is configured, which
/// takes precedence, or else a Cloudflare Access JWT. With neither, nothing can name a tenant,
/// so multi-tenant mode would refuse every request; it refuses to start instead. No fallback.
///
/// Single-tenant mode is unaffected — the tenant is fixed at startup and no
/// identity is required.
fn check_multitenant_access(
    multi_tenant: bool,
    access_configured: bool,
    oidc_configured: bool,
) -> anyhow::Result<()> {
    if !multi_tenant || access_configured || oidc_configured {
        return Ok(());
    }
    anyhow::bail!(
        "refusing to start: multi-tenant resolution is on but no identity source is \
         configured.\n\
         \n\
         In multi-tenant mode the signed-in email determines which tenant's collection is \
         served. It comes from native sign-in (PKDUMP_OIDC_*) or, with sign-in off, from a \
         Cloudflare Access JWT. With neither configured every request would be refused.\n\
         \n\
         Configure PKDUMP_OIDC_*, or set {} and {} (and optionally {}), or drop \
         --multi-tenant / PKDUMP_MULTITENANT.",
        access::TEAM_DOMAIN_ENV,
        access::AUD_ENV,
        access::JWKS_URL_ENV,
    )
}

/// Start the HTTP server. In single-tenant mode the collection database is
/// opened up front — so a missing catalog (`pkdump setup` not run) fails at
/// startup rather than on the first request.
pub async fn serve(cfg: ServeConfig) -> anyhow::Result<()> {
    // Access config must be present when multi-tenant is on.
    check_multitenant_access(cfg.multi_tenant, cfg.access.is_some(), cfg.oidc.is_some())?;
    // Idempotent shared-catalog convergence on startup. `pkdump setup` and
    // the nightly `pkdump-lake-derive shared` normally own shared schema —
    // the refresh used to be on that list and is not since pd-lunn, because
    // it opens the catalog read-only now — but a binary upgrade can ship a
    // data-only migration (e.g. seeding a new variant) that must be applied
    // before the server starts serving requests.
    //
    // `open_shared_for_serving`, not `open_shared`: it asks READ-ONLY whether
    // this catalog already carries this build's convergence fingerprint and,
    // on a match, never takes the write lock at all (pd-dzu5). It used to,
    // unconditionally and on every start — the search-metadata reconcile it
    // used to make here was a DELETE and a few hundred INSERTs each time —
    // which put a restart in a race with the nightly derive it can only lose.
    // That reconcile is now part of the convergence itself, so it happens on
    // exactly the starts that have something to converge.
    //
    // The search registry is read off the catalog here too: it is catalog
    // data, the same for every tenant, so it is loaded once from the one
    // shared database rather than through whichever collection happens to
    // be open.
    let (registry, flags) = {
        let shared = pkdump_db::open_shared_for_serving(&cfg.shared_db)?;
        (
            Arc::new(pkdump_db::search_meta::load_registry(&shared)?),
            Arc::new(pkdump_db::search_meta::load_flags(&shared)?),
        )
    };
    // Cloudflare Access JWT validation — opt-in by configuration. When the
    // three Access env vars are set, primes the JWKS cache; a failed fetch is a
    // startup failure. When not configured, `None` here makes the layer a
    // passthrough and the server starts without authentication.
    //
    // With native sign-in on, the session is the identity source and the Access layer is not
    // mounted (sp-xnr4k9), so its configuration is ignored: no JWKS fetch that could fail a
    // start for a layer that will never run.
    let access = match cfg.access {
        Some(_) if cfg.oidc.is_some() => {
            println!(
                "pkdump: Cloudflare Access is configured but IGNORED — OIDC sign-in is the \
                 identity source"
            );
            None
        }
        Some(cfg) => Some(access::AccessState::new(cfg).await?),
        None => {
            println!("pkdump: Cloudflare Access is NOT configured — /api is unauthenticated");
            None
        }
    };
    let mut machine = None;
    let oidc = match cfg.oidc {
        Some(c) => {
            machine =
                Some(oidc::Machine::connect(cfg.machine, &c.issuer, &c.required_group).await?);
            println!(
                "pkdump: OIDC sign-in is ON — group {} required",
                c.required_group
            );
            let own = oidc::own_origin(&c.redirect_url)?;
            Some((oidc::connect(c).await?, own))
        }
        None => {
            println!("pkdump: OIDC sign-in is NOT configured — no app-level sign-in");
            None
        }
    };
    let tenants = if cfg.multi_tenant {
        println!(
            "pkdump: MULTI-TENANT resolution is ON — every /api request is served as the tenant \
             its {} is bound to.",
            if oidc.is_some() {
                "signed-in session's email"
            } else {
                "verified Cloudflare Access JWT's email"
            }
        );
        Tenants::multi(cfg.tenants_dir, cfg.shared_db, &cfg.registry_db)?
    } else {
        Tenants::single(&cfg.tenant, cfg.user_db, cfg.shared_db)?
    };
    let state = AppState {
        tenants: Arc::new(tenants),
        registry,
        flags,
        data_dir: Arc::new(cfg.data_dir.clone()),
        access,
    };
    let addr = SocketAddr::new(cfg.host, cfg.port);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("pkdump serving on http://{addr}");
    axum::serve(
        listener,
        app(state, cfg.static_dir, cfg.data_dir, oidc, machine)
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, header};
    use dumpster_kit_tenancy::testing::TestAccessFixture;
    use tower::ServiceExt;

    /// A catalog holding one printing (`sv3pt5-1-normal`), plus the static
    /// dir the router serves the SPA shell from.
    fn seed(dir: &std::path::Path) -> PathBuf {
        let shared = dir.join("shared.sqlite");
        let mut c = pkdump_db::open_shared(&shared).unwrap();
        pkdump_db::search_meta::reconcile(&mut c).unwrap();
        c.execute(
            "INSERT INTO sets (set_code, ptcgo_code, name, series) \
             VALUES ('sv3pt5', 'MEW', '151', 'Scarlet & Violet')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO cards (card_id, set_code, number, number_sortable, name) \
             VALUES ('sv3pt5-1', 'sv3pt5', '1', 1, 'Bulbasaur')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO printings (printing_id, card_id, variant) \
             VALUES ('sv3pt5-1-normal', 'sv3pt5-1', 'normal')",
            [],
        )
        .unwrap();

        let static_dir = dir.join("static");
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(
            static_dir.join("index.html"),
            "<!doctype html><title>PokeDumpster</title>",
        )
        .unwrap();
        shared
    }

    fn router_for(
        dir: &std::path::Path,
        shared: &std::path::Path,
        tenants: Tenants,
        access: Option<Arc<access::AccessState>>,
    ) -> Router {
        router_with(dir, shared, tenants, access, None)
    }

    fn router_with(
        dir: &std::path::Path,
        shared: &std::path::Path,
        tenants: Tenants,
        access: Option<Arc<access::AccessState>>,
        oidc: Option<(Arc<dumpster_kit_oidc::Oidc>, Arc<str>)>,
    ) -> Router {
        router_with_machine(dir, shared, tenants, access, oidc, None)
    }

    fn router_with_machine(
        dir: &std::path::Path,
        shared: &std::path::Path,
        tenants: Tenants,
        access: Option<Arc<access::AccessState>>,
        oidc: Option<(Arc<dumpster_kit_oidc::Oidc>, Arc<str>)>,
        machine: Option<Arc<oidc::Machine>>,
    ) -> Router {
        let registry = {
            let c = pkdump_db::open_shared(shared).unwrap();
            Arc::new(pkdump_db::search_meta::load_registry(&c).unwrap())
        };
        let flags = {
            let c = pkdump_db::open_shared(shared).unwrap();
            Arc::new(pkdump_db::search_meta::load_flags(&c).unwrap())
        };
        let data_dir = dir.to_path_buf();
        let state = AppState {
            tenants: Arc::new(tenants),
            registry,
            flags,
            data_dir: Arc::new(data_dir.clone()),
            access,
        };
        app(state, dir.join("static"), data_dir, oidc, machine)
    }

    /// A single-tenant test router — the production shape.
    async fn test_app() -> (tempfile::TempDir, Router, TestAccessFixture) {
        let fx = TestAccessFixture::new().await;
        let dir = tempfile::tempdir().unwrap();
        let shared = seed(dir.path());
        let tenants = Tenants::single(
            "collection",
            dir.path().join("tenants").join("collection.sqlite"),
            shared.clone(),
        )
        .unwrap();
        let router = router_for(dir.path(), &shared, tenants, Some(fx.access.clone()));
        (dir, router, fx)
    }

    /// A multi-tenant test router with `handles` provisioned, each with an
    /// email binding `<handle>@example.com`.
    async fn multi_tenant_app(
        handles: &[&str],
    ) -> (tempfile::TempDir, Router, PathBuf, TestAccessFixture) {
        let fx = TestAccessFixture::new().await;
        let dir = tempfile::tempdir().unwrap();
        let shared = seed(dir.path());
        let tenants_dir = dir.path().join("tenants");
        std::fs::create_dir_all(&tenants_dir).unwrap();
        let registry_db = dir.path().join("registry.sqlite");
        let registry = pkdump_db::open_registry(&registry_db).unwrap();
        for handle in handles {
            let user = pkdump_db::registry::insert(&registry, handle).unwrap();
            pkdump_db::open_user(
                &pkdump_db::tenant_db_file(&tenants_dir, &user.database_id).unwrap(),
            )
            .unwrap();
            pkdump_db::registry::identity_add(
                &registry,
                &user.database_id,
                &format!("{handle}@example.com"),
                None,
                None,
            )
            .unwrap();
        }
        let router = router_for(
            dir.path(),
            &shared,
            Tenants::multi(tenants_dir.clone(), shared.clone(), &registry_db).unwrap(),
            Some(fx.access.clone()),
        );
        (dir, router, tenants_dir, fx)
    }

    /// Build a request, optionally injecting a JWT and a body.
    fn request(method: &str, uri: &str, token: Option<&str>, body: Option<&str>) -> Request<Body> {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            b = b.header(access::JWT_HEADER, t);
        }
        match body {
            Some(json) => b
                .header("content-type", "application/json")
                .body(Body::from(json.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        }
    }

    const ADD_CARD: &str = r#"{"printing_id":"sv3pt5-1-normal","source":"manual_id"}"#;

    async fn body_string(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn health_responds() {
        let (_d, router, _fx) = test_app().await;
        let resp = router
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn api_request_without_token_is_401() {
        let (_d, router, _fx) = test_app().await;
        let resp = router
            .oneshot(
                Request::builder()
                    .uri("/api/collection")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "a request with no JWT must be rejected"
        );
    }

    // Seen red first: with backup-status inside the authenticated router, this
    // test fails with 401. Green only once it is in the public router.
    #[tokio::test]
    async fn backup_status_requires_no_token() {
        let (_d, router, _fx) = test_app().await;
        let resp = router
            .oneshot(request("GET", "/api/backup-status", None, None))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "/api/backup-status must be reachable without a token (alarm-status.sh reads it from localhost)"
        );
    }

    // Ratchet: every route listed here must still require authentication.
    // If /api/backup-status is the only public route, adding to this list
    // should be a deliberate edit alongside adding to public_api_router().
    #[tokio::test]
    async fn authenticated_api_routes_reject_tokenless_requests() {
        let (_d, router, _fx) = test_app().await;
        let unauthenticated_routes = [
            "GET /api/collection",
            "GET /api/sets",
            "GET /api/card/sv3pt5/1",
            "GET /api/binders",
            "GET /api/decks",
            "GET /api/wishlist",
            "GET /api/variants",
            "GET /api/conditions",
        ];
        for route in unauthenticated_routes {
            let (method, uri) = route.split_once(' ').unwrap();
            let resp = router
                .clone()
                .oneshot(request(method, uri, None, None))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "{route} must require a token; if it is intentionally public, move it to public_api_router()"
            );
        }
    }

    #[tokio::test]
    async fn backup_status_no_marker_is_not_stale() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let resp = router
            .oneshot(request("GET", "/api/backup-status", Some(&tok), None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        assert!(body.contains("\"last_ok_epoch\":null"), "body: {body}");
        assert!(body.contains("\"stale\":false"), "body: {body}");
    }

    #[tokio::test]
    async fn backup_status_old_marker_is_stale() {
        let (dir, router, fx) = test_app().await;
        let old = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            - 100 * 3600;
        std::fs::write(dir.path().join(".backup-last-ok"), old.to_string()).unwrap();
        let tok = fx.valid_token("u@example.com");
        let resp = router
            .oneshot(request("GET", "/api/backup-status", Some(&tok), None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        assert!(body.contains("\"stale\":true"), "body: {body}");
    }

    #[tokio::test]
    async fn serves_spa_index_with_fallback() {
        let (_d, router, _fx) = test_app().await;

        let root = router
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(root.status(), StatusCode::OK);
        assert!(body_string(root).await.contains("PokeDumpster"));

        let spa_route = router
            .oneshot(
                Request::builder()
                    .uri("/collection")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(spa_route.status(), StatusCode::OK);
        assert!(body_string(spa_route).await.contains("PokeDumpster"));
    }

    // ---- response compression (pd-2r0p) ----------------------------------

    async fn body_bytes(resp: Response) -> Vec<u8> {
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    async fn get_encoding(
        router: &Router,
        uri: &str,
        accept: Option<&str>,
        token: Option<&str>,
    ) -> (String, Vec<u8>) {
        let mut b = Request::builder().uri(uri);
        if let Some(a) = accept {
            b = b.header(header::ACCEPT_ENCODING, a);
        }
        if let Some(t) = token {
            b = b.header(access::JWT_HEADER, t);
        }
        let resp = router
            .clone()
            .oneshot(b.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "uri: {uri}");
        let encoding = resp
            .headers()
            .get(header::CONTENT_ENCODING)
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        (encoding, body_bytes(resp).await)
    }

    fn gunzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Read;
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(bytes)
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    fn unbrotli(bytes: &[u8]) -> Vec<u8> {
        use std::io::Read;
        let mut out = Vec::new();
        brotli::Decompressor::new(bytes, 4096)
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    const BULKY_JSON: &str = "/api/search/keywords";

    #[tokio::test]
    async fn json_gzips_and_decodes_to_the_uncompressed_bytes() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");

        let (plain_encoding, plain) = get_encoding(&router, BULKY_JSON, None, Some(&tok)).await;
        assert_eq!(plain_encoding, "");
        serde_json::from_slice::<serde_json::Value>(&plain).unwrap();
        assert!(
            plain.len() > COMPRESS_MIN_BYTES as usize,
            "fixture too small: {} bytes",
            plain.len()
        );

        let (encoding, compressed) =
            get_encoding(&router, BULKY_JSON, Some("gzip"), Some(&tok)).await;
        assert_eq!(encoding, "gzip");
        assert!(
            compressed.len() < plain.len(),
            "gzip grew the body: {} -> {}",
            plain.len(),
            compressed.len()
        );
        assert_eq!(gunzip(&compressed), plain);
    }

    #[tokio::test]
    async fn brotli_is_used_when_the_client_offers_it() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let (_, plain) = get_encoding(&router, BULKY_JSON, None, Some(&tok)).await;

        let (encoding, compressed) =
            get_encoding(&router, BULKY_JSON, Some("gzip, deflate, br"), Some(&tok)).await;
        assert_eq!(encoding, "br");
        assert_eq!(unbrotli(&compressed), plain);
    }

    #[tokio::test]
    async fn responses_below_the_threshold_are_not_compressed() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let (encoding, body) =
            get_encoding(&router, "/api/backup-status", Some("gzip, br"), Some(&tok)).await;
        assert!(
            body.len() < COMPRESS_MIN_BYTES as usize,
            "no longer a small response: {} bytes",
            body.len()
        );
        assert_eq!(encoding, "");
        serde_json::from_slice::<serde_json::Value>(&body).unwrap();
    }

    #[tokio::test]
    async fn images_are_never_recompressed() {
        let (dir, router, _fx) = test_app().await;
        let symbols = dir.path().join("symbols");
        std::fs::create_dir_all(&symbols).unwrap();
        let png = vec![b'P'; 8 * 1024];
        std::fs::write(symbols.join("sv3pt5.png"), &png).unwrap();

        // Images are not under /api so no token is needed.
        let (encoding, body) =
            get_encoding(&router, "/sym/sv3pt5.png", Some("gzip, br"), None).await;
        assert_eq!(encoding, "");
        assert_eq!(body, png);
    }

    #[tokio::test]
    async fn collection_endpoints_round_trip() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");

        let created = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/collection",
                Some(&tok),
                Some(r#"{"printing_id":"sv3pt5-1-normal","source":"manual_id"}"#),
            ))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);

        let listed = router
            .clone()
            .oneshot(request("GET", "/api/collection", Some(&tok), None))
            .await
            .unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        assert!(body_string(listed).await.contains("sv3pt5-1-normal"));

        let bad = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/collection",
                Some(&tok),
                Some(r#"{"printing_id":"sv3pt5-1-nope","source":"manual_id"}"#),
            ))
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::NOT_FOUND);

        let deleted = router
            .oneshot(request("DELETE", "/api/collection/1", Some(&tok), None))
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn manual_price_on_a_catalog_printing_is_a_400_naming_the_seed_file() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");

        let refused = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/manual-prices",
                Some(&tok),
                Some(r#"{"printing_id":"sv3pt5-1-normal","price":29.0}"#),
            ))
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert!(
            body_string(refused)
                .await
                .contains("data/overrides/catalog_prices.json")
        );

        let unknown = router
            .oneshot(request(
                "POST",
                "/api/manual-prices",
                Some(&tok),
                Some(r#"{"printing_id":"nope-0-normal","price":1.0}"#),
            ))
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn card_endpoint_returns_detail_and_404() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");

        let found = router
            .clone()
            .oneshot(request("GET", "/api/card/sv3pt5/1", Some(&tok), None))
            .await
            .unwrap();
        assert_eq!(found.status(), StatusCode::OK);
        assert!(body_string(found).await.contains("Bulbasaur"));

        let missing = router
            .oneshot(request("GET", "/api/card/sv3pt5/999", Some(&tok), None))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn search_owned_and_missing() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");

        router
            .clone()
            .oneshot(request(
                "POST",
                "/api/collection",
                Some(&tok),
                Some(r#"{"printing_id":"sv3pt5-1-normal","source":"manual_id"}"#),
            ))
            .await
            .unwrap();

        let owned = router
            .clone()
            .oneshot(request("GET", "/api/collection/search", Some(&tok), None))
            .await
            .unwrap();
        assert_eq!(owned.status(), StatusCode::OK);
        let body = body_string(owned).await;
        assert!(body.contains("sv3pt5-1-normal"), "owned search: {body}");
        assert!(body.contains("\"owned\":true"), "owned flag: {body}");

        let none = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/collection/search?q=t:fire",
                Some(&tok),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(none.status(), StatusCode::OK);
        let body = body_string(none).await;
        assert!(body.contains("\"rows\":[]"), "no matches: {body}");
        assert!(body.contains("\"total\":0"), "no matches: {body}");
    }

    #[tokio::test]
    async fn collection_line_and_home_count_owned_physical_cards_live() {
        let (dir, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        {
            let c = pkdump_db::open_shared(&dir.path().join("shared.sqlite")).unwrap();
            c.execute(
                "INSERT INTO cards (card_id, set_code, number, number_sortable, name) \
                 VALUES ('sv3pt5-2', 'sv3pt5', '2', 2, 'Ivysaur')",
                [],
            )
            .unwrap();
            for (id, card) in [
                ("sv3pt5-1-holo", "sv3pt5-1"),
                ("sv3pt5-2-normal", "sv3pt5-2"),
                ("sv3pt5-2-holo", "sv3pt5-2"),
            ] {
                let variant = id.rsplit('-').next().unwrap();
                c.execute(
                    "INSERT OR IGNORE INTO variants (code, label, sort_rank) VALUES (?1, ?1, 99)",
                    [variant],
                )
                .ok();
                c.execute(
                    "INSERT INTO printings (printing_id, card_id, variant) VALUES (?1, ?2, ?3)",
                    [id, card, variant],
                )
                .unwrap();
            }
        }
        let add = |printing: &'static str| {
            let router = router.clone();
            let tok = tok.clone();
            async move {
                let body = format!(r#"{{"printing_id":"{printing}","source":"manual_id"}}"#);
                let resp = router
                    .oneshot(request("POST", "/api/collection", Some(&tok), Some(&body)))
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::CREATED);
                serde_json::from_str::<serde_json::Value>(&body_string(resp).await).unwrap()["id"]
                    .as_i64()
                    .unwrap()
            }
        };
        for _ in 0..3 {
            add("sv3pt5-1-normal").await;
        }
        add("sv3pt5-2-normal").await;
        add("sv3pt5-2-holo").await;
        let ordered = add("sv3pt5-1-holo").await;
        let resp = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("/api/collection/{ordered}/status"),
                Some(&tok),
                Some(r#"{"status":"ordered"}"#),
            ))
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{}", resp.status());

        // The collection line reads the default search; the home page asks the
        // same endpoint for nothing but the figure.
        let read = |uri: &'static str| {
            let router = router.clone();
            let tok = tok.clone();
            async move {
                let resp = router
                    .oneshot(request("GET", uri, Some(&tok), None))
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                serde_json::from_str::<serde_json::Value>(&body_string(resp).await).unwrap()
                    ["owned_copies"]
                    .as_i64()
                    .expect("owned_copies is on the envelope")
            }
        };
        assert_eq!(read("/api/collection/search?limit=all").await, 5);
        assert_eq!(read("/api/collection/search?limit=0").await, 5);

        add("sv3pt5-1-normal").await;
        assert_eq!(read("/api/collection/search?limit=all").await, 6);
        assert_eq!(read("/api/collection/search?limit=0").await, 6);
    }

    #[tokio::test]
    async fn search_returns_a_page_envelope_with_a_bounded_default() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let resp = router
            .oneshot(request(
                "GET",
                "/api/collection/search?include_unowned=1",
                Some(&tok),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
        assert_eq!(body["rows"].as_array().unwrap().len(), 1);
        assert_eq!(body["total"], 1);
        assert_eq!(body["limit"], pkdump_db::search::DEFAULT_LIMIT);
        assert_eq!(body["offset"], 0);
    }

    #[tokio::test]
    async fn search_cursor_is_accepted_and_totals_are_timed_on_the_first_page_only() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let get = |uri: &'static str| {
            let router = router.clone();
            let tok = tok.clone();
            async move {
                router
                    .oneshot(request("GET", uri, Some(&tok), None))
                    .await
                    .unwrap()
            }
        };
        let first = get("/api/collection/search?include_unowned=1&limit=0").await;
        assert_eq!(first.status(), StatusCode::OK);
        assert!(first.headers().contains_key("server-timing"));
        // A malformed cursor is a 400, and cursor + offset is refused.
        let bad = get("/api/collection/search?include_unowned=1&cursor=zz").await;
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let both = get("/api/collection/search?cursor=00&offset=1").await;
        assert_eq!(both.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn search_honours_limit_and_offset() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let page = |uri: String| {
            let router = router.clone();
            let tok = tok.clone();
            async move {
                let resp = router
                    .oneshot(request("GET", &uri, Some(&tok), None))
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                serde_json::from_str::<serde_json::Value>(&body_string(resp).await).unwrap()
            }
        };

        let empty = page("/api/collection/search?include_unowned=1&limit=0".to_string()).await;
        assert!(empty["rows"].as_array().unwrap().is_empty());
        assert_eq!(empty["total"], 1, "limit=0 is a count-only request");

        let past_end =
            page("/api/collection/search?include_unowned=1&limit=10&offset=5".to_string()).await;
        assert!(past_end["rows"].as_array().unwrap().is_empty());
        assert_eq!(past_end["total"], 1);
        assert_eq!(past_end["limit"], 10);
        assert_eq!(past_end["offset"], 5);
    }

    #[tokio::test]
    async fn search_prices_the_whole_result_and_not_the_page() {
        let (dir, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        router
            .clone()
            .oneshot(request(
                "POST",
                "/api/collection",
                Some(&tok),
                Some(ADD_CARD),
            ))
            .await
            .unwrap();
        {
            let c = pkdump_db::open_shared(&dir.path().join("shared.sqlite")).unwrap();
            c.execute(
                "INSERT INTO catalog_price_overrides (printing_id, price, observed_at) \
                 VALUES ('sv3pt5-1-normal', 12.5, '2025-01-01')",
                [],
            )
            .unwrap();
        }

        let page = |uri: String| {
            let router = router.clone();
            let tok = tok.clone();
            async move {
                let resp = router
                    .oneshot(request("GET", &uri, Some(&tok), None))
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                serde_json::from_str::<serde_json::Value>(&body_string(resp).await).unwrap()
            }
        };

        let whole = page("/api/collection/search?limit=all".to_string()).await;
        assert_eq!(whole["total_value"], 12.5);

        let none = page("/api/collection/search?limit=0".to_string()).await;
        assert!(none["rows"].as_array().unwrap().is_empty());
        assert_eq!(none["total_value"], 12.5);
    }

    #[tokio::test]
    async fn search_serves_the_whole_result_for_limit_all() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let resp = router
            .oneshot(request(
                "GET",
                "/api/collection/search?include_unowned=1&limit=all",
                Some(&tok),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
        let rows = body["rows"].as_array().unwrap().len();
        assert_eq!(body["total"], rows);
        assert_eq!(body["limit"], rows);
        assert_eq!(body["offset"], 0);
    }

    #[tokio::test]
    async fn search_refuses_an_offset_alongside_limit_all() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let resp = router
            .oneshot(request(
                "GET",
                "/api/collection/search?limit=all&offset=10",
                Some(&tok),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
        assert!(body["error"].as_str().unwrap().contains("limit=all"));
        assert!(body["position"].is_null());
    }

    #[tokio::test]
    async fn search_refuses_bad_paging_bounds() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let over_max = pkdump_db::search::MAX_LIMIT + 1;
        for uri in [
            "/api/collection/search?limit=-1".to_string(),
            "/api/collection/search?limit=abc".to_string(),
            "/api/collection/search?limit=1.5".to_string(),
            format!("/api/collection/search?limit={over_max}"),
            "/api/collection/search?limit=99999999999999999999".to_string(),
            "/api/collection/search?offset=-1".to_string(),
            "/api/collection/search?offset=nope".to_string(),
        ] {
            let resp = router
                .clone()
                .oneshot(request("GET", &uri, Some(&tok), None))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
            let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
            assert!(body["error"].is_string(), "{uri}: {body}");
            assert!(body["position"].is_null(), "not a query error: {uri}");
        }
    }

    #[tokio::test]
    async fn search_refuses_a_sort_it_cannot_satisfy() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        for key in ["value", "adj", "nonsense"] {
            let uri = format!("/api/collection/search?sort={key}");
            let resp = router
                .clone()
                .oneshot(request("GET", &uri, Some(&tok), None))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
            let body: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
            let message = body["error"].as_str().unwrap_or_default();
            for named in pkdump_db::search::SORT_KEYS {
                assert!(message.contains(named), "{uri}: {message} omits {named}");
            }
            assert!(body["position"].is_null(), "not a query error: {uri}");
        }
    }

    #[tokio::test]
    async fn search_serves_every_advertised_sort_key() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        for key in pkdump_db::search::SORT_KEYS {
            let uri = format!("/api/collection/search?sort={key}&include_unowned=1");
            let resp = router
                .clone()
                .oneshot(request("GET", &uri, Some(&tok), None))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        }
    }

    #[tokio::test]
    async fn search_rejects_unknown_keyword_with_position() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let resp = router
            .oneshot(request(
                "GET",
                "/api/collection/search?q=xyz:1",
                Some(&tok),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_string(resp).await;
        assert!(body.contains("position"), "expected position in {body}");
        assert!(body.contains("xyz"), "expected keyword in {body}");
    }

    #[tokio::test]
    async fn search_keywords_endpoint_serves_registry() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let resp = router
            .oneshot(request("GET", "/api/search/keywords", Some(&tok), None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        assert!(body.contains("energy_type"), "keywords: {body}");
        assert!(body.contains("holo"), "flags: {body}");
    }

    #[tokio::test]
    async fn export_json_serves_a_downloadable_envelope() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let resp = router
            .oneshot(request("GET", "/api/export/json", Some(&tok), None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers()[header::CONTENT_DISPOSITION]
                .to_str()
                .unwrap()
                .contains("pokedumpster-collection.json")
        );
        let envelope: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
        assert_eq!(
            envelope["format"],
            serde_json::Value::from(pkdump_db::json_backup::FORMAT)
        );
        assert!(envelope.get("collection").is_some());
        assert!(envelope.get("printings").is_none());
    }

    // ---- tenant resolution and isolation ------------------------------------

    /// Each tenant's JWT email resolves to their own database only.
    #[tokio::test]
    async fn one_tenant_cannot_reach_another_tenants_collection() {
        let (_d, router, _dir, fx) = multi_tenant_app(&["alice", "bob"]).await;
        let alice_tok = fx.valid_token("alice@example.com");
        let bob_tok = fx.valid_token("bob@example.com");

        let created = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/collection",
                Some(&alice_tok),
                Some(ADD_CARD),
            ))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);

        let bobs = router
            .clone()
            .oneshot(request("GET", "/api/collection", Some(&bob_tok), None))
            .await
            .unwrap();
        assert_eq!(bobs.status(), StatusCode::OK);
        let body = body_string(bobs).await;
        assert_eq!(
            body.trim(),
            "[]",
            "bob's collection must not contain alice's card: {body}"
        );

        let stolen = router
            .clone()
            .oneshot(request("DELETE", "/api/collection/1", Some(&bob_tok), None))
            .await
            .unwrap();
        assert_eq!(
            stolen.status(),
            StatusCode::NOT_FOUND,
            "bob deleted a row out of alice's collection"
        );

        let alices = router
            .oneshot(request("GET", "/api/collection", Some(&alice_tok), None))
            .await
            .unwrap();
        assert!(body_string(alices).await.contains("sv3pt5-1-normal"));
    }

    /// An unbound email is a 403 and does not create a database.
    #[tokio::test]
    async fn an_unbound_email_is_a_403_and_creates_nothing() {
        let (_d, router, tenants_dir, fx) = multi_tenant_app(&["alice"]).await;
        let tok = fx.valid_token("mallory@example.com");
        let before = std::fs::read_dir(&tenants_dir).unwrap().count();
        let resp = router
            .oneshot(request("GET", "/api/collection", Some(&tok), None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(std::fs::read_dir(&tenants_dir).unwrap().count(), before);
    }

    /// In single-tenant mode, any authenticated caller reaches the one
    /// collection — the JWT is validated but its email is not looked up.
    #[tokio::test]
    async fn with_the_flag_off_any_identity_reaches_the_single_tenant() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");

        let created = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/collection",
                Some(&tok),
                Some(ADD_CARD),
            ))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);

        // A different email — still resolves to the single collection.
        let other_tok = fx.valid_token("someone-else@example.com");
        let claimed = router
            .oneshot(request("GET", "/api/collection", Some(&other_tok), None))
            .await
            .unwrap();
        assert_eq!(claimed.status(), StatusCode::OK);
        assert!(body_string(claimed).await.contains("sv3pt5-1-normal"));
    }

    /// A leftover `x-pkdump-tenant` header cannot be used to reach another
    /// tenant's collection. The header is not read; resolution is from the JWT
    /// email only. Sending bob's handle alongside alice's JWT still gives alice.
    #[tokio::test]
    async fn leftover_tenant_header_cannot_escalate_to_another_tenant() {
        let (_d, router, _dir, fx) = multi_tenant_app(&["alice", "bob"]).await;
        let alice_tok = fx.valid_token("alice@example.com");

        // Alice adds a card.
        let created = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/collection",
                Some(&alice_tok),
                Some(ADD_CARD),
            ))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);

        // Now alice sends a request with her own JWT but a header claiming to
        // be bob. Resolution ignores the header; she still reaches alice's DB.
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/collection")
                    .header(access::JWT_HEADER, &alice_tok)
                    .header("x-pkdump-tenant", "bob")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        assert!(
            body.contains("sv3pt5-1-normal"),
            "alice's header claim resolved to the wrong collection: {body}"
        );
    }

    // ---- check_multitenant_access (sync, no HTTP) ----------------------------------------

    #[test]
    fn multi_tenant_without_access_refuses() {
        let err = check_multitenant_access(true, false, false).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(access::TEAM_DOMAIN_ENV), "{msg}");
        assert!(msg.contains(access::AUD_ENV), "{msg}");
        assert!(msg.contains("PKDUMP_OIDC_"), "{msg}");
    }

    #[test]
    fn multi_tenant_with_access_configured_starts() {
        check_multitenant_access(true, true, false).unwrap();
    }

    /// sp-xnr4k9: native sign-in is an identity source on its own; Access is not required.
    #[test]
    fn multi_tenant_with_only_oidc_configured_starts() {
        check_multitenant_access(true, false, true).unwrap();
    }

    #[test]
    fn single_tenant_is_unaffected_by_access_config() {
        check_multitenant_access(false, false, false).unwrap();
        check_multitenant_access(false, true, false).unwrap();
    }

    /// Single-tenant mode without Access configured is the production shape.
    /// The access layer must not block /api/ requests when `state.access` is
    /// `None` — it installs a synthetic placeholder identity so `tenant::layer`
    /// can call `access::current()` without error; `Tenants::resolve` ignores
    /// it in single-tenant mode.
    #[tokio::test]
    async fn single_tenant_without_access_serves_api() {
        let dir = tempfile::tempdir().unwrap();
        let shared = seed(dir.path());
        let user_db = dir.path().join("tenants").join("collection.sqlite");
        pkdump_db::open_user(&user_db).unwrap();
        let tenants = Tenants::single("collection", user_db, shared.clone()).unwrap();
        // access: None — the production single-tenant shape.
        let router = router_for(dir.path(), &shared, tenants, None);
        let resp = router
            .oneshot(
                Request::builder()
                    .uri("/api/collection")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "single-tenant mode with no Access config must serve /api/ routes"
        );
    }

    #[tokio::test]
    async fn there_is_no_database_outside_a_resolved_request() {
        let fx = TestAccessFixture::new().await;
        let dir = tempfile::tempdir().unwrap();
        let shared = seed(dir.path());
        let state = AppState {
            tenants: Arc::new(
                Tenants::single(
                    "collection",
                    dir.path().join("tenants").join("collection.sqlite"),
                    shared,
                )
                .unwrap(),
            ),
            registry: Arc::new(Default::default()),
            flags: Arc::new(Vec::new()),
            data_dir: Arc::new(dir.path().to_path_buf()),
            access: Some(fx.access.clone()),
        };

        let unscoped = blocking(&state, |c| {
            Ok(c.query_row("SELECT count(*) FROM collection", [], |r| {
                r.get::<_, i64>(0)
            })?)
        })
        .await;
        assert!(unscoped.is_err(), "a connection without a resolved tenant");

        let scoped = tenant::test_support::as_tenant(
            "collection",
            blocking(&state, |c| {
                Ok(c.query_row("SELECT count(*) FROM collection", [], |r| {
                    r.get::<_, i64>(0)
                })?)
            }),
        )
        .await;
        assert_eq!(scoped.unwrap(), 0);
    }

    // ---- native OIDC sign-in (sp-v3pohe) ---------------------------------------------------

    mod signin {
        use super::*;
        use dumpster_kit_oidc::testing::{FakeProvider, TokenSpec};
        use tower::ServiceExt;

        /// A browser with a cookie jar over the real router, single-tenant, no Access — the
        /// production shape — with sign-in on against a fake Pocket ID.
        struct Browser {
            app: Router,
            jar: Vec<(String, String)>,
            p: FakeProvider,
            /// Seconds the sign-in layer's clock is ahead of the real one.
            ahead: Arc<std::sync::atomic::AtomicI64>,
            /// The origin of the configured redirect URL.
            own: Arc<str>,
            _dir: tempfile::TempDir,
            _fx: Option<TestAccessFixture>,
        }

        impl Browser {
            async fn new() -> Self {
                Self::with_tenants(|dir, shared| {
                    (
                        Tenants::single(
                            "collection",
                            dir.join("tenants").join("collection.sqlite"),
                            shared.to_path_buf(),
                        )
                        .unwrap(),
                        None,
                    )
                })
                .await
            }

            /// Multi-tenant, as production runs (PKDUMP_MULTITENANT=1), with the Access
            /// variables still set the way prod's access.env sets them — but no Access app in
            /// front, so no request carries its token. `handles` are provisioned with bindings
            /// `<handle>@example.com`.
            async fn multi(handles: &[&str]) -> Self {
                let fx = TestAccessFixture::new().await;
                let handles: Vec<String> = handles.iter().map(|h| h.to_string()).collect();
                let access = fx.access.clone();
                let mut b = Self::with_tenants(move |dir, shared| {
                    let tenants_dir = dir.join("tenants");
                    std::fs::create_dir_all(&tenants_dir).unwrap();
                    let registry_db = dir.join("registry.sqlite");
                    let registry = pkdump_db::open_registry(&registry_db).unwrap();
                    for handle in &handles {
                        let user = pkdump_db::registry::insert(&registry, handle).unwrap();
                        pkdump_db::open_user(
                            &pkdump_db::tenant_db_file(&tenants_dir, &user.database_id).unwrap(),
                        )
                        .unwrap();
                        pkdump_db::registry::identity_add(
                            &registry,
                            &user.database_id,
                            &format!("{handle}@example.com"),
                            None,
                            None,
                        )
                        .unwrap();
                    }
                    (
                        Tenants::multi(tenants_dir, shared.to_path_buf(), &registry_db).unwrap(),
                        Some(access),
                    )
                })
                .await;
                b._fx = Some(fx);
                b
            }

            async fn with_tenants(
                build: impl FnOnce(
                    &std::path::Path,
                    &std::path::Path,
                ) -> (Tenants, Option<Arc<access::AccessState>>),
            ) -> Self {
                Self::with_redirect(dumpster_kit_oidc::testing::REDIRECT_URL, build).await
            }

            async fn with_redirect(
                redirect_url: &str,
                build: impl FnOnce(
                    &std::path::Path,
                    &std::path::Path,
                ) -> (Tenants, Option<Arc<access::AccessState>>),
            ) -> Self {
                let p = FakeProvider::start_with_redirect(redirect_url).await;
                let mut cfg = p.config();
                cfg.required_group = dumpster_kit_oidc::testing::GROUP.into();
                // The same machine paths production adds.
                cfg.bypass_paths = oidc::MACHINE_PATHS.iter().map(|s| s.to_string()).collect();
                // The lifetime production resolves with PKDUMP_OIDC_SESSION_TTL_SECS unset,
                // through the same function the server reads its environment with.
                let env = |k: &str| {
                    Some(match k {
                        "PKDUMP_OIDC_ISSUER" => "https://id.test".to_string(),
                        "PKDUMP_OIDC_CLIENT_ID" => "c".into(),
                        "PKDUMP_OIDC_CLIENT_SECRET" => "s".into(),
                        "PKDUMP_OIDC_REDIRECT_URL" => "https://app.test/auth/callback".into(),
                        "PKDUMP_OIDC_REQUIRED_GROUP" => "poke-users".into(),
                        "PKDUMP_OIDC_COOKIE_KEY" => "k".repeat(64),
                        _ => return None,
                    })
                };
                let prod = oidc::config_from(env, ["PKDUMP_OIDC_ISSUER".to_string()].into_iter())
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    prod.session_ttl,
                    std::time::Duration::from_secs(30 * 86_400)
                );
                cfg.session_ttl = prod.session_ttl;
                let own = oidc::own_origin(&cfg.redirect_url).unwrap();
                let ahead = Arc::new(std::sync::atomic::AtomicI64::new(0));
                let clock = ahead.clone();
                let o = dumpster_kit_oidc::Oidc::discover_with_clock(
                    cfg,
                    Box::new(move || {
                        dumpster_kit_oidc::testing::unix_now()
                            + clock.load(std::sync::atomic::Ordering::SeqCst)
                    }),
                )
                .await
                .unwrap();
                let dir = tempfile::tempdir().unwrap();
                let shared = seed(dir.path());
                let (tenants, access) = build(dir.path(), &shared);
                let app = router_with(dir.path(), &shared, tenants, access, Some((o, own.clone())));
                Browser {
                    app,
                    jar: vec![],
                    ahead,
                    p,
                    own,
                    _dir: dir,
                    _fx: None,
                }
            }

            async fn get(&mut self, uri: &str) -> axum::response::Response {
                self.send("GET", uri, None).await
            }

            async fn send(
                &mut self,
                method: &str,
                uri: &str,
                body: Option<&str>,
            ) -> axum::response::Response {
                // As a browser on the site's own pages sends it.
                let own = self.own.clone();
                self.send_with(method, uri, &[("origin", &own)], body).await
            }

            fn advance(&self, secs: i64) {
                self.ahead
                    .fetch_add(secs, std::sync::atomic::Ordering::SeqCst);
            }

            async fn send_with(
                &mut self,
                method: &str,
                uri: &str,
                headers: &[(&str, &str)],
                body: Option<&str>,
            ) -> axum::response::Response {
                let cookies: Vec<String> =
                    self.jar.iter().map(|(k, v)| format!("{k}={v}")).collect();
                let mut rb = Request::builder().method(method).uri(uri);
                for (k, v) in headers {
                    rb = rb.header(*k, *v);
                }
                if !cookies.is_empty() {
                    rb = rb.header(header::COOKIE, cookies.join("; "));
                }
                let req = match body {
                    Some(json) => rb
                        .header("content-type", "application/json")
                        .body(Body::from(json.to_string())),
                    None => rb.body(Body::empty()),
                };
                let r = self.app.clone().oneshot(req.unwrap()).await.unwrap();
                for sc in r.headers().get_all(header::SET_COOKIE) {
                    let (nv, _) = sc.to_str().unwrap().split_once(';').unwrap();
                    let (n, v) = nv.split_once('=').unwrap();
                    self.jar.retain(|(k, _)| k != n);
                    if !v.is_empty() {
                        self.jar.push((n.into(), v.into()));
                    }
                }
                r
            }

            async fn sign_in(&mut self, spec: TokenSpec) -> axum::response::Response {
                self.sign_in_via(&[], spec).await
            }

            async fn sign_in_via(
                &mut self,
                headers: &[(&str, &str)],
                spec: TokenSpec,
            ) -> axum::response::Response {
                let r = self
                    .send_with("GET", "/auth/login?return_to=/", headers, None)
                    .await;
                assert_eq!(r.status(), StatusCode::SEE_OTHER);
                let loc = r.headers()[header::LOCATION].to_str().unwrap().to_string();
                let state = loc
                    .split_once('?')
                    .unwrap()
                    .1
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("state="))
                    .unwrap()
                    .to_string();
                let code = self.p.authorize(&loc, spec);
                self.send_with(
                    "GET",
                    &format!("/auth/callback?code={code}&state={state}"),
                    headers,
                    None,
                )
                .await
            }
        }

        fn location(r: &axum::response::Response) -> &str {
            r.headers()[header::LOCATION].to_str().unwrap()
        }

        #[tokio::test]
        async fn a_signed_out_browser_is_sent_to_sign_in_and_never_sees_the_app() {
            let mut b = Browser::new().await;
            for path in ["/", "/collection"] {
                let r = b.get(path).await;
                assert_eq!(r.status(), StatusCode::SEE_OTHER, "{path}");
                assert!(location(&r).starts_with("/auth/login"), "{path}");
            }
            // An API call is a 401, never the redirect a `fetch` cannot follow (as dumpstar).
            assert_eq!(
                b.get("/api/conditions").await.status(),
                StatusCode::UNAUTHORIZED
            );
        }

        #[tokio::test]
        async fn a_member_of_the_required_group_signs_in_and_reaches_the_main_page_and_the_api() {
            let mut b = Browser::new().await;
            let r = b.sign_in(TokenSpec::default()).await;
            assert_eq!(r.status(), StatusCode::SEE_OTHER);
            assert_eq!(location(&r), "/");
            let r = b.get("/").await;
            assert_eq!(r.status(), StatusCode::OK);
            let html = String::from_utf8(
                axum::body::to_bytes(r.into_body(), 1 << 20)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(html.contains("PokeDumpster"), "{html}");
            assert_eq!(b.get("/api/conditions").await.status(), StatusCode::OK);
            let r = b.get("/api/session").await;
            let v: serde_json::Value = serde_json::from_slice(
                &axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap(),
            )
            .unwrap();
            assert_eq!(v["signed_in_as"], "alice@example.com");
        }

        /// sp-07ohji: 30-day sliding sessions (kit 0.1.9, production default ttl).
        #[tokio::test]
        async fn a_session_lasts_past_eight_hours_and_is_renewed_on_use() {
            let mut b = Browser::new().await;
            assert_eq!(
                b.sign_in(TokenSpec::default()).await.status(),
                StatusCode::SEE_OTHER
            );
            b.advance(9 * 3600);
            let r = b.get("/").await;
            assert_eq!(r.status(), StatusCode::OK, "signed out after 9h");
            let r = b.get("/").await;
            assert!(
                r.headers()
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .next()
                    .is_none(),
                "reissued on every request, not renewed on use"
            );
            b.advance(2 * 86_400 - 9 * 3600);
            let r = b.get("/").await;
            assert_eq!(r.status(), StatusCode::OK);
            assert!(
                r.headers()
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .any(|c| c.to_str().unwrap().starts_with("dk_session=")),
                "no renewed dk_session at +2d"
            );
            // Renewal carried it past the original 30 days; the 90-day cap still ends it.
            b.advance(29 * 86_400);
            assert_eq!(
                b.get("/").await.status(),
                StatusCode::OK,
                "lapsed at +31d, past the original 30"
            );
            b.advance(60 * 86_400);
            assert_eq!(b.get("/").await.status(), StatusCode::SEE_OTHER, "past 90d");
        }

        /// sp-07ohji: a sign-in begun on http:// is sent to the https origin and completes.
        #[tokio::test]
        async fn a_sign_in_started_over_http_completes() {
            // Production's registered redirect is https; the visitor typed http://.
            let mut b = Browser::with_redirect("https://app.test/auth/callback", |dir, shared| {
                (
                    Tenants::single(
                        "collection",
                        dir.join("tenants").join("collection.sqlite"),
                        shared.to_path_buf(),
                    )
                    .unwrap(),
                    None,
                )
            })
            .await;
            let http = [("host", "app.test"), ("x-forwarded-proto", "http")];
            let r = b
                .send_with("GET", "/auth/login?return_to=/", &http, None)
                .await;
            assert_eq!(r.status(), StatusCode::SEE_OTHER);
            assert!(
                location(&r).starts_with("https://app.test/auth/login"),
                "{}",
                location(&r)
            );
            let https = [("host", "app.test"), ("x-forwarded-proto", "https")];
            let r = b.sign_in_via(&https, TokenSpec::default()).await;
            assert_eq!(r.status(), StatusCode::SEE_OTHER);
            assert_eq!(location(&r), "/");
            assert_eq!(b.get("/").await.status(), StatusCode::OK);
        }

        #[tokio::test]
        async fn a_user_outside_the_group_gets_403_and_no_session() {
            let mut b = Browser::new().await;
            let r = b
                .sign_in(TokenSpec {
                    groups: vec!["someone-elses-users".into()],
                    ..Default::default()
                })
                .await;
            assert_eq!(r.status(), StatusCode::FORBIDDEN);
            let r = b.get("/api/conditions").await;
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "still signed out");
        }

        #[tokio::test]
        async fn the_automation_paths_work_with_no_session() {
            let mut b = Browser::new().await;
            assert_eq!(b.get("/health").await.status(), StatusCode::OK);
            assert_eq!(b.get("/api/backup-status").await.status(), StatusCode::OK);
        }

        #[tokio::test]
        async fn sign_out_ends_the_session() {
            let mut b = Browser::new().await;
            b.sign_in(TokenSpec::default()).await;
            assert_eq!(b.get("/api/conditions").await.status(), StatusCode::OK);
            let r = b.get("/auth/logout").await;
            assert_eq!(r.status(), StatusCode::SEE_OTHER);
            assert_eq!(
                b.get("/api/conditions").await.status(),
                StatusCode::UNAUTHORIZED
            );
        }

        /// Every path the router serves, read off the router itself so that a route added
        /// later is tested with nobody listing it. Path parameters are filled with `1`, which
        /// is the id of the rows the test seeds. `/auth/*` is the OIDC module's own.
        fn served_paths(router: &Router) -> Vec<String> {
            let debug = format!("{router:?}");
            let mut paths: Vec<String> = debug
                .split("RouteId(")
                .filter_map(|s| s.split_once("): \"/")?.1.split_once('"'))
                .map(|(p, _)| {
                    let filled: Vec<&str> = p
                        .split('/')
                        .map(|seg| if seg.starts_with('{') { "1" } else { seg })
                        .collect();
                    format!("/{}", filled.join("/"))
                })
                .filter(|p| !p.starts_with("/auth/") && p != "/signed-out")
                .collect();
            paths.sort();
            paths.dedup();
            paths
        }

        async fn json_of(r: axum::response::Response) -> serde_json::Value {
            serde_json::from_str(&body_string(r).await).unwrap()
        }

        /// The whole collection database, less the stamp of when it was read.
        async fn everything(b: &mut Browser) -> serde_json::Value {
            let mut v = json_of(b.get("/api/export/json").await).await;
            v.as_object_mut().unwrap().remove("exported_at");
            v
        }

        #[tokio::test]
        async fn a_change_is_served_only_to_the_sites_own_origin() {
            const CHANGES: [&str; 4] = ["POST", "PUT", "PATCH", "DELETE"];
            let mut b = Browser::new().await;
            b.sign_in(TokenSpec::default()).await;
            for (method, uri, body) in [
                ("POST", "/api/deck-groups", r#"{"name":"Cube"}"#),
                ("POST", "/api/decks", r#"{"name":"Pack","group_id":1}"#),
                ("POST", "/api/collection", ADD_CARD),
                ("PUT", "/api/collection/1/move", r#"{"deck_id":1}"#),
            ] {
                let r = b.send(method, uri, Some(body)).await;
                assert!(r.status().is_success(), "{method} {uri}: {}", r.status());
            }
            let before = everything(&mut b).await;

            let paths = served_paths(&b.app);
            for known in [
                "/api/deck-groups/1/release",
                "/api/orders/1/receive",
                "/api/import/unresolved/1/dismiss",
            ] {
                assert!(paths.iter().any(|p| p == known), "{known} not in {paths:?}");
            }
            // A sibling under the same domain, a foreign site, an opaque origin, the own host
            // on another scheme and port, and neither header.
            let refused: [&[(&str, &str)]; 8] = [
                &[("origin", "http://other.app.test")],
                &[("origin", "https://evil.example")],
                &[("origin", "null")],
                &[("origin", "https://app.test")],
                &[("origin", "http://app.test:8080")],
                // The `Host` a request names says nothing about the site's address.
                &[("host", "evil.example"), ("origin", "http://evil.example")],
                &[("sec-fetch-site", "same-site")],
                &[],
            ];
            for path in &paths {
                for method in CHANGES {
                    for headers in refused {
                        let r = b.send_with(method, path, headers, None).await;
                        assert_eq!(
                            r.status(),
                            StatusCode::FORBIDDEN,
                            "{method} {path} {headers:?}"
                        );
                    }
                }
            }
            assert_eq!(everything(&mut b).await, before, "a refused request landed");

            // From the site itself every one of them reaches its route, whatever it answers.
            let own = b.own.clone();
            let accepted: [&[(&str, &str)]; 2] =
                [&[("origin", &own)], &[("sec-fetch-site", "same-origin")]];
            for headers in accepted {
                for path in &paths {
                    for method in CHANGES {
                        let status = b.send_with(method, path, headers, None).await.status();
                        assert!(
                            status != StatusCode::FORBIDDEN && status != StatusCode::UNAUTHORIZED,
                            "{method} {path} {headers:?}: {status}"
                        );
                    }
                }
            }
        }

        #[tokio::test]
        async fn a_change_from_the_own_origin_lands_and_signing_out_needs_no_origin() {
            let mut b = Browser::new().await;
            b.sign_in(TokenSpec::default()).await;
            let r = b.send("POST", "/api/collection", Some(ADD_CARD)).await;
            assert_eq!(r.status(), StatusCode::CREATED);
            let r = b.get("/api/collection").await;
            assert!(body_string(r).await.contains("sv3pt5-1-normal"));

            let r = b.send_with("POST", "/auth/logout", &[], None).await;
            assert_eq!(r.status(), StatusCode::SEE_OTHER);
            // Signed out, a change is a 401 as before, wherever it came from.
            let r = b
                .send_with("POST", "/api/collection", &[], Some(ADD_CARD))
                .await;
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        }

        /// sp-xnr4k9, the production shape: multi-tenant, OIDC on, Access variables set but no
        /// Access app in front. A signed-in session with no Access token reaches /api, served
        /// as the tenant its email is bound to — and only that tenant.
        #[tokio::test]
        async fn multi_tenant_a_signed_in_session_with_no_access_token_is_served_its_own_tenant() {
            let mut b = Browser::multi(&["alice", "bob"]).await;
            b.sign_in(TokenSpec::default()).await; // Alice@Example.com
            let r = b.send("POST", "/api/collection", Some(ADD_CARD)).await;
            assert_eq!(r.status(), StatusCode::CREATED, "{}", body_string(r).await);
            let r = b.get("/api/collection").await;
            assert_eq!(r.status(), StatusCode::OK);
            assert!(body_string(r).await.contains("sv3pt5-1-normal"));

            b.get("/auth/logout").await;
            b.sign_in(TokenSpec {
                sub: "user-2".into(),
                email: "bob@example.com".into(),
                ..Default::default()
            })
            .await;
            let r = b.get("/api/collection").await;
            assert_eq!(r.status(), StatusCode::OK);
            let body = body_string(r).await;
            assert_eq!(
                body.trim(),
                "[]",
                "bob was served alice's collection: {body}"
            );
        }

        /// sp-xnr4k9: no session is a 401 and no tenant — nothing is read or written.
        #[tokio::test]
        async fn multi_tenant_a_request_with_no_session_is_401_and_reaches_no_tenant() {
            let mut b = Browser::multi(&["alice"]).await;
            assert_eq!(
                b.get("/api/collection").await.status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                b.send("POST", "/api/collection", Some(ADD_CARD))
                    .await
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            b.sign_in(TokenSpec::default()).await;
            let r = b.get("/api/collection").await;
            assert_eq!(r.status(), StatusCode::OK);
            assert_eq!(
                body_string(r).await.trim(),
                "[]",
                "the signed-out POST landed"
            );
        }
    }

    // ---- deck groups ------------------------------------------------------

    async fn call(
        router: &Router,
        tok: &str,
        method: &str,
        uri: &str,
        body: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let resp = router
            .clone()
            .oneshot(request(method, uri, Some(tok), body))
            .await
            .unwrap();
        let status = resp.status();
        let text = body_string(resp).await;
        let json = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    /// Two decks in a group, `n` cards in each, plus one ungrouped deck holding one.
    async fn grouped_decks(router: &Router, tok: &str, n: usize) -> (i64, i64, i64, i64) {
        let (s, g) = call(
            router,
            tok,
            "POST",
            "/api/deck-groups",
            Some(r#"{"name":"Cube","format":"cube"}"#),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);
        let gid = g["id"].as_i64().unwrap();
        let mut ids = vec![];
        for (name, group) in [
            ("Pack 10", Some(gid)),
            ("Pack 2", Some(gid)),
            ("Loose", None),
        ] {
            let body = serde_json::json!({"name": name, "group_id": group}).to_string();
            let (s, d) = call(router, tok, "POST", "/api/decks", Some(&body)).await;
            assert_eq!(s, StatusCode::CREATED);
            let did = d["id"].as_i64().unwrap();
            let cards = if group.is_some() { n } else { 1 };
            for _ in 0..cards {
                let (s, c) = call(router, tok, "POST", "/api/collection", Some(ADD_CARD)).await;
                assert_eq!(s, StatusCode::CREATED, "{c}");
                let (s, _) = call(
                    router,
                    tok,
                    "PUT",
                    &format!("/api/collection/{}/move", c["id"]),
                    Some(&format!(r#"{{"deck_id":{did}}}"#)),
                )
                .await;
                assert_eq!(s, StatusCode::OK);
            }
            ids.push(did);
        }
        (gid, ids[0], ids[1], ids[2])
    }

    #[tokio::test]
    async fn deck_groups_crudl_through_the_api() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        for name in ["Pack 10", "Pack 2"] {
            let body = serde_json::json!({"name": name}).to_string();
            let (s, _) = call(&router, &tok, "POST", "/api/deck-groups", Some(&body)).await;
            assert_eq!(s, StatusCode::CREATED);
        }
        let (s, dup) = call(
            &router,
            &tok,
            "POST",
            "/api/deck-groups",
            Some(r#"{"name":"Pack 2"}"#),
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT, "{dup}");

        let (_, list) = call(&router, &tok, "GET", "/api/deck-groups", None).await;
        let names: Vec<_> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["Pack 2", "Pack 10"], "natural order");

        let id = list[0]["id"].as_i64().unwrap();
        let (s, g) = call(
            &router,
            &tok,
            "PUT",
            &format!("/api/deck-groups/{id}"),
            Some(r#"{"name":"Pack 3","description":"d"}"#),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(
            (g["name"].as_str(), g["description"].as_str()),
            (Some("Pack 3"), Some("d"))
        );
        let (s, _) = call(
            &router,
            &tok,
            "GET",
            &format!("/api/deck-groups/{id}"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = call(
            &router,
            &tok,
            "DELETE",
            &format!("/api/deck-groups/{id}"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        let (s, _) = call(
            &router,
            &tok,
            "GET",
            &format!("/api/deck-groups/{id}"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_deck_moves_into_and_out_of_a_group_and_totals_follow() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let (gid, a, _b, loose) = grouped_decks(&router, &tok, 2).await;
        let (_, detail) = call(
            &router,
            &tok,
            "GET",
            &format!("/api/deck-groups/{gid}"),
            None,
        )
        .await;
        assert_eq!(detail["group"]["deck_count"], 2);
        assert_eq!(detail["group"]["card_count"], 4);
        let names: Vec<_> = detail["decks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["Pack 2", "Pack 10"]);

        let (s, d) = call(
            &router,
            &tok,
            "PUT",
            &format!("/api/decks/{loose}/group"),
            Some(&format!(r#"{{"group_id":{gid}}}"#)),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(d["group_id"], gid);
        let (s, d) = call(
            &router,
            &tok,
            "PUT",
            &format!("/api/decks/{a}/group"),
            Some(r#"{"group_id":null}"#),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert!(d["group_id"].is_null());
        let (s, _) = call(
            &router,
            &tok,
            "PUT",
            &format!("/api/decks/{a}/group"),
            Some(r#"{"group_id":9999}"#),
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn release_all_returns_the_groups_cards_to_the_collection() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let (gid, a, _b, loose) = grouped_decks(&router, &tok, 2).await;
        let (s, r) = call(
            &router,
            &tok,
            "POST",
            &format!("/api/deck-groups/{gid}/release"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(r["released"], 4);
        let (_, d) = call(&router, &tok, "GET", &format!("/api/decks/{a}"), None).await;
        assert_eq!(d["cards"].as_array().unwrap().len(), 0);
        let (_, d) = call(&router, &tok, "GET", &format!("/api/decks/{loose}"), None).await;
        assert_eq!(
            d["cards"].as_array().unwrap().len(),
            1,
            "an ungrouped deck is untouched"
        );
        let (_, g) = call(
            &router,
            &tok,
            "GET",
            &format!("/api/deck-groups/{gid}"),
            None,
        )
        .await;
        assert_eq!(g["group"]["deck_count"], 2, "release keeps the decks");
    }

    #[tokio::test]
    async fn deleting_a_group_can_ungroup_or_take_its_decks_with_it() {
        let (_d, router, fx) = test_app().await;
        let tok = fx.valid_token("u@example.com");
        let (gid, a, b, loose) = grouped_decks(&router, &tok, 1).await;
        let (s, _) = call(
            &router,
            &tok,
            "DELETE",
            &format!("/api/deck-groups/{gid}?mode=ungroup"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        let (_, d) = call(&router, &tok, "GET", &format!("/api/decks/{a}"), None).await;
        assert!(d["deck"]["group_id"].is_null());
        assert_eq!(
            d["cards"].as_array().unwrap().len(),
            1,
            "ungrouping keeps the cards in their deck"
        );

        let (gid, a, b2, _) = {
            let _ = b;
            grouped_decks(&router, &tok, 1).await
        };
        let (s, _) = call(
            &router,
            &tok,
            "DELETE",
            &format!("/api/deck-groups/{gid}?mode=decks"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        for d in [a, b2] {
            let (s, _) = call(&router, &tok, "GET", &format!("/api/decks/{d}"), None).await;
            assert_eq!(s, StatusCode::NOT_FOUND);
        }
        let (s, _) = call(&router, &tok, "GET", &format!("/api/decks/{loose}"), None).await;
        assert_eq!(s, StatusCode::OK);
        let (_, all) = call(&router, &tok, "GET", "/api/collection", None).await;
        assert!(!all.to_string().is_empty());
    }

    // ---- bearer tokens and the closed /health (sp-8pjx8m) ----------------------------------

    mod machine {
        use super::*;
        use axum::extract::ConnectInfo;
        use dumpster_kit_oidc::testing::{FakeProvider, unix_now};
        use std::net::SocketAddr;
        use tower::ServiceExt;

        const AUD: &str = "poke-machine";

        struct Site {
            app: Router,
            p: FakeProvider,
            _dir: tempfile::TempDir,
        }

        impl Site {
            async fn new(health_requires_auth: bool) -> Self {
                let p = FakeProvider::start().await;
                let mut cfg = p.config();
                cfg.bypass_paths = oidc::MACHINE_PATHS
                    .iter()
                    .filter(|x| !(health_requires_auth && **x == "/health"))
                    .map(|s| s.to_string())
                    .collect();
                let own = oidc::own_origin(&cfg.redirect_url).unwrap();
                let o = oidc::connect(cfg).await.unwrap();
                let m = oidc::Machine::connect(
                    oidc::MachineConfig {
                        health_requires_auth,
                        client_ids: vec!["edge-probe".into()],
                        audience: Some(AUD.into()),
                    },
                    &p.issuer,
                    dumpster_kit_oidc::testing::GROUP,
                )
                .await
                .unwrap();
                let dir = tempfile::tempdir().unwrap();
                let shared = seed(dir.path());
                let tenants = Tenants::single(
                    "collection",
                    dir.path().join("tenants").join("collection.sqlite"),
                    shared.clone(),
                )
                .unwrap();
                let app = router_with_machine(
                    dir.path(),
                    &shared,
                    tenants,
                    None,
                    Some((o, own)),
                    Some(m),
                );
                Site { app, p, _dir: dir }
            }

            fn token(&self, client: &str, aud: &str) -> String {
                self.p.mint_jwt(
                    serde_json::json!({
                        "iss": self.p.issuer, "aud": aud, "sub": client,
                        "iat": unix_now(), "exp": unix_now() + 300,
                    }),
                    None,
                )
            }

            async fn get(
                &self,
                uri: &str,
                peer: &str,
                bearer: Option<&str>,
                extra: Option<(&str, &str)>,
            ) -> StatusCode {
                let mut rb = Request::get(uri);
                if let Some(t) = bearer {
                    rb = rb.header(header::AUTHORIZATION, format!("Bearer {t}"));
                }
                if let Some((k, v)) = extra {
                    rb = rb.header(k, v);
                }
                let mut req = rb.body(Body::empty()).unwrap();
                let addr: SocketAddr = peer.parse().unwrap();
                req.extensions_mut().insert(ConnectInfo(addr));
                self.app.clone().oneshot(req).await.unwrap().status()
            }
        }

        const REMOTE: &str = "203.0.113.9:4000";
        const LOCAL: &str = "127.0.0.1:4000";

        #[tokio::test]
        async fn health_with_no_credentials_from_a_remote_address_is_401() {
            let s = Site::new(true).await;
            assert_eq!(
                s.get("/health", REMOTE, None, None).await,
                StatusCode::UNAUTHORIZED
            );
        }

        #[tokio::test]
        async fn an_allow_listed_bearer_reaches_health() {
            let s = Site::new(true).await;
            let t = s.token("edge-probe", AUD);
            assert_eq!(
                s.get("/health", REMOTE, Some(&t), None).await,
                StatusCode::OK
            );
        }

        #[tokio::test]
        async fn a_bearer_that_is_not_listed_or_is_for_another_audience_is_401() {
            let s = Site::new(true).await;
            let other = s.token("someone-else", AUD);
            assert_eq!(
                s.get("/health", REMOTE, Some(&other), None).await,
                StatusCode::UNAUTHORIZED
            );
            let wrong_aud = s.token("edge-probe", "another-api");
            assert_eq!(
                s.get("/health", REMOTE, Some(&wrong_aud), None).await,
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                s.get("/health", REMOTE, Some("not.a.jwt"), None).await,
                StatusCode::UNAUTHORIZED
            );
        }

        #[tokio::test]
        async fn an_expired_bearer_is_401() {
            let s = Site::new(true).await;
            let t = s.p.mint_jwt(
                serde_json::json!({
                    "iss": s.p.issuer, "aud": AUD, "sub": "edge-probe",
                    "iat": unix_now() - 900, "exp": unix_now() - 600,
                }),
                None,
            );
            assert_eq!(
                s.get("/health", REMOTE, Some(&t), None).await,
                StatusCode::UNAUTHORIZED
            );
        }

        #[tokio::test]
        async fn loopback_gets_no_exemption_with_or_without_a_forwarding_header() {
            let s = Site::new(true).await;
            assert_eq!(
                s.get("/health", LOCAL, None, None).await,
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                s.get(
                    "/health",
                    LOCAL,
                    None,
                    Some(("cf-connecting-ip", "198.51.100.7"))
                )
                .await,
                StatusCode::UNAUTHORIZED
            );
            let t = s.token("edge-probe", AUD);
            assert_eq!(
                s.get("/health", LOCAL, Some(&t), None).await,
                StatusCode::OK
            );
        }

        #[tokio::test]
        async fn a_valid_bearer_on_a_user_route_is_401() {
            let s = Site::new(true).await;
            let t = s.token("edge-probe", AUD);
            for uri in ["/api/conditions", "/", "/api/backup-status"] {
                assert_eq!(
                    s.get(uri, REMOTE, Some(&t), None).await,
                    StatusCode::UNAUTHORIZED,
                    "{uri}"
                );
            }
        }

        #[tokio::test]
        async fn with_the_flag_off_health_stays_open() {
            let s = Site::new(false).await;
            assert_eq!(s.get("/health", REMOTE, None, None).await, StatusCode::OK);
        }

        #[test]
        fn the_flag_defaults_to_off_and_a_typo_is_an_error() {
            let none = oidc::machine_config_from(|_| None).unwrap();
            assert!(!none.health_requires_auth);
            assert!(
                oidc::machine_config_from(|k| {
                    (k == "PKDUMP_HEALTH_REQUIRE_AUTH").then(|| "yes".to_string())
                })
                .is_err()
            );
            assert!(
                oidc::machine_config_from(|k| {
                    (k == "PKDUMP_OIDC_BEARER_CLIENT_IDS").then(|| "a".to_string())
                })
                .is_err()
            );
        }
    }
}
