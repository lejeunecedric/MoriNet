//! Axum router: health, login (SQLite + bcrypt), multi-vault index and gated
//! per-slug vault serving with ACL checks (Phase 2).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Extension, Form, Path, Query, Request, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE, COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::browse;
use crate::config::RuntimeConfig;
use crate::email::{invitation_email, reset_email, EmailSender, InMemorySender, SmtpSender};
use crate::session::{Claims, SessionCodec, DEFAULT_TTL_SECS};
use crate::store::{AccessibleVault, SiteBranding, Store};
use crate::webdav;

/// Invitation links are valid 24h (REQ-EMAIL-005).
const INVITE_TTL_SECS: u64 = 24 * 3600;
/// Password-reset links are valid 1h (stricter — it is a live credential).
const RESET_TTL_SECS: u64 = 3600;

pub struct AppState {
    pub cfg: RuntimeConfig,
    pub codec: SessionCodec,
    pub store: Store,
    /// Phase 5: outbound email. Injected so tests use `InMemorySender`.
    pub email: Arc<dyn EmailSender>,
    /// Phase 15 (criterion 7, C3): per-vault in-process write locks keyed by
    /// vault source-dir path, serializing check→write for WebDAV PUT (and
    /// 15-04's upload update). The std Mutex guards ONLY the map — acquired
    /// just to get-or-insert and clone the Arc, never held across an await;
    /// the tokio Mutex inside is what spans the async check→write section.
    pub vault_locks:
        std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Phase 16 (API-06, D-13): per-token fixed-window API rate limiter —
    /// `(count, window_start_unix_secs)` keyed by the SHA-256 hex of the
    /// plaintext bearer token (NEVER the plaintext itself, B2). Like
    /// [`AppState::vault_locks`], the std Mutex guards ONLY the map: the
    /// check in `api::api_rate_check` is fully synchronous and is never
    /// held across an await.
    pub api_rate: std::sync::Mutex<std::collections::HashMap<String, (u32, u64)>>,
}

/// Get-or-insert the per-vault write lock for a source dir (see
/// [`AppState::vault_locks`]). The std Mutex is released before returning.
fn vault_lock(state: &SharedState, src_dir: &std::path::Path) -> Arc<tokio::sync::Mutex<()>> {
    let key = src_dir.display().to_string();
    let mut map = state
        .vault_locks
        .lock()
        .expect("vault_locks map mutex poisoned");
    map.entry(key)
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

pub type SharedState = Arc<AppState>;

/// Embedded stylesheet for all MoriNet app pages (login, index, admin).
const STYLE_CSS: &str = include_str!("../assets/style.css");

/// Apply a complete, validated site palette to every application page. The
/// additional surfaces follow the configured background instead of the OS
/// colour scheme, so a light palette cannot inherit dark cards (or vice versa).
async fn site_stylesheet(State(state): State<SharedState>) -> Response {
    let mut css = STYLE_CSS.to_owned();
    if let Ok(Some(branding)) = state.store.get_site_branding().await {
        let parse = |value: &Option<String>| -> Option<[u8; 3]> {
            let value = value.as_deref().filter(|v| branding_color_valid(v))?;
            Some([
                u8::from_str_radix(&value[1..3], 16).ok()?,
                u8::from_str_radix(&value[3..5], 16).ok()?,
                u8::from_str_radix(&value[5..7], 16).ok()?,
            ])
        };
        if let (Some(bg), Some(text), Some(accent)) = (
            parse(&branding.background_color),
            parse(&branding.foreground_color),
            parse(&branding.accent_color),
        ) {
            let hex = |c: [u8; 3]| format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2]);
            let mix = |a: [u8; 3], b: [u8; 3], percent: u16| {
                std::array::from_fn(|i| {
                    ((u16::from(a[i]) * (100 - percent) + u16::from(b[i]) * percent + 50) / 100)
                        as u8
                })
            };
            let luminance = |c: [u8; 3]| {
                let linear = |v: u8| {
                    let v = f64::from(v) / 255.0;
                    if v <= 0.04045 {
                        v / 12.92
                    } else {
                        ((v + 0.055) / 1.055).powf(2.4)
                    }
                };
                0.2126 * linear(c[0]) + 0.7152 * linear(c[1]) + 0.0722 * linear(c[2])
            };
            let on_accent = if luminance(accent) > 0.179 {
                "#000000"
            } else {
                "#ffffff"
            };
            let scheme = if luminance(bg) > 0.179 {
                "light"
            } else {
                "dark"
            };
            let danger = if scheme == "light" {
                "#c5221f"
            } else {
                "#f28b82"
            };
            css.push_str(&format!(
                "\n:root,body.admin{{--bg:{};--text:{};--accent:{};--card:{};--card-2:{};--border:{};--muted:{};--accent-hover:{};--accent-soft:{};--link-color:{};--on-accent:{};--danger:{};color-scheme:{};}}\na,.menu-admin,.menu-edit{{color:var(--link-color)}}\n",
                hex(bg), hex(text), hex(accent), hex(mix(bg, text, 3)),
                hex(mix(bg, text, 6)), hex(mix(bg, text, 25)), hex(text),
                hex(accent), hex(mix(bg, accent, 10)), hex(mix(accent, text, 30)),
                on_accent, danger, scheme,
            ));
        }
    }
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (axum::http::header::CACHE_CONTROL, "no-store"),
        ],
        css,
    )
        .into_response()
}

/// Public source repository, shown on the admin About page (REQ-ADMIN-007).
const REPO_URL: &str = "https://github.com/lejeunecedric/MoriNet";

pub(crate) const LOGIN_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><title>MoriNet — Sign in</title>
<link rel="stylesheet" href="/assets/style.css"></head>
<body>
  <h1>MoriNet</h1>
  <!-- novalidate: the login field accepts usernames, not just emails (v1) -->
  <form method="post" action="/login" novalidate>
    <label>Login <input type="text" name="email" required></label>
    <label>Password <input type="password" name="password" required></label>
    <button type="submit">Sign in</button>
  </form>
  <p><a href="/reset">Forgot your password?</a></p>
</body>
</html>"#;

/// Phase 17 (SSO-06): login page with a conditional SSO button. When `[oidc]`
/// is absent this returns `LOGIN_HTML` byte-for-byte — existing gates untouched.
/// When present, an SSO block is inserted immediately before the password form;
/// `sso_label` is HTML-escaped (D-14 style: never trust config strings raw).
pub(crate) fn login_html(state: &SharedState) -> String {
    match state.cfg.oidc.as_ref() {
        None => LOGIN_HTML.to_string(),
        Some(cfg) => LOGIN_HTML.replacen(
            "<form method=\"post\" action=\"/login\"",
            &format!(
                "<p><a class=\"button\" href=\"/sso/login\">Se connecter via {}</a></p><p>ou</p>\n  <form method=\"post\" action=\"/login\"",
                html_escape(&cfg.sso_label)
            ),
            1,
        ),
    }
}

/// Render an app page with the embedded stylesheet + standard header/nav.
/// Every handler-generated page MUST go through this — a raw `Html(body)`
/// ships unstyled (verified in the browser: serif default, no card, no nav).
pub(crate) fn app_page(title: &str, body: &str) -> Response {
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{t}</title>
<link rel="stylesheet" href="/assets/style.css"></head>
<body>
  <h1>MoriNet</h1>
  {b}
</body>
</html>"#,
        t = html_escape(title),
        b = body
    );
    Html(html).into_response()
}

/// Authenticated variant of `app_page` that keeps the global header (brand +
/// account menu) — issue #5: the Share / Statistics / Edit pages went through
/// the bare shell and the top menu vanished on them. Every signed-in page must
/// render through this so the nav never disappears.
async fn nav_page(state: &SharedState, claims: &Claims, title: &str, body: &str) -> Response {
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{t}</title>
<link rel="stylesheet" href="/assets/style.css"></head>
<body>
  {header}
  {b}
</body>
</html>"#,
        t = html_escape(title),
        header = account_menu(state, claims).await,
        b = body
    );
    Html(html).into_response()
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_secs()
}

/// Extract cookie values from a `Cookie` header into a name→value map.
pub(crate) fn parse_cookies(header: &str) -> Option<HashMap<String, String>> {
    let mut map = HashMap::new();
    for pair in header.split(';') {
        let pair = pair.trim();
        let (name, value) = pair.split_once('=')?;
        map.insert(name.trim().to_string(), value.trim().to_string());
    }
    Some(map)
}

pub fn build_router(cfg: RuntimeConfig, store: Store) -> Router {
    // Production wiring: a real SMTP sender when [smtp] is usable, else a
    // no-op recorder so the app still boots without email configured.
    let email: Arc<dyn EmailSender> = if cfg.smtp.is_usable() {
        match SmtpSender::from_config(&cfg.smtp) {
            Ok(sender) => Arc::new(sender),
            Err(e) => {
                eprintln!("warning: [smtp] is invalid, email disabled: {e}");
                Arc::new(InMemorySender::new())
            }
        }
    } else {
        Arc::new(InMemorySender::new())
    };
    build_router_with_email(cfg, store, email)
}

/// Same router, with an explicit sender (tests inject `InMemorySender`).
pub fn build_router_with_email(
    cfg: RuntimeConfig,
    store: Store,
    email: Arc<dyn EmailSender>,
) -> Router {
    let state: SharedState = Arc::new(AppState {
        codec: SessionCodec::new(cfg.cookie_secret.clone()),
        cfg,
        store,
        email,
        vault_locks: std::sync::Mutex::new(std::collections::HashMap::new()),
        api_rate: std::sync::Mutex::new(std::collections::HashMap::new()),
    });

    // Public routes.
    let public = Router::new()
        .route("/health", get(health))
        // 16-05 (D-15): human-readable API docs — PUBLIC static HTML (zero
        // vault data, so no Bearer needed and it never counts against the
        // per-token rate limiter). Registered here, OUTSIDE the api group's
        // route_layer; matchit resolves this static ahead of the
        // `/api/v1/{*rest}` catch-all regardless of merge order.
        .route("/api/v1/docs", get(|| async { crate::api::docs_page() }))
        .route("/login", get(login_form).post(login_submit))
        // Phase 17 (SSO-01): generic OIDC SSO — always registered, the
        // handlers answer 404 when [oidc] is absent (no gate is touched).
        .route("/sso/login", get(crate::oidc::sso_login))
        .route("/sso/callback", get(crate::oidc::sso_callback))
        .route("/reset", get(reset_request_form).post(reset_request_submit))
        .route("/reset/{token}", get(reset_form).post(reset_submit))
        .route(
            "/invite/{token}",
            get(invite_accept_form).post(invite_accept_submit),
        )
        .route("/assets/style.css", get(site_stylesheet))
        .route("/assets/site-logo", get(site_logo))
        .with_state(state.clone());

    // Protected routes: vault index + per-slug vault serving.
    let protected = Router::new()
        .route("/", get(index))
        .route("/logout", post(logout))
        .route("/account", get(account_page))
        .route("/account/name", post(set_account_name))
        .route("/account/tokens", post(create_account_token))
        .route("/account/tokens/revoke", post(revoke_account_token))
        .route("/vaults/create", post(load_personal_vault))
        .route(
            "/vaults/upload",
            post(upload_local_vault).layer(axum::extract::DefaultBodyLimit::max(UPLOAD_BODY_LIMIT)),
        )
        .route("/vaults/{slug}/delete", post(delete_my_vault))
        .route("/vaults/{slug}/refresh", post(refresh_my_vault))
        .route(
            "/vault/{slug}/edit",
            get(vault_edit_page).post(vault_edit_submit),
        )
        .route(
            "/vault/{slug}/share",
            get(vault_share_page).post(vault_share_add),
        )
        .route("/vault/{slug}/share/revoke", post(vault_share_revoke))
        .route("/vault/{slug}/share/hide", post(vault_share_hide))
        .route("/vault/{slug}/stats", get(vault_stats))
        .route("/vault/{slug}/okf-export.zip", get(okf_export))
        .route("/vault", get(vault_root_redirect))
        .route("/vault/{slug}/", get(vault_index))
        .route("/vault/{slug}/{*rest}", get(vault_file))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_session,
        ))
        .with_state(state.clone());

    // Admin routes: gate by role=admin (require_admin is self-contained — it
    // verifies the cookie itself since require_session is not in this chain).
    let admin = Router::new()
        .route("/admin", get(admin_dashboard))
        .route(
            "/admin/branding",
            get(admin_branding)
                .post(admin_branding_save)
                .layer(axum::extract::DefaultBodyLimit::max(600 * 1024)),
        )
        .route("/admin/about", get(admin_about))
        .route("/admin/users", get(admin_users))
        .route("/admin/users/invite", post(admin_invite))
        .route("/admin/users/role", post(admin_user_role))
        .route("/admin/vaults", get(admin_vaults))
        .route("/admin/browse", get(admin_browse))
        .route("/admin/groups", get(admin_groups).post(admin_create_group))
        .route("/admin/groups/create", post(admin_create_group))
        .route("/admin/groups/{id}/delete", post(admin_delete_group))
        .route("/admin/groups/{id}/members", post(admin_group_members))
        .route("/admin/groups/{id}/rename", post(admin_rename_group))
        .route("/admin/groups/{id}/limit", post(admin_group_limit))
        .route("/admin/vaults/{slug}/groups", post(admin_vault_groups))
        .route("/admin/vaults/create", post(admin_create_vault))
        .route("/admin/vaults/{slug}/perms", get(admin_perms))
        .route("/admin/vaults/{slug}/delete", post(admin_delete_vault))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_admin))
        .with_state(state.clone());

    // WebDAV (Phase 6). Method-routing inside one catch-all handler (PROPFIND
    // is not a known method in the router, so it cannot be a .route() verb).
    let webdav = Router::new()
        .route("/webdav/{slug}", any(webdav_entry))
        .route("/webdav/{slug}/{*rest}", any(webdav_entry))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_dav_auth,
        ))
        .with_state(state.clone());

    // MCP (Phase 10): Bearer API token, stateless StreamableHttp (rmcp).
    let mcp = Router::new()
        .route("/mcp", any(mcp_entry))
        .with_state(state.store.clone());

    // REST API (Phase 16): Bearer-only standalone group with its own
    // route_layer — a SIBLING of `.merge(mcp)`, never inside `protected`
    // (D-01/B4: require_session cookies must never authenticate /api/v1).
    let api = crate::api::router(&state);

    public
        .merge(protected)
        .merge(admin)
        .merge(webdav)
        .merge(mcp)
        .merge(api)
}

/// `ANY /mcp` — MCP StreamableHttp endpoint (Phase 10). Auth is a dedicated
/// Bearer API token (never the password, never the session cookie). The rmcp
/// service is stateless: one fresh server instance per request, bound to the
/// user behind the token, so tools can never cross users.
async fn mcp_entry(State(store): State<Store>, req: Request) -> Response {
    let bearer = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.trim().to_string());
    let user = match bearer {
        Some(token) => store.user_for_api_token(&token).await.ok().flatten(),
        None => None,
    };
    let Some(user) = user else {
        return (
            StatusCode::UNAUTHORIZED,
            [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
            axum::Json(serde_json::json!({
                "error": "a valid Bearer API token is required (create one on /account)"
            })),
        )
            .into_response();
    };
    use rmcp::transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    };
    use tower::ServiceExt;
    let store2 = store.clone();
    let email = user.email.clone();
    let service = StreamableHttpService::new(
        move || Ok(crate::mcp::MoriMcp::new(store2.clone(), email.clone())),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false) // stateless for legacy versions too
            .with_json_response(true),
    );
    match service.oneshot(req).await {
        Ok(resp) => resp.into_response(),
        Err(e) => error_page(&format!("mcp transport error: {e}")),
    }
}

/// WebDAV gate: HTTP Basic against the same bcrypt users table, then the
/// per-vault ACL. Returns 401 with a challenge when creds are missing/bad.
async fn require_dav_auth(
    State(state): State<SharedState>,
    mut req: Request,
    next: Next,
) -> Response {
    let creds = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(webdav::parse_basic);

    let unauthorized = || {
        (
            StatusCode::UNAUTHORIZED,
            [webdav::www_authenticate_basic()],
            "authentication required",
        )
            .into_response()
    };

    let Some((user, pass)) = creds else {
        return unauthorized();
    };
    match state.store.verify_login(&user, &pass).await {
        Ok(Some(user)) => {
            // Same pattern as require_session: hand the verified identity to
            // the handler as an extension.
            req.extensions_mut().insert(Claims {
                email: user.email,
                expires_at: 0,
            });
            next.run(req).await
        }
        Ok(None) => unauthorized(),
        Err(e) => {
            eprintln!("webdav verify_login failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Admin gate (REQ-ADMIN-001): valid cookie + role=admin, else 403.
async fn require_admin(State(state): State<SharedState>, mut req: Request, next: Next) -> Response {
    let claims = req
        .headers()
        .get(COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_cookies)
        .and_then(|cookies| cookies.get(&state.cfg.cookie_name).cloned())
        .and_then(|token| state.codec.verify_session(&token, unix_now()));

    let is_admin = match claims.as_ref() {
        Some(claims) => state
            .store
            .role_for(&claims.email)
            .await
            .ok()
            .flatten()
            .map(|r| r == "admin")
            .unwrap_or(false),
        None => false,
    };

    if is_admin {
        // Expose the verified claims to the handler (shared account menu).
        if let Some(claims) = claims {
            req.extensions_mut().insert(claims);
        }
        next.run(req).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

// ---------- handlers ----------

async fn health() -> Json<&'static str> {
    Json("ok")
}

async fn login_form(State(state): State<SharedState>) -> Html<String> {
    Html(login_html(&state))
}

#[derive(Debug, Deserialize)]
struct LoginParams {
    email: String,
    password: String,
}

async fn login_submit(
    State(state): State<SharedState>,
    Form(params): Form<LoginParams>,
) -> Response {
    let user = state
        .store
        .verify_login(&params.email, &params.password)
        .await
        .ok()
        .flatten();
    match user {
        Some(_) => {
            let token = state
                .codec
                .sign(&params.email, unix_now(), DEFAULT_TTL_SECS);
            let cookie = format!(
                "{}={token}; HttpOnly; Path=/; SameSite=Lax",
                state.cfg.cookie_name
            );
            let headers: HeaderMap = HeaderMap::from_iter([(SET_COOKIE, cookie.parse().unwrap())]);
            (headers, Redirect::to("/")).into_response()
        }
        None => (StatusCode::UNAUTHORIZED, Html(login_html(&state))).into_response(),
    }
}

/// Auth middleware: valid signed session cookie required, otherwise redirect to
/// /login. On success the verified claims are inserted as request extensions so
/// downstream handlers know who is calling.
async fn require_session(
    State(state): State<SharedState>,
    mut req: Request,
    next: Next,
) -> Response {
    let claims = req
        .headers()
        .get(COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_cookies)
        .and_then(|cookies| cookies.get(&state.cfg.cookie_name).cloned())
        .and_then(|token| state.codec.verify_session(&token, unix_now()));

    match claims {
        Some(claims) => {
            req.extensions_mut().insert(claims);
            next.run(req).await
        }
        None => Redirect::to("/login").into_response(),
    }
}

async fn vault_root_redirect() -> Redirect {
    Redirect::to("/")
}

/// `POST /logout` — clear the session cookie and return to /login.
/// The cookie is expired (Max-Age=0) so the browser drops it immediately.
async fn logout(State(state): State<SharedState>) -> Response {
    let cookie = format!(
        "{}={{}}; HttpOnly; Path=/; SameSite=Lax; Max-Age=0",
        state.cfg.cookie_name
    );
    let headers: HeaderMap = HeaderMap::from_iter([(SET_COOKIE, cookie.parse().unwrap())]);
    (headers, Redirect::to("/login")).into_response()
}

/// Render ONE vault row `<li>`. Both index lists call this single helper, so
/// "My vaults" and "Shared with me" rows are structurally identical by
/// construction (10.1-02 Task 1: parity is impossible to break).
///
/// Phase 18 (D-05): OKF badge pill for vault cards. Defensive serde
/// (T-18-03): unparseable `okf_json` renders nothing; only typed integers
/// and the html-escaped version reach HTML (T-18-06). Zero new CSS — reuses
/// the `.menu-btn` pill + `<small>` precedent (D-05).
///
/// Phase 21 (UI-01, D-02/D-04): the pill is a clickable in-flow `<details>`
/// summary (NOT `class="menu"` — those classes are absolutely positioned
/// for the header, 21-PATTERNS §3). The panel shows version, concepts/total,
/// index.md/log.md presence, scan date, and the capped escaped
/// non-conformant list; the not-a-bundle arm lists the failing reasons.
/// Data comes from the STORED scan only (D-01) — never a re-scan here.
fn okf_badge_html(json: Option<&str>) -> String {
    let Some(j) = json else {
        return String::new();
    };
    let Ok(stats) = serde_json::from_str::<crate::okf::OkfStats>(j) else {
        return String::new();
    };
    // Shared tail (D-04): scan date + capped non-conformant file list.
    // Every path passes html_escape (T-21-01: stored-XSS gate).
    let mut detail = format!(
        "<small style=\"display:block\">scanned {}</small>",
        epoch_secs_to_utc_date(stats.scanned_at)
    );
    if !stats.non_conformant.is_empty() {
        detail.push_str("<small style=\"display:block\">non-conformant files</small><ul>");
        for p in &stats.non_conformant {
            detail.push_str(&format!("<li>{}</li>", html_escape(p)));
        }
        if stats.misses_overflow > 0 {
            detail.push_str(&format!("<li>+{} more</li>", stats.misses_overflow));
        }
        detail.push_str("</ul>");
    }
    match stats.version.as_deref() {
        // D-04: clickable pill explaining WHY it is not a bundle.
        None => {
            let mut reasons = String::new();
            if stats.concepts == 0 {
                reasons.push_str(&format!("<li>no concepts (0/{})</li>", stats.total));
            } else if stats.total > 0 && stats.concepts * 100 < stats.total * 80 {
                reasons.push_str(&format!(
                    "<li>below the 80 % concept ratio ({}/{})</li>",
                    stats.concepts, stats.total
                ));
            }
            if !stats.has_index {
                reasons.push_str("<li>missing index.md</li>");
            }
            if !stats.has_log {
                reasons.push_str("<li>missing log.md</li>");
            }
            format!(
                "<details class=\"menu\" style=\"flex-shrink:0\"><summary class=\"menu-btn\" style=\"white-space:nowrap\">not an OKF bundle</summary>\
                 <div class=\"menu-body\"><ul>{reasons}</ul>{detail}</div></details>"
            )
        }
        Some(v) => format!(
            "<details class=\"menu\" style=\"flex-shrink:0\"><summary class=\"menu-btn\" style=\"white-space:nowrap\">OKF v{v} — {c}/{t} concepts</summary>\
             <div class=\"menu-body\"><small style=\"display:block\">version {v} · {c}/{t} concepts · index.md: {idx} · log.md: {log}</small>\
             {detail}</div></details>",
            v = html_escape(v),
            c = stats.concepts,
            t = stats.total,
            idx = if stats.has_index {
                "present"
            } else {
                "missing"
            },
            log = if stats.has_log { "present" } else { "missing" },
        ),
    }
}

/// Epoch seconds → `YYYY-MM-DD` UTC (civil-from-days reference algorithm;
/// no chrono dependency, D-10). Deliberately standalone: the existing
/// `fmt_date` has a latent doy/doe mix-up for day-of-month (18-03 notes).
fn epoch_secs_to_utc_date(secs: u64) -> String {
    let z = (secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // era floor-divide keeps doe in [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 {
        yoe + era * 400 + 1
    } else {
        yoe + era * 400
    };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Fixed action labels per language, in display order:
/// Edit, Refresh, Share, Statistics, Delete, Remove.
/// Pure lookup — unknown or missing languages fall back to English.
fn vault_action_labels(lang: &str) -> [&'static str; 6] {
    match lang {
        "fr" => [
            "Modifier",
            "Actualiser",
            "Partager",
            "Statistiques",
            "Supprimer",
            "Retirer",
        ],
        "es" => [
            "Editar",
            "Actualizar",
            "Compartir",
            "Estadísticas",
            "Eliminar",
            "Quitar",
        ],
        "de" => [
            "Bearbeiten",
            "Aktualisieren",
            "Teilen",
            "Statistiken",
            "Löschen",
            "Entfernen",
        ],
        _ => ["Edit", "Refresh", "Share", "Statistics", "Delete", "Remove"],
    }
}

/// `can_share` is computed by the caller via `store.can_share` — it only
/// matters for shared rows; owner rows always render the full action set.
fn vault_row(a: &AccessibleVault, can_share: bool, okf_badge: &str, lang: &str) -> String {
    let [edit, refresh, share, stats, delete, remove] = vault_action_labels(lang);
    let slug = html_escape(&a.vault.slug);
    let name = html_escape(&a.vault.name);
    // Shared rows carry no role tag — the action set already encodes the
    // role (Refresh only appears for writers). Only personal rows keep a tag.
    let tag = if a.personal {
        " <small>(private)</small>"
    } else {
        ""
    };
    let mut actions = String::new();
    if a.personal {
        // The owner manages their own vault: edit settings, pull upstream
        // updates, share it, inspect stats, or remove it (which frees the
        // quota slot). Quiet styling on Delete — the accent stays on the one
        // primary action per row.
        actions.push_str(&format!(
            r#"<a class="btn-ghost" href="/vault/{s}/edit">{edit}</a><form method="post" action="/vaults/{s}/refresh"><button type="submit" class="btn-ghost">{refresh}</button></form><a class="btn-ghost" href="/vault/{s}/share">{share}</a><a class="btn-ghost" href="/vault/{s}/stats">{stats}</a><form method="post" action="/vaults/{s}/delete" onsubmit="return confirm('Remove this vault from your collection?')"><button type="submit" class="btn-quiet">{delete}</button></form>"#,
            s = slug,
        ));
    } else {
        // A sharee / group member sees the role-gated subset: Refresh only
        // for writers, Share only when re-sharing is allowed, Statistics
        // always, and "Remove" (hide from my view) only for direct shares.
        if a.role == "write" {
            actions.push_str(&format!(
                r#"<form method="post" action="/vaults/{s}/refresh"><button type="submit" class="btn-ghost">{refresh}</button></form>"#,
                s = slug,
            ));
        }
        if can_share {
            actions.push_str(&format!(
                r#"<a class="btn-ghost" href="/vault/{s}/share">{share}</a>"#,
                s = slug,
            ));
        }
        actions.push_str(&format!(
            r#"<a class="btn-ghost" href="/vault/{s}/stats">{stats}</a>"#,
            s = slug,
        ));
        if a.direct_share {
            actions.push_str(&format!(
                r#"<form method="post" action="/vault/{s}/share/hide"><button type="submit" class="btn-quiet">{remove}</button></form>"#,
                s = slug,
            ));
        }
    }
    format!(
        r#"<li style="flex-wrap:wrap"><a class="vault-name" href="/vault/{s}/">{n}</a>{t}{b}<span class="vault-actions">{acts}</span></li>"#,
        s = slug,
        n = name,
        t = tag,
        b = okf_badge,
        acts = actions,
    )
}

/// The vault cockpit (10.1-02): three panels — My vaults, Shared with me,
/// Load a vault. Both lists render through `vault_row` (structural parity).
async fn index(State(state): State<SharedState>, Extension(claims): Extension<Claims>) -> Response {
    let lang = state
        .store
        .get_site_branding()
        .await
        .ok()
        .flatten()
        .map(|b| b.site_language)
        .filter(|l| matches!(l.as_str(), "en" | "fr" | "es" | "de"))
        .unwrap_or_else(|| "en".to_string());
    // The listing uses the group + share model (plan 01): own personal vaults
    // plus everything reached through groups or direct email shares.
    let accessible = state
        .store
        .accessible_vaults(&claims.email)
        .await
        .unwrap_or_default();
    let mut own_items = String::new();
    let mut shared_items = String::new();
    for a in &accessible {
        if a.personal {
            let badge = okf_badge_html(
                state
                    .store
                    .vault_okf(&a.vault.slug)
                    .await
                    .ok()
                    .flatten()
                    .as_deref(),
            );
            own_items.push_str(&vault_row(a, false, &badge, &lang));
            own_items.push('\n');
        } else {
            // Per-row gate for the Share button (owner | admin | sharee with
            // allow_reshare). A store error degrades to "no Share button".
            let can_share = state
                .store
                .can_share(&claims.email, &a.vault.slug)
                .await
                .unwrap_or(false);
            let badge = okf_badge_html(
                state
                    .store
                    .vault_okf(&a.vault.slug)
                    .await
                    .ok()
                    .flatten()
                    .as_deref(),
            );
            shared_items.push_str(&vault_row(a, can_share, &badge, &lang));
            shared_items.push('\n');
        }
    }
    let list = |items: &str, empty: &str| -> String {
        if items.is_empty() {
            format!(r#"<p class="empty">{empty}</p>"#)
        } else {
            format!(r#"<ul class="vault-list">{items}</ul>"#)
        }
    };
    // Phase 12 (D-05): server-rendered locked flag — the popup script is
    // rendered ONLY for a locked account; other users' pages stay byte-identical.
    let locked_script = if is_locked(&state, &claims.email).await {
        LOCKED_ACCOUNT_JS
    } else {
        ""
    };
    // Accueil branding: each stored color overrides its CSS variable only
    // when it passes `branding_color_valid`. A DB error, a missing row, or
    // no valid color at all yields no <style> fragment — the current look
    // stays unchanged. No unvalidated value is ever interpolated.
    let branding_style = match state.store.get_site_branding().await {
        Ok(Some(b)) => {
            let mut vars = String::new();
            for (name, value) in [
                ("--bg", b.background_color.as_deref()),
                ("--text", b.foreground_color.as_deref()),
                ("--accent", b.accent_color.as_deref()),
            ] {
                if let Some(c) = value.filter(|c| branding_color_valid(c)) {
                    vars.push_str(&format!("{name}:{c};"));
                }
            }
            if vars.is_empty() {
                String::new()
            } else {
                format!("<style>:root{{{vars}}}</style>")
            }
        }
        _ => String::new(),
    };
    // The shared header carries the admin menu (role=admin only) — no extra
    // admin link here. The "Load a vault" panel is always rendered: it is how
    // a user with no vault yet (e.g. the demo account) loads one (REQ-VLT-005).
    // TDD GREEN (branding_site_name_roundtrip): the <title> carries the
    // stored site_name, HTML-escaped; a missing row, a DB error, or an
    // empty name falls back to the "MoriNet" literal.
    let site_name = state
        .store
        .get_site_branding()
        .await
        .ok()
        .flatten()
        .map(|b| b.site_name)
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| "MoriNet".to_string());
    let site_name = html_escape(&site_name);
    let (vaults, my_vaults, shared_with_me, load_a_vault) = match lang.as_str() {
        "fr" => (
            "Coffres",
            "Mes coffres",
            "Partagés avec moi",
            "Charger un coffre",
        ),
        "es" => (
            "Bóvedas",
            "Mis bóvedas",
            "Compartidos conmigo",
            "Cargar una bóveda",
        ),
        "de" => (
            "Tresore",
            "Meine Tresore",
            "Mit mir geteilt",
            "Tresor laden",
        ),
        _ => ("Vaults", "My vaults", "Shared with me", "Load a vault"),
    };
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="{lang}">
<head><meta charset="utf-8"><title>{site_name} — Vaults</title>
<link rel="stylesheet" href="/assets/style.css">{branding}</head>
<body>
  {header}
  <h1>{vaults}</h1>
  <section class="panel">
<h2>{my_vaults}</h2>
{own}
</section>
<section class="panel">
<h2>{shared_with_me}</h2>
{shared}
</section>
<section class="panel">
<h2>{load_a_vault}</h2>
<form method="post" action="/vaults/create" class="stacked">
  <div class="field"><label for="lv-name">Name</label><input id="lv-name" type="text" name="name" placeholder="e.g. My Wiki"></div>
  <div class="field field-wide"><label for="lv-url">GitHub URL</label><input id="lv-url" type="url" name="url" required placeholder="https://github.com/owner/repo"></div>
  <div class="field"><label for="lv-token">Token <small>(optional)</small></label><input id="lv-token" type="text" name="token" placeholder="private repos only"></div>
  <button type="submit">Load vault</button>
  <button type="button" id="load-local-btn">Load local</button><input id="local-files" type="file" webkitdirectory multiple hidden><span id="up-count" class="empty"></span>
</form>
<div id="upload-status"></div>
{autofill}{upload}{locked}
</section>
<footer class="site-footer">powered by <a href="https://github.com/lejeunecedric/MoriNet">MoriNet</a></footer>
</body>
</html>"#,
        header = account_menu(&state, &claims).await,
        own = list(&own_items, "No personal vaults yet."),
        shared = list(&shared_items, "No shared vaults yet."),
        autofill = AUTOFILL_NAME_JS,
        upload = LOCAL_UPLOAD_JS,
        locked = locked_script,
        branding = branding_style,
    );
    Html(html).into_response()
}

async fn vault_index(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Path(slug): Path<String>,
) -> Response {
    serve_vault_file(&state, &claims.email, &slug, "index.html").await
}

async fn vault_file(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Path((slug, rest)): Path<(String, String)>,
) -> Response {
    serve_vault_file(&state, &claims.email, &slug, &rest).await
}

/// Serve-time override re-showing mdBook's toc.js chapter numbers (D-09):
/// the exact inverse of the global hide rule in `assets/zoom.css`. Static
/// raw-string const — no interpolation (pitfall #25, T-12-12).
const PAGE_NUMBERS_OVERRIDE: &str =
    r#"<style>.chapter-item a > strong[aria-hidden="true"]{display:inline;}</style>"#;

/// Compat tranche (legacy chrome i18n): shim localizing the OLD MoriNet
/// controls in converted vaults whose pages still reference the previously
/// generated `theme/morinet.js`. Inlined at serve time via include_str!
/// (no disk writes); the original script tag is never modified or
/// neutralized.
const LEGACY_CHROME_I18N_JS: &str = include_str!("../assets/legacy-chrome-i18n.js");

/// The two inline-theme literals present in EVERY built mdBook page (D-10),
/// verified verbatim on a real built book. Exact-match replace only.
const THEME_LIGHT_LITERAL: &str = r#"default_light_theme = "light";"#;
const THEME_DARK_LITERAL: &str = r#"default_dark_theme = "navy";"#;

/// Review fix (LOW, defense-in-depth): the same whitelist the Edit form
/// enforces at write time (plan 12-02) — the serve-time rewrite only ever
/// substitutes one of these tokens, never a raw column value.
const THEME_WHITELIST: [&str; 5] = ["light", "navy", "rust", "coal", "ayu"];

/// Per-vault display options applied to served HTML at serve time (D-08:
/// no rebuild, no book.toml change). `theme` is whitelist-bounded at write
/// time (plan 12-02); this is a fixed-literal substitution, not templating,
/// and is inert when the literals are absent (T-12-11).
fn apply_vault_display_options(html: &mut String, keep_page_numbers: bool, theme: &str) {
    if keep_page_numbers {
        if let Some(pos) = html.rfind("</body>") {
            html.insert_str(pos, PAGE_NUMBERS_OVERRIDE);
        }
    }
    if !theme.is_empty() && THEME_WHITELIST.contains(&theme) {
        // `contains` guards before any `replace` (T-12-13: no work on pages
        // without the literals, no regex engine).
        if html.contains(THEME_LIGHT_LITERAL) {
            let replacement = format!(r#"default_light_theme = "{theme}";"#);
            *html = html.replace(THEME_LIGHT_LITERAL, &replacement);
        }
        if html.contains(THEME_DARK_LITERAL) {
            let replacement = format!(r#"default_dark_theme = "{theme}";"#);
            *html = html.replace(THEME_DARK_LITERAL, &replacement);
        }
    }
}

/// Phase 22 (D-11, FLAGGED Phase 19 D-03): the dead-links banner — ONE
/// inline-styled element with ZERO assets/*.css edits (inline styles also
/// dodge the stale include_str! rebuilt-converted-vault problem). The
/// banner carries NO link targets — only the numeric total + the escaped
/// slug (T-22-25). Styled with mdBook theme CSS variables + fallbacks so
/// it adapts to the vault's theme; persistent while total > 0, not
/// dismissible in v1.
fn dead_links_banner_html(slug: &str, total: usize) -> String {
    format!(
        "<div id=\"morinet-dead-links\" style=\"background: var(--sidebar-bg, #fff3cd); color: var(--fg, #856404); padding: 8px 16px; border-bottom: 1px solid var(--table-border, #e0d4a8); font-size: 14px;\">⚠ {total} dead link(s) in this vault — <a href=\"/vault/{slug}/stats#dead-links\" style=\"color: inherit;\">view report</a></div>",
        slug = html_escape(slug),
    )
}

/// ACL check + safe file serving from the vault's compiled book directory.
/// Issue #9: every served vault page must carry the vault chrome (zoom +
/// Close vault). Converted vaults already wire `theme/zoom.css` +
/// `theme/morinet.js` via mdBook's `additional-css`/`additional-js`; native
/// mdBook vaults have no `theme/` files at all, so inline the chrome assets
/// at serve time. Pages that already reference the chrome get nothing extra,
/// except converted pages referencing `morinet.js`, which get the
/// legacy-chrome i18n shim (compat tranche) just before `</body>`.
///
/// Three distinct passes (D-08, CONTEXT pitfall; Phase 22 D-11): PASS 1
/// injects the chrome (skipped for converted pages that already wire it —
/// the early-return must NOT gate the other passes); the banner pass
/// inserts the dead-links banner right after the `<body>` opening tag on
/// ALL pages (independent of PASS 1); PASS 2 applies the per-vault display
/// options to ALL HTML pages, converted or native.
fn inject_vault_chrome(
    bytes: Vec<u8>,
    keep_page_numbers: bool,
    theme: &str,
    dead_links_banner: Option<&str>,
) -> Vec<u8> {
    let Ok(html) = std::str::from_utf8(&bytes) else {
        return bytes; // not UTF-8: leave binary/odd payloads alone
    };
    let mut html = html.to_string();
    // PASS 1 — vault chrome. Converted pages already reference zoom.css /
    // morinet.js: skip injection, but fall through to the other passes.
    if !html.contains("zoom.css") && !html.contains("morinet.js") {
        if let Some(pos) = html.rfind("</body>") {
            let mut out = String::with_capacity(html.len() + 8192);
            out.push_str(&html[..pos]);
            out.push_str("<style>");
            out.push_str(crate::obsidian::tree::ZOOM_CSS);
            out.push_str("</style><script>");
            out.push_str(crate::obsidian::tree::MORINET_JS);
            out.push_str("</script>");
            out.push_str(&html[pos..]);
            html = out;
        }
    } else if html.contains("morinet.js") {
        if let Some(pos) = html.rfind("</body>") {
            let shim = format!("<script>{LEGACY_CHROME_I18N_JS}</script>");
            html.insert_str(pos, &shim);
        }
    }
    // BANNER pass — Phase 22 (D-11): INDEPENDENT of the chrome pass, so it
    // runs on ALL vault HTML pages including converted pages that hit the
    // PASS-1 early-return. Inserted immediately AFTER the first `<body...>`
    // opening tag; no `<body>` tag → skip defensively, never panic
    // (T-22-25). The banner string is server-built (numeric total +
    // escaped slug only) — never user-controlled HTML.
    if let Some(banner) = dead_links_banner {
        if let Some(body_start) = html.find("<body") {
            if let Some(gt) = html[body_start..].find('>') {
                let insert_at = body_start + gt + 1;
                html.insert_str(insert_at, banner);
            }
        }
    }
    // PASS 2 — per-vault display options, for every HTML page.
    apply_vault_display_options(&mut html, keep_page_numbers, theme);
    html.into_bytes()
}

/// GSD tranche "langue chrome vault": pure helper stamping the site UI
/// language into vault HTML so the injected chrome can localize
/// client-side. Whitelists fr/es/de/en, anything else falls back to "en".
/// Inserts `<meta name="morinet-ui-language" content="{code}">` immediately
/// after the first real `<head...>` opening tag (the `<head` literal must be
/// followed immediately by `>` or ASCII whitespace, so `<header>`/`<headache>`
/// never match); non-UTF-8 payloads or pages
/// without a `<head>` tag are returned byte-identical. Never touches the
/// book's own `lang` attribute.
fn inject_vault_ui_language(bytes: Vec<u8>, lang: &str) -> Vec<u8> {
    let code = match lang {
        "fr" | "es" | "de" | "en" => lang,
        _ => "en",
    };
    let Ok(html) = std::str::from_utf8(&bytes) else {
        return bytes; // not UTF-8: leave binary/odd payloads alone
    };
    let mut search_from = 0;
    let head_start = loop {
        let Some(rel) = html[search_from..].find("<head") else {
            return bytes; // no real <head> tag: nothing to attach the meta to
        };
        let start = search_from + rel;
        let after = start + "<head".len();
        match html[after..].chars().next() {
            Some(c) if c == '>' || c.is_ascii_whitespace() => break start,
            // `<header>`, `<headache>`, bare `<head` at EOF: not a <head> tag.
            _ => search_from = after,
        }
    };
    let Some(gt) = html[head_start..].find('>') else {
        return bytes; // malformed <head without '>': defensive no-op
    };
    let insert_at = head_start + gt + 1;
    let mut out = String::with_capacity(html.len() + 64);
    out.push_str(&html[..insert_at]);
    out.push_str("<meta name=\"morinet-ui-language\" content=\"");
    out.push_str(code);
    out.push_str("\">");
    out.push_str(&html[insert_at..]);
    out.into_bytes()
}

async fn serve_vault_file(state: &AppState, email: &str, slug: &str, rest: &str) -> Response {
    // Access gate (REQ-VAULT-004): admin, owner of a personal vault, or a group
    // grant. Reading only needs read; writing (WebDAV PUT) needs write.
    match state.store.access_for(email, slug).await {
        Ok(a) if a.can_read() => {}
        Ok(_) => return StatusCode::FORBIDDEN.into_response(),
        Err(e) => {
            eprintln!("access_for failed: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    // Site UI language for the vault chrome (GSD tranche langue): singleton
    // branding, fallback "en"; the helper re-whitelists defensively.
    let ui_lang = state
        .store
        .get_site_branding()
        .await
        .ok()
        .flatten()
        .map(|b| b.site_language)
        .unwrap_or_else(|| "en".to_string());

    // Resolve book dir for this slug, from the same model that granted access.
    let accessible = state
        .store
        .accessible_vaults(email)
        .await
        .unwrap_or_default();
    let Some(vault) = accessible.iter().find(|a| a.vault.slug == slug) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let book_dir = std::path::PathBuf::from(&vault.vault.book_path);

    // Phase 22 (D-11): the dead-links banner is OWNER-GATED on the
    // serve-path AccessibleVault's `personal` flag — one indexed point
    // query on the hot path, owner views only; readers/sharees skip the
    // fetch ENTIRELY (T-22-26/27). Accepted limitation (planner decision
    // c): an admin viewing a non-personal-scope vault gets the stats
    // report but not the banner — mirrors the stats owner-panel audience
    // without a hot-path role_for query. Parse failure or total == 0 →
    // no banner (defensive serde, the okf_line T-18-03 pattern).
    let dead_links_banner: Option<String> = if vault.personal {
        state
            .store
            .vault_dead_links(slug)
            .await
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str::<crate::dead_links::DeadLinkReport>(&j).ok())
            .filter(|r| r.total > 0)
            .map(|r| dead_links_banner_html(slug, r.total))
    } else {
        None
    };
    let dead_links_banner = dead_links_banner.as_deref();

    // Normalize the requested path and reject traversal (`..` escapes).
    let rel = rest.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    if rel.split('/').any(|c| c == "..") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let full = book_dir.join(rel);

    match tokio::fs::metadata(&full).await {
        Ok(meta) if meta.is_dir() => {
            let index = full.join("index.html");
            match tokio::fs::read(&index).await {
                Ok(bytes) => {
                    // Successful serve: record the hit without ever letting a
                    // store failure touch the response.
                    log_web_access(state, email, slug, rel);
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                        inject_vault_ui_language(
                            inject_vault_chrome(
                                bytes,
                                vault.vault.keep_page_numbers,
                                &vault.vault.theme,
                                dead_links_banner,
                            ),
                            &ui_lang,
                        ),
                    )
                        .into_response()
                }
                Err(_) => StatusCode::NOT_FOUND.into_response(),
            }
        }
        _ => match tokio::fs::read(&full).await {
            Ok(bytes) => {
                log_web_access(state, email, slug, rel);
                let ct = content_type(rel);
                let body = if ct.starts_with("text/html") {
                    inject_vault_ui_language(
                        inject_vault_chrome(
                            bytes,
                            vault.vault.keep_page_numbers,
                            &vault.vault.theme,
                            dead_links_banner,
                        ),
                        &ui_lang,
                    )
                } else {
                    bytes // non-HTML: no chrome, no banner, no language meta
                };
                ([(axum::http::header::CONTENT_TYPE, ct)], body).into_response()
            }
            Err(_) => StatusCode::NOT_FOUND.into_response(),
        },
    }
}

/// Resolve the vault's SOURCE dir for a slug, after the ACL gate.
/// Returns (source_dir, is_admin, book_dir).
async fn dav_resolve(
    state: &AppState,
    email: &str,
    slug: &str,
) -> Result<(PathBuf, bool, PathBuf, String), StatusCode> {
    let accessible = state
        .store
        .accessible_vaults(email)
        .await
        .unwrap_or_default();
    let Some(entry) = accessible.iter().find(|a| a.vault.slug == slug) else {
        return Err(StatusCode::NOT_FOUND);
    };
    let book_dir = PathBuf::from(&entry.vault.book_path);
    let Some(src) = webdav::source_dir_of(&book_dir) else {
        return Err(StatusCode::NOT_FOUND);
    };
    let is_admin = state
        .store
        .role_for(email)
        .await
        .unwrap_or(None)
        .map(|r| r == "admin")
        .unwrap_or(false);
    Ok((src, is_admin, book_dir, entry.vault.name.clone()))
}

/// Single entry point for every WebDAV verb on `/webdav/{slug}/...`.
async fn webdav_entry(State(state): State<SharedState>, req: Request) -> Response {
    // Extracted manually rather than via many extractors: PROPFIND is a custom
    // method and mixing Method/Uri/HeaderMap/Body extractors here is fragile.
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let claims = req
        .extensions()
        .get::<Claims>()
        .cloned()
        .unwrap_or_else(|| Claims {
            email: String::new(),
            expires_at: 0,
        });
    let slug = uri
        .path()
        .strip_prefix("/webdav/")
        .unwrap_or("")
        .split('/')
        .next()
        .unwrap_or("")
        .to_string();
    let body = req.into_body();
    // The Basic-auth middleware verified the user; we still re-check access per
    // vault, and remember whether it includes write (PUT needs it).
    let access = match state.store.access_for(&claims.email, &slug).await {
        Ok(a) if a.can_read() => a,
        Ok(_) => return StatusCode::FORBIDDEN.into_response(),
        Err(e) => {
            eprintln!("dav access_for failed: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let (src_dir, _is_admin, book_dir, vault_name) =
        match dav_resolve(&state, &claims.email, &slug).await {
            Ok(v) => v,
            Err(code) => return code.into_response(),
        };
    let rel = webdav::rel_from_uri(&uri, &slug);
    let base = format!("/webdav/{slug}");

    if webdav::is_propfind(&method) {
        let full = match webdav::safe_join(&src_dir, &rel) {
            Some(p) => p,
            None => return StatusCode::BAD_REQUEST.into_response(),
        };
        let meta = match tokio::fs::metadata(&full).await {
            Ok(m) => m,
            Err(_) => return StatusCode::NOT_FOUND.into_response(),
        };
        if meta.is_file() {
            // CONF-01: single-file PROPFIND carries the strong getetag too —
            // the bytes are cheap to read next to the metadata we just took.
            let etag = tokio::fs::read(&full)
                .await
                .ok()
                .map(|b| webdav::etag_of(&b));
            return webdav::file_propfind_response(
                &base,
                &rel,
                meta.len(),
                meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                etag,
            );
        }
        let depth0 = webdav::depth_of(&headers) == 0;
        return match webdav::list_dir(&src_dir, &rel, &base, depth0).await {
            Some(xml) => webdav::propfind_response(xml),
            None => StatusCode::NOT_FOUND.into_response(),
        };
    }

    match method {
        Method::GET => {
            let full = match webdav::safe_join(&src_dir, &rel) {
                Some(p) => p,
                None => return StatusCode::BAD_REQUEST.into_response(),
            };
            match tokio::fs::read(&full).await {
                Ok(bytes) => {
                    // CONF-01: strong ETag over the raw source bytes, emitted
                    // only after the can_read authz gate above.
                    let etag = webdav::etag_of(&bytes);
                    (
                        [
                            (
                                axum::http::header::CONTENT_TYPE,
                                content_type(&rel).to_string(),
                            ),
                            (axum::http::header::ETAG, etag),
                        ],
                        bytes,
                    )
                        .into_response()
                }
                Err(_) => StatusCode::NOT_FOUND.into_response(),
            }
        }
        Method::PUT => {
            // Writing needs the write role: admins, the owner of a personal
            // vault, or a group granted write.
            if !access.can_write() {
                return StatusCode::FORBIDDEN.into_response();
            }
            if rel.is_empty() {
                return StatusCode::METHOD_NOT_ALLOWED.into_response();
            }
            let full = match webdav::safe_join(&src_dir, &rel) {
                Some(p) => p,
                None => return StatusCode::BAD_REQUEST.into_response(),
            };
            // CONF-02 (PITFALLS C2): a malformed precondition fails closed to
            // 400 — never treated as Absent — before the body is even read.
            // Authz (can_write above) strictly precedes precondition checks.
            let if_match = webdav::if_match_of(&headers);
            let if_none_match = webdav::if_none_match_of(&headers);
            if if_match == webdav::Precondition::Malformed
                || if_none_match == webdav::Precondition::Malformed
            {
                return StatusCode::BAD_REQUEST.into_response();
            }
            // ROADMAP criterion 7 (C3/C5): the per-vault lock serializes the
            // whole check→write section in-process; the write itself is
            // temp-file + atomic rename via the ONE shared helper (15-04's
            // upload reuses both). The lock is released before rebuild_book.
            let (new_etag, existed) = {
                let vlock = vault_lock(&state, &src_dir);
                let _dav_guard = vlock.lock().await;
                // Review LOW-02: on a metadata error assume the file existed
                // ("modified") rather than silently mislabeling as "added".
                let existed = tokio::fs::try_exists(&full).await.unwrap_or(true);
                let current_etag = tokio::fs::read(&full)
                    .await
                    .ok()
                    .map(|b| webdav::etag_of(&b));
                let tag_hit = |tags: &Vec<String>| {
                    current_etag
                        .as_deref()
                        .is_some_and(|c| tags.iter().any(|t| t == c))
                };
                // RFC 9110 §13.1 If-Match first, then §13.2 If-None-Match.
                let reject = match &if_match {
                    webdav::Precondition::Any => !existed,
                    webdav::Precondition::Tags(tags) => !tag_hit(tags),
                    _ => false,
                } || match &if_none_match {
                    webdav::Precondition::Any => existed,
                    webdav::Precondition::Tags(tags) => tag_hit(tags),
                    _ => false,
                };
                if reject {
                    // Nothing written, no audit row, no rebuild: every 412
                    // return below-style precedes the write and the spawn.
                    return precondition_failed(current_etag.as_deref());
                }
                let bytes = match axum::body::to_bytes(body, 8 * 1024 * 1024).await {
                    Ok(b) => b,
                    Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
                };
                if let Some(parent) = full.parent() {
                    if tokio::fs::create_dir_all(parent).await.is_err() {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                }
                match webdav::write_source_atomic(&full, &bytes).await {
                    Ok(etag) => (etag, existed),
                    Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                }
            };
            // One event per PUT for the single written path (D-02): added on
            // first write, modified on rewrite. Fire-and-forget like
            // log_web_access — the 2xx never depends on it (D-04). WebDAV
            // exposes no DELETE verb, so no `removed` rows here. D-06: the
            // Basic-auth user is the actor; a WebDAV write is never forced.
            {
                let store = state.store.clone();
                let slug_c = slug.clone();
                let rel_c = rel.clone();
                let actor_c = claims.email.clone();
                tokio::spawn(async move {
                    let event_id = uuid::Uuid::new_v4().to_string();
                    let kind = if existed { "modified" } else { "added" };
                    if let Err(e) = store
                        .log_vault_change(&slug_c, &event_id, kind, &rel_c, &actor_c, false)
                        .await
                    {
                        eprintln!("vault-changes: webdav PUT log failed for {slug_c}: {e}");
                    }
                });
            }
            // Rebuild so the served HTML reflects the new note (AD-10).
            // llm-wiki sources are re-converted first (AD-14).
            rebuild_book(&book_dir, &src_dir, &vault_name);
            // CONF-05: an unconditional update keeps its historical 201; a
            // conditional update answers 200. Every success carries the new
            // ETag (CONF-03) so the next If-Match can be issued immediately.
            let status = if existed && if_match != webdav::Precondition::Absent {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            ([(axum::http::header::ETAG, new_etag)], status).into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

/// 412 response (CONF-02): names the current ETag so a client can re-sync
/// before retrying. Only reachable after `can_write` passed, so the hash
/// discloses nothing the requester could not GET anyway.
fn precondition_failed(current_etag: Option<&str>) -> Response {
    let msg = match current_etag {
        Some(e) => format!("412 Precondition Failed: current ETag is {e}\n"),
        None => "412 Precondition Failed: resource does not exist\n".to_string(),
    };
    (
        StatusCode::PRECONDITION_FAILED,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        msg,
    )
        .into_response()
}

/// Make the change go live (AD-10): llm-wiki sources are re-converted into
/// `.morinet-build/` then built; native sources are built directly; a dir
/// matching neither format has nothing to rebuild. Best-effort: a build
/// failure is logged, the write already happened (AD-14 dispatch).
fn rebuild_book(book_dir: &std::path::Path, src_dir: &std::path::Path, vault_name: &str) {
    use crate::obsidian::convert::{convert, detect, VaultFormat};
    let build_dir = match detect(src_dir) {
        VaultFormat::LlmWiki => match convert(src_dir, vault_name) {
            Ok(r) => r.build_dir,
            Err(e) => {
                eprintln!("webdav: llm-wiki convert failed after PUT: {e}");
                return;
            }
        },
        VaultFormat::Native => src_dir.to_path_buf(),
        VaultFormat::Neither => return,
    };
    match std::process::Command::new("mdbook")
        .arg("build")
        .arg(&build_dir)
        .output()
    {
        Ok(out) if out.status.success() => {
            eprintln!(
                "webdav: rebuilt {} -> {}",
                src_dir.display(),
                book_dir.display()
            );
        }
        Ok(out) => eprintln!(
            "webdav: mdbook build failed after PUT: {}",
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(_) => eprintln!("webdav: mdbook not available, book not rebuilt"),
    }
}

fn content_type(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("");
    match ext {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css",
        "js" => "text/javascript",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        _ => "application/octet-stream",
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// ---------- admin handlers (Phase 4) ----------

/// The shared header (Phase 9 nav shell): brand + "My vaults" + the account
/// menu (display name editable, email, logout) + the admin menu (role=admin
/// only). Both dropdowns are native `<details>` — no JS needed.
async fn account_menu(state: &SharedState, claims: &Claims) -> String {
    let display = state
        .store
        .display_name_for(&claims.email)
        .await
        .ok()
        .flatten();
    let label = display.unwrap_or_else(|| claims.email.clone());
    let is_admin = state
        .store
        .role_for(&claims.email)
        .await
        .ok()
        .flatten()
        .as_deref()
        == Some("admin");
    // ONE header control: the account menu carries the Admin entry too. The
    // section links live in the tab bar on admin pages — a separate Admin pill
    // next to a menu that says "admin" read as two admin buttons (clutter).
    // First letter of the display name for the avatar chip.
    let initial = label
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default();
    // The email is only shown when it differs from the display name — a demo
    // account like `admin`/`admin` would otherwise print the same string 4x.
    let email_line = if claims.email != label {
        format!(
            r#"<span class="menu-email">{}</span>"#,
            html_escape(&claims.email)
        )
    } else {
        String::new()
    };
    // GSD bandeau branding: a stored logo replaces the text+mark only when
    // logo_data/logo_mime are both present AND the sniffed type
    // (branding_image_type) confirms the stored mime. A DB error, a missing
    // row, or a mime mismatch keeps the exact existing fallback. The stored
    // site_name replaces the "MoriNet" literal in the fallback text and the
    // logo alt, always through html_escape (XSS); an empty name falls back
    // to "MoriNet". logo_position is only compared for equality, never
    // rendered.
    let branding = state.store.get_site_branding().await.ok().flatten();
    let (settings_label, edit_label, logout_label) =
        match branding.as_ref().map(|b| b.site_language.as_str()) {
            Some("fr") => ("Paramètres", "Modifier le nom affiché", "Déconnexion"),
            Some("es") => ("Ajustes", "Editar nombre visible", "Cerrar sesión"),
            Some("de") => ("Einstellungen", "Anzeigenamen bearbeiten", "Abmelden"),
            _ => ("Settings", "Edit display name", "Log out"),
        };
    let admin_entry = if is_admin {
        format!(
            r#"<hr class="menu-sep"><a class="menu-link menu-admin" href="/admin">&#9881; {settings_label}</a>"#
        )
    } else {
        String::new()
    };
    let (brand_inner, header_class) = match branding.as_ref() {
        Some(b) => {
            let logo_ok = match (&b.logo_data, &b.logo_mime) {
                (Some(bytes), Some(mime)) => branding_image_type(bytes) == Some(mime.as_str()),
                _ => false,
            };
            let site_name = if b.site_name.trim().is_empty() {
                "MoriNet".to_string()
            } else {
                html_escape(&b.site_name)
            };
            let inner = if logo_ok {
                format!(r#"<img src="/assets/site-logo" alt="{site_name}" class="site-logo">"#)
            } else {
                format!(r#"<span class="brand-mark">&#9638;</span> {site_name}"#)
            };
            let class = if b.logo_position == "right" {
                " brand-right"
            } else {
                ""
            };
            (inner, class)
        }
        None => (
            r#"<span class="brand-mark">&#9638;</span> MoriNet"#.to_string(),
            "",
        ),
    };
    format!(
        r#"<header class="mori-nav{header_class}">
  <a class="brand" href="/">{brand_inner}</a>
  <nav>
    <details class="menu">
      <summary class="menu-btn"><span class="avatar">{initial}</span> {label} <span class="caret">&#9662;</span></summary>
      <div class="menu-body">
        <a class="menu-identity" href="/account"><strong>{label}</strong>{email_line}<span class="menu-edit">&#9998; {edit_label}</span></a>
        {admin_entry}
        <hr class="menu-sep">
        <form method="post" action="/logout"><button type="submit" class="btn-ghost">{logout_label}</button></form>
      </div>
    </details>
  </nav>
</header>
{menu_js}"#,
        admin_entry = admin_entry,
        brand_inner = brand_inner,
        header_class = header_class,
        initial = html_escape(&initial),
        label = html_escape(&label),
        email_line = email_line,
        menu_js = MENU_JS,
    )
}

/// UTC YYYY-MM-DD from unix seconds — civil-from-days algorithm, no chrono
/// (hand-rolled weekday math bit us once; this one is the reference algorithm).
fn fmt_date(unix: i64) -> String {
    let z = unix.div_euclid(86_400) + 719_468;
    let era = (if z >= 0 { z } else { z - 146_097 + 1 }) / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe as i64 + era * 400;
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// `GET /account` — the account page: identity + display-name editing
/// (REQ-NAV-002) + API token management (Phase 10). The rename form lives
/// here, not inside the header dropdown: a menu is for navigation, a form is
/// editing (anti-clutter).
async fn account_page(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
) -> Response {
    Html(account_html(&state, &claims, None).await).into_response()
}

/// Renders the account page. `banner` is the one-time plaintext token shown
/// right after creation — it is NEVER rendered again for any later request.
async fn account_html(state: &SharedState, claims: &Claims, banner: Option<&str>) -> String {
    let display = state
        .store
        .display_name_for(&claims.email)
        .await
        .ok()
        .flatten();
    let label = display.unwrap_or_else(|| claims.email.clone());
    let header = account_menu(state, claims).await;
    let uid = state.store.user_id_for(&claims.email).await.ok().flatten();
    // D-13: "linked via SSO" indicator — same degrade-on-error lookup shape as
    // display_name_for / list_api_tokens above: a store failure degrades the
    // row away, never errors the page. Empty string keeps the render
    // byte-identical for password-only accounts.
    let sso_row = match uid {
        Some(uid) => match state.store.identity_for_user(uid).await.ok().flatten() {
            Some((_provider, iss, _sub)) => format!(
                "<p><small>Linked via SSO ({iss})</small></p>",
                iss = html_escape(&iss)
            ),
            None => String::new(),
        },
        None => String::new(),
    };
    let tokens = match uid {
        Some(uid) => state.store.list_api_tokens(uid).await.unwrap_or_default(),
        None => Vec::new(),
    };
    let rows: String = tokens
        .iter()
        .map(|t| {
            let used = match t.last_used_at {
                Some(ts) => fmt_date(ts),
                None => "never".to_string(),
            };
            format!(
                "<tr><td>{name}</td><td>{created}</td><td>{used}</td><td><form method=\"post\" action=\"/account/tokens/revoke\"><input type=\"hidden\" name=\"id\" value=\"{id}\"><button type=\"submit\">Revoke</button></form></td></tr>",
                name = html_escape(&t.name),
                created = fmt_date(t.created_at),
                used = used,
                id = t.id,
            )
        })
        .collect();
    let banner_html = match banner {
        Some(plain) => format!(
            "<p class=\"banner\">New token <strong>{name}</strong> — copy it now, it is shown only once:<br><code>{plain}</code></p>",
            name = "token",
            plain = html_escape(plain),
        ),
        None => String::new(),
    };
    // Same <title> branding as index/admin_page: stored site_name escaped,
    // "MoriNet" on missing row, DB error, or empty name.
    let site_name = state
        .store
        .get_site_branding()
        .await
        .ok()
        .flatten()
        .map(|b| b.site_name)
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| "MoriNet".to_string());
    let site_name = html_escape(&site_name);
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><title>{site_name} — Account</title>
<link rel="stylesheet" href="/assets/style.css"></head>
<body>
  {header}
  <h1 class="page-title">Account</h1>
  <section class="panel">
    <h2>Profile</h2>
    <p><strong>{label}</strong><br><small>{email}</small></p>{sso_row}
    <form method="post" action="/account/name" class="stacked">
      <div class="field field-wide"><label for="display-name">Display name</label><input id="display-name" type="text" name="name" value="{label}" placeholder="display name"></div>
      <button type="submit">Save</button>
    </form>
  </section>
  <section class="panel">
    <h2>API tokens</h2>
    {banner_html}
    <p>Tokens authenticate the MCP endpoint (<code>/mcp</code>) with <code>Authorization: Bearer …</code>. Shown once, revocable.</p>
    <table>
      <thead><tr><th>Name</th><th>Created</th><th>Last used</th><th></th></tr></thead>
      <tbody>{rows}</tbody>
    </table>
    <form method="post" action="/account/tokens" class="stacked">
      <div class="field field-wide"><label for="token-name">New token name</label><input id="token-name" type="text" name="name" placeholder="e.g. laptop" required></div>
      <button type="submit">Add token</button>
    </form>
  </section>
</body>
</html>"#,
        label = html_escape(&label),
        email = html_escape(&claims.email),
    )
}

#[derive(serde::Deserialize)]
struct TokenParams {
    name: String,
}

#[derive(serde::Deserialize)]
struct TokenRevokeParams {
    id: i64,
}

/// `POST /account/tokens` — mint a named API token; the plaintext is rendered
/// exactly once in the response, only its sha256 lives in the DB.
async fn create_account_token(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Form(p): Form<TokenParams>,
) -> Response {
    let name = p.name.trim();
    if name.is_empty() {
        return error_page("the token needs a name");
    }
    let uid = match state.store.user_id_for(&claims.email).await.ok().flatten() {
        Some(uid) => uid,
        None => return error_page("account not found"),
    };
    match state.store.create_api_token(uid, name).await {
        Ok((_id, plain)) => Html(account_html(&state, &claims, Some(&plain)).await).into_response(),
        Err(e) => error_page(&format!("could not create the token: {e}")),
    }
}

/// `POST /account/tokens/revoke` — delete one of the user's own tokens.
async fn revoke_account_token(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Form(p): Form<TokenRevokeParams>,
) -> Response {
    if let Some(uid) = state.store.user_id_for(&claims.email).await.ok().flatten() {
        let _ = state.store.revoke_api_token(uid, p.id).await;
    }
    Redirect::to("/account").into_response()
}

/// `POST /account/name` — the signed-in user renames themselves (REQ-NAV-002).
async fn set_account_name(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Form(p): Form<NameParams>,
) -> Response {
    let name = p.name.trim();
    if let Err(e) = state.store.set_display_name(&claims.email, name).await {
        return error_page(&format!("could not save the display name: {e}"));
    }
    Redirect::to("/").into_response()
}

fn admin_menu_labels(lang: &str) -> [&'static str; 7] {
    match lang {
        "fr" => [
            "Général",
            "Utilisateurs",
            "Groupes",
            "Coffres",
            "À propos",
            "Paramètres",
            "Quitter les paramètres",
        ],
        "es" => [
            "General",
            "Usuarios",
            "Grupos",
            "Bóvedas",
            "Acerca de",
            "Ajustes",
            "Salir de ajustes",
        ],
        "de" => [
            "Allgemein",
            "Benutzer",
            "Gruppen",
            "Tresore",
            "Über",
            "Einstellungen",
            "Einstellungen verlassen",
        ],
        _ => [
            "General",
            "Users",
            "Groups",
            "Vaults",
            "About",
            "Settings",
            "Exit Settings",
        ],
    }
}

async fn admin_page(state: &SharedState, claims: &Claims, title: &str, body: String) -> Response {
    let header = account_menu(state, claims).await;
    let branding = state.store.get_site_branding().await.ok().flatten();
    // <title> branding: stored site_name escaped, "MoriNet" on missing
    // row, DB error, or empty name (branding_site_name_roundtrip).
    let site_name = branding
        .as_ref()
        .map(|b| b.site_name.clone())
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| "MoriNet".to_string());
    let site_name = html_escape(&site_name);
    // Interface language: stored value validated against en/fr/es/de,
    // "en" on missing row, DB error, or unsupported value.
    let lang = branding
        .as_ref()
        .map(|b| b.site_language.as_str())
        .filter(|l| matches!(*l, "en" | "fr" | "es" | "de"))
        .unwrap_or("en");
    let labels = admin_menu_labels(lang);
    // Mark the current section in the pill nav ("Vault permissions" → Vaults).
    let active = |pill: &str| {
        if title == pill || title.starts_with(pill.trim_end_matches('s')) {
            " class=\"active\""
        } else {
            ""
        }
    };
    // General page only: reflect saved palette immediately after reload via an
    // inline <style> fragment placed after the stylesheet link. Each DB value
    // is interpolated only if it individually passes branding_color_valid;
    // otherwise the fragment stays empty and the stylesheet defaults apply.
    let palette_css = if title == "General" {
        let mut decls = String::new();
        if let Some(b) = branding.as_ref() {
            if let Some(c) = b
                .background_color
                .as_deref()
                .filter(|c| branding_color_valid(c))
            {
                decls.push_str(&format!("--bg:{c};"));
            }
            if let Some(c) = b
                .foreground_color
                .as_deref()
                .filter(|c| branding_color_valid(c))
            {
                decls.push_str(&format!("--text:{c};"));
            }
            if let Some(c) = b
                .accent_color
                .as_deref()
                .filter(|c| branding_color_valid(c))
            {
                decls.push_str(&format!("--accent:{c};"));
            }
        }
        if decls.is_empty() {
            String::new()
        } else {
            format!("<style>body.admin{{{decls}}}</style>")
        }
    } else {
        String::new()
    };
    Html(format!(
        r#"<!DOCTYPE html>
<html lang="{lang}">
<head><meta charset="utf-8"><title>{site_name} — {title}</title>
<link rel="stylesheet" href="/assets/style.css">{palette_css}</head>
<body class="admin">
  {header}
  <h1 class="page-title">{settings_label}</h1>
  <p class="settings-exit"><a href="/">{exit_label}</a></p>
  <nav class="subnav"><a{general} href="/admin/branding">{l_general}</a><a{users} href="/admin/users">{l_users}</a><a{groups} href="/admin/groups">{l_groups}</a><a{vaults} href="/admin/vaults">{l_vaults}</a><a{about} href="/admin/about">{l_about}</a></nav>
  <h2>{title}</h2>
  {body}
</body>
</html>"#,
        general = active("General"),
        palette_css = palette_css,
        users = active("Users"),
        groups = active("Groups"),
        vaults = active("Vaults"),
        about = active("About"),
        l_general = labels[0],
        l_users = labels[1],
        l_groups = labels[2],
        l_vaults = labels[3],
        l_about = labels[4],
        settings_label = labels[5],
        exit_label = labels[6],
    ))
    .into_response()
}

/// `GET /admin/about` — installed version + source repo (REQ-ADMIN-007).
/// The version comes from `crate::version()` (compile-time `CARGO_PKG_VERSION`),
/// so it tracks every release automatically — nothing to hardcode.
async fn admin_about(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
) -> Response {
    let body = format!(
        r#"<p><strong>morinet {version}</strong></p>
<p>Source: <a href="{repo}">{repo}</a></p>"#,
        version = crate::version(),
        repo = REPO_URL
    );
    admin_page(&state, &claims, "About", body).await
}

/// Maximum accepted size for a branding image upload: strictly 512 KiB.
const BRANDING_IMAGE_MAX_BYTES: usize = 512 * 1024;

/// Pure format check for branding color values (used by the future
/// branding save endpoint). Accepts exactly `#` followed by 6 ASCII hex
/// digits (0-9, a-f, A-F) — nothing more, nothing less.
/// This only validates the *format*; it says nothing about contrast or
/// accessibility of the chosen colors.
fn branding_color_valid(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 7 && b[0] == b'#' && b[1..].iter().all(|c| c.is_ascii_hexdigit())
}

/// Decode an allowlisted logo with explicit dimension and allocation limits.
fn branding_image_decodes(bytes: &[u8]) -> bool {
    let reader = || image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format();
    let Ok(probe) = reader() else { return false };
    if !matches!(
        probe.format(),
        Some(image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP)
    ) {
        return false;
    }
    let Ok((width, height)) = probe.into_dimensions() else {
        return false;
    };
    if width == 0
        || height == 0
        || width > 4096
        || height > 4096
        || u64::from(width) * u64::from(height) > 16_000_000
    {
        return false;
    }
    let Ok(mut decoder) = reader() else {
        return false;
    };
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    decoder.limits(limits);
    decoder.decode().is_ok()
}

/// Detect an allowlisted MIME type from the bounded input's signature.
/// Signature detection alone does not establish that the image decodes.
fn branding_image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() > BRANDING_IMAGE_MAX_BYTES {
        return None;
    }
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// `GET /admin/branding` — branding settings form pre-filled from the stored
/// singleton (logo upload + colors). When no row exists, defaults are used:
/// position `left`, colors `#f4f5f7` / `#1c1e21` / `#0b57d0`. When a row
/// exists, each stored color is used only if it passes [`branding_color_valid`],
/// otherwise the default fallback applies; the position is `right` only when
/// stored as `right`, `left` otherwise. A DB read error is a generic 500.
async fn admin_branding(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
) -> Response {
    const DEFAULT_BG: &str = "#f4f5f7";
    const DEFAULT_FG: &str = "#1c1e21";
    const DEFAULT_ACCENT: &str = "#0b57d0";

    let branding = match state.store.get_site_branding().await {
        Ok(b) => b,
        Err(_) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    };

    let (position, bg, fg, accent) = match branding.as_ref() {
        Some(b) => {
            let pos = if b.logo_position == "right" {
                "right"
            } else {
                "left"
            };
            let bg = b
                .background_color
                .as_deref()
                .filter(|c| branding_color_valid(c))
                .unwrap_or(DEFAULT_BG);
            let fg = b
                .foreground_color
                .as_deref()
                .filter(|c| branding_color_valid(c))
                .unwrap_or(DEFAULT_FG);
            let accent = b
                .accent_color
                .as_deref()
                .filter(|c| branding_color_valid(c))
                .unwrap_or(DEFAULT_ACCENT);
            (pos, bg, fg, accent)
        }
        None => ("left", DEFAULT_BG, DEFAULT_FG, DEFAULT_ACCENT),
    };

    let left_selected = if position == "left" { " selected" } else { "" };
    let right_selected = if position == "right" { " selected" } else { "" };
    let lang = branding
        .as_ref()
        .map(|b| b.site_language.as_str())
        .unwrap_or("en");
    let lang = match lang {
        "fr" | "es" | "de" => lang,
        _ => "en",
    };
    let lbl_general = admin_menu_labels(lang)[0];
    let lang_en_selected = if lang == "en" { " selected" } else { "" };
    let lang_fr_selected = if lang == "fr" { " selected" } else { "" };
    let lang_es_selected = if lang == "es" { " selected" } else { "" };
    let lang_de_selected = if lang == "de" { " selected" } else { "" };
    let (lbl_site_name, lbl_logo, lbl_logo_position, lbl_site_language, lbl_save) = match lang {
        "fr" => (
            "Nom du site",
            "Logo",
            "Position du logo",
            "Langue du site",
            "Enregistrer",
        ),
        "es" => (
            "Nombre del sitio",
            "Logo",
            "Posición del logo",
            "Idioma del sitio",
            "Guardar",
        ),
        "de" => (
            "Seitenname",
            "Logo",
            "Logo-Position",
            "Sprache der Website",
            "Speichern",
        ),
        _ => (
            "Site name",
            "Logo",
            "Logo position",
            "Site language",
            "Save",
        ),
    };
    let (
        lbl_left,
        lbl_right,
        lbl_preset,
        lbl_custom,
        lbl_claire,
        lbl_nuit,
        lbl_foret,
        lbl_sable,
        lbl_bg,
        lbl_fg,
        lbl_accent,
    ) = match lang {
        "fr" => (
            "Gauche",
            "Droite",
            "Palette prédéfinie",
            "Personnalisé",
            "Claire",
            "Nuit",
            "Forêt",
            "Sable",
            "Couleur de fond",
            "Couleur de premier plan",
            "Couleur d'accent",
        ),
        "es" => (
            "Izquierda",
            "Derecha",
            "Paleta predefinida",
            "Personalizado",
            "Clara",
            "Noche",
            "Bosque",
            "Arena",
            "Color de fondo",
            "Color de primer plano",
            "Color de acento",
        ),
        "de" => (
            "Links",
            "Rechts",
            "Vordefinierte Palette",
            "Benutzerdefiniert",
            "Hell",
            "Nacht",
            "Wald",
            "Sand",
            "Hintergrundfarbe",
            "Vordergrundfarbe",
            "Akzentfarbe",
        ),
        _ => (
            "Left",
            "Right",
            "Preset palette",
            "Custom",
            "Light",
            "Night",
            "Forest",
            "Sand",
            "Background color",
            "Foreground color",
            "Accent color",
        ),
    };
    let (lbl_intro, lbl_no_file, lbl_palette_hint) = match lang {
        "fr" => (
            "Personnalisation du logo et des couleurs.",
            "Aucun fichier sélectionné conserve le logo existant.",
            "Choisir une palette remplit les trois couleurs ci-dessous puis enregistre immédiatement le formulaire complet : tous les champs (nom, langue, position) et le fichier logo sélectionné seront enregistrés tels quels. Sans JavaScript, remplissez les couleurs à la main puis cliquez sur Enregistrer.",
        ),
        "es" => (
            "Personalización del logo y de los colores.",
            "Ningún archivo seleccionado conserva el logo existente.",
            "Elegir una paleta rellena los tres colores de abajo y guarda inmediatamente el formulario completo: todos los campos (nombre, idioma, posición) y el archivo de logo seleccionado se guardarán tal cual. Sin JavaScript, rellene los colores a mano y luego haga clic en Guardar.",
        ),
        "de" => (
            "Anpassung des Logos und der Farben.",
            "Ohne ausgewählte Datei bleibt das vorhandene Logo erhalten.",
            "Die Auswahl einer Palette füllt die drei Farben unten aus und speichert sofort das gesamte Formular: Alle Felder (Name, Sprache, Position) und die ausgewählte Logo-Datei werden unverändert gespeichert. Ohne JavaScript tragen Sie die Farben von Hand ein und klicken dann auf Speichern.",
        ),
        _ => (
            "Customize the logo and colors.",
            "No file selected keeps the existing logo.",
            "Choosing a preset fills in the three colors below and immediately saves the complete form: all fields (name, language, position) and the selected logo file will be saved as is. Without JavaScript, fill in the colors manually then click Save.",
        ),
    };
    let site_name = html_escape(
        branding
            .as_ref()
            .map(|b| b.site_name.as_str())
            .unwrap_or("MoriNet"),
    );
    let revision = branding.as_ref().map_or(0, |b| b.revision);

    let body = format!(
        r##"<h3>{lbl_general}</h3>
<p>{lbl_intro}</p>
<form id="branding-form" enctype="multipart/form-data" method="post" action="/admin/branding">
<input type="hidden" name="revision" value="{revision}">
  <p><label>{lbl_site_name} : <input type="text" name="site_name" maxlength="80" required value="{site_name}"></label></p>
  <p><label>{lbl_logo} : <input type="file" name="logo" accept="image/png,image/jpeg,image/webp"></label></p>
  <p><em>{lbl_no_file}</em></p>
  <p><label>{lbl_logo_position} :
    <select name="logo_position">
      <option value="left"{left_selected}>{lbl_left}</option>
      <option value="right"{right_selected}>{lbl_right}</option>
    </select>
  </label></p>
  <p><label>{lbl_site_language} :
    <select name="site_language">
      <option value="en"{lang_en_selected}>English</option>
      <option value="fr"{lang_fr_selected}>Français</option>
      <option value="es"{lang_es_selected}>Español</option>
      <option value="de"{lang_de_selected}>Deutsch</option>
    </select>
  </label></p>
  <p><label>{lbl_preset} :
    <select id="branding-preset">
      <option value="">{lbl_custom}</option>
      <option value="claire" data-bg="#ffffff" data-fg="#1c1e21" data-accent="#0b57d0">{lbl_claire}</option>
      <option value="nuit" data-bg="#12141a" data-fg="#e8eaed" data-accent="#8ab4f8">{lbl_nuit}</option>
      <option value="foret" data-bg="#eef4ea" data-fg="#1b2e1f" data-accent="#2e7d32">{lbl_foret}</option>
      <option value="sable" data-bg="#f5efe0" data-fg="#3a2f1d" data-accent="#b26a00">{lbl_sable}</option>
    </select>
  </label></p>
  <p><em>{lbl_palette_hint}</em></p>
  <p><label>{lbl_bg} : <input type="color" name="background_color" value="{bg}"></label></p>
  <p><label>{lbl_fg} : <input type="color" name="foreground_color" value="{fg}"></label></p>
  <p><label>{lbl_accent} : <input type="color" name="accent_color" value="{accent}"></label></p>
  <p><button type="submit">{lbl_save}</button></p>
</form>
<script>
(function () {{
  var sel = document.getElementById('branding-preset');
  var form = document.getElementById('branding-form');
  if (!sel || !form) {{ return; }}
  var submitting = false;
  form.addEventListener('invalid', function () {{ submitting = false; }}, true);
  sel.addEventListener('change', function () {{
    var opt = sel.options[sel.selectedIndex];
    if (!opt) {{ return; }}
    var bg = opt.getAttribute('data-bg');
    var fg = opt.getAttribute('data-fg');
    var accent = opt.getAttribute('data-accent');
    if (!bg || !fg || !accent) {{ return; }}
    if (submitting) {{ return; }}
    var bgInput = document.querySelector('input[name="background_color"]');
    var fgInput = document.querySelector('input[name="foreground_color"]');
    var accentInput = document.querySelector('input[name="accent_color"]');
    if (bgInput) {{ bgInput.value = bg; }}
    if (fgInput) {{ fgInput.value = fg; }}
    if (accentInput) {{ accentInput.value = accent; }}
    submitting = true;
    if (typeof form.requestSubmit === 'function') {{
      form.requestSubmit();
    }} else {{
      submitting = false;
    }}
  }});
}})();
</script>"##,
        left_selected = left_selected,
        right_selected = right_selected,
        lang_en_selected = lang_en_selected,
        lang_fr_selected = lang_fr_selected,
        lang_es_selected = lang_es_selected,
        lang_de_selected = lang_de_selected,
        site_name = site_name,
        bg = bg,
        fg = fg,
        accent = accent,
        lbl_site_name = lbl_site_name,
        lbl_logo = lbl_logo,
        lbl_logo_position = lbl_logo_position,
        lbl_site_language = lbl_site_language,
        lbl_save = lbl_save,
        lbl_left = lbl_left,
        lbl_right = lbl_right,
        lbl_preset = lbl_preset,
        lbl_custom = lbl_custom,
        lbl_claire = lbl_claire,
        lbl_nuit = lbl_nuit,
        lbl_foret = lbl_foret,
        lbl_sable = lbl_sable,
        lbl_bg = lbl_bg,
        lbl_fg = lbl_fg,
        lbl_accent = lbl_accent,
    );
    admin_page(&state, &claims, "General", body).await
}

fn branding_origin_allowed(h: &HeaderMap, base: &str) -> bool {
    let mut values = h.get_all(axum::http::header::ORIGIN).iter();
    let raw = match values.next().and_then(|v| v.to_str().ok()) {
        Some(v) => v,
        None => return false,
    };
    if values.next().is_some() {
        return false;
    }
    let candidate = match openidconnect::url::Url::parse(raw) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let expected = match openidconnect::url::Url::parse(base) {
        Ok(v) => v,
        Err(_) => return false,
    };
    if !matches!(candidate.scheme(), "http" | "https")
        || !matches!(expected.scheme(), "http" | "https")
        || !candidate.username().is_empty()
        || candidate.password().is_some()
        || candidate.path() != "/"
        || candidate.query().is_some()
        || candidate.fragment().is_some()
    {
        return false;
    }
    raw == candidate.origin().ascii_serialization() && candidate.origin() == expected.origin()
}

// POST /admin/branding — save the branding singleton (site name, language,
// logo, position, colors). Origin gate and demo-account lock refuse 403 before
// any multipart read. Unknown, duplicate or missing fields, a bad
// site_name/language/position/color, or an oversized/unrecognized logo refuse
// 400 with no write. Success upserts via save_site_branding and redirects 303
// to /admin/branding.
async fn admin_branding_save(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    headers: HeaderMap,
    mut mp: axum::extract::Multipart,
) -> Response {
    if !branding_origin_allowed(&headers, &state.cfg.base_url) {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    if is_locked(&state, &claims.email).await {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }

    let bad = |msg: &'static str| (StatusCode::BAD_REQUEST, msg).into_response();
    let mut site_name: Option<String> = None;
    let mut logo: Option<Vec<u8>> = None;
    let mut logo_position: Option<String> = None;
    let mut background_color: Option<String> = None;
    let mut foreground_color: Option<String> = None;
    let mut accent_color: Option<String> = None;
    let mut site_language: Option<String> = None;
    let mut revision: Option<String> = None;

    loop {
        let field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(_) => return bad("could not read the multipart body"),
        };
        let name = field.name().unwrap_or("").to_string();
        let duplicate = match name.as_str() {
            "site_name" => site_name.is_some(),
            "logo" => logo.is_some(),
            "logo_position" => logo_position.is_some(),
            "background_color" => background_color.is_some(),
            "foreground_color" => foreground_color.is_some(),
            "accent_color" => accent_color.is_some(),
            "site_language" => site_language.is_some(),
            "revision" => revision.is_some(),
            _ => return bad("unknown field"),
        };
        if duplicate {
            return bad("duplicate field");
        }
        if name == "logo" {
            match field.bytes().await {
                Ok(b) => logo = Some(b.to_vec()),
                Err(_) => return bad("could not read the logo file"),
            }
        } else {
            match field.text().await {
                Ok(v) => match name.as_str() {
                    "site_name" => site_name = Some(v),
                    "logo_position" => logo_position = Some(v),
                    "background_color" => background_color = Some(v),
                    "foreground_color" => foreground_color = Some(v),
                    "accent_color" => accent_color = Some(v),
                    "site_language" => site_language = Some(v),
                    "revision" => revision = Some(v),
                    _ => unreachable!("accepted names are matched above"),
                },
                Err(_) => return bad("could not read the field"),
            }
        }
    }

    // Optional site_name: when present it is trimmed, then must be 1..=80
    // chars with no control character, else 400 before any write. When
    // absent the stored name is kept (resolved after reading the old row).
    let site_name = match site_name {
        Some(raw) => {
            let trimmed = raw.trim();
            let len = trimmed.chars().count();
            if len == 0 || len > 80 || trimmed.chars().any(|c| c.is_control()) {
                return bad("site_name must be 1 to 80 chars, no control characters");
            }
            Some(trimmed.to_string())
        }
        None => None,
    };

    // Optional site_language: when present it must be exactly one of
    // en/fr/es/de (no trim, no coercion), else 400 before any write. When
    // absent the stored language is kept (resolved after reading the old row).
    let site_language = match site_language {
        Some(raw) => {
            if raw != "en" && raw != "fr" && raw != "es" && raw != "de" {
                return bad("site_language must be one of en, fr, es, de");
            }
            Some(raw)
        }
        None => None,
    };

    let revision = match revision {
        Some(raw) => match raw.parse::<i64>() {
            Ok(value) if value >= 0 => Some(value),
            _ => return bad("invalid revision"),
        },
        None => None,
    };

    let (logo_bytes, position, bg, fg, accent) = match (
        logo,
        logo_position,
        background_color,
        foreground_color,
        accent_color,
    ) {
        (Some(l), Some(p), Some(b), Some(f), Some(a)) => (l, p, b, f, a),
        _ => return bad("missing field"),
    };
    if position != "left" && position != "right" {
        return bad("logo_position must be exactly left or right");
    }
    if !branding_color_valid(&bg) || !branding_color_valid(&fg) || !branding_color_valid(&accent) {
        return bad("colors must be # followed by 6 hex digits");
    }

    // Read the current row BEFORE deciding the logo: an empty upload keeps
    // the existing one. No row yet => defaults (position left, colors None,
    // no logo). A read error is a generic 500, never a panic.
    let old = match state.store.get_site_branding().await {
        Ok(Some(b)) => b,
        Ok(None) => SiteBranding {
            logo_position: "left".to_string(),
            ..Default::default()
        },
        Err(_) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    };
    let expected_revision = revision.unwrap_or(old.revision);
    if expected_revision != old.revision {
        return (
            StatusCode::CONFLICT,
            "settings changed; reload and try again",
        )
            .into_response();
    }

    // Absent site_name keeps the stored one; with no row yet the Default
    // above yields "MoriNet".
    let site_name = site_name.unwrap_or(old.site_name);
    let site_language = site_language.unwrap_or(old.site_language);

    let (logo_data, logo_mime) = if logo_bytes.is_empty() {
        (old.logo_data, old.logo_mime)
    } else {
        // branding_image_type also rejects anything over 512 KiB; only the
        // deduced Content-Type is stored, never a client-supplied one.
        match branding_image_type(&logo_bytes) {
            Some(mime) if branding_image_decodes(&logo_bytes) => {
                (Some(logo_bytes), Some(mime.to_string()))
            }
            _ => return bad("invalid logo image (png, jpeg or webp, <= 512 KiB)"),
        }
    };

    let branding = SiteBranding {
        revision: expected_revision,
        site_name,
        site_language,
        logo_data,
        logo_mime,
        logo_position: position,
        background_color: Some(bg),
        foreground_color: Some(fg),
        accent_color: Some(accent),
    };
    match state
        .store
        .save_site_branding_if_revision(&branding, expected_revision)
        .await
    {
        Ok(true) => Redirect::to("/admin/branding").into_response(),
        Ok(false) => (
            StatusCode::CONFLICT,
            "settings changed; reload and try again",
        )
            .into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response(),
    }
}

/// `GET /assets/site-logo` — PUBLIC route (no session) serving the stored
/// site logo bytes. A DB read error is a generic 500. Anything else that is
/// not servable is 404: no branding row, no logo, empty bytes, bytes whose
/// sniffed type ([`branding_image_type`]) is unrecognized, or a sniffed
/// type that differs from the stored MIME / a stored MIME outside the
/// png/jpeg/webp whitelist. The served Content-Type is always the
/// whitelist-deduced one, never a raw stored or client-supplied string;
/// `X-Content-Type-Options: nosniff`, `Content-Disposition: inline` and
/// `Cache-Control: no-store` are set on every 200.
async fn site_logo(State(state): State<SharedState>) -> Response {
    const MIME_WHITELIST: [&str; 3] = ["image/png", "image/jpeg", "image/webp"];

    let branding = match state.store.get_site_branding().await {
        Ok(b) => b,
        Err(_) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    };
    let branding = match branding {
        Some(b) => b,
        None => return StatusCode::NOT_FOUND.into_response(),
    };
    let (bytes, stored_mime) = match (branding.logo_data, branding.logo_mime) {
        (Some(d), Some(m)) if !d.is_empty() => (d, m),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let sniffed = match branding_image_type(&bytes) {
        Some(m) => m,
        None => return StatusCode::NOT_FOUND.into_response(),
    };
    if sniffed != stored_mime || !MIME_WHITELIST.contains(&stored_mime.as_str()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, sniffed)
        .header("x-content-type-options", "nosniff")
        .header(CONTENT_DISPOSITION, "inline")
        .header("cache-control", "no-store")
        .body(axum::body::Body::from(bytes))
        .unwrap()
}

async fn admin_dashboard(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
) -> Response {
    let users = state.store.list_users().await.unwrap_or_default();
    let vaults = state.store.list_all_vaults().await.unwrap_or_default();
    let body = format!("<p>{} user(s), {} vault(s)</p>", users.len(), vaults.len());
    admin_page(&state, &claims, "Dashboard", body).await
}

/// `POST /admin/users/role` — switch a user between reader and admin
/// (REQ-GRP-007). The store also fixes the plan group (`free` / `admin`).
async fn admin_user_role(
    State(state): State<SharedState>,
    Form(p): Form<UserRoleParams>,
) -> Response {
    match state
        .store
        .set_user_role(p.email.trim(), p.role.trim())
        .await
    {
        Ok(()) => Redirect::to("/admin/users").into_response(),
        Err(e) => {
            let body = format!(
                r#"<p style="color:red">Could not set the role: {}</p>
<p><a href="/admin/users">Back</a></p>"#,
                html_escape(&e.to_string())
            );
            (StatusCode::BAD_REQUEST, Html(body)).into_response()
        }
    }
}

async fn admin_users(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
) -> Response {
    let users = state.store.list_users().await.unwrap_or_default();
    let mut rows = String::new();
    for u in &users {
        let reader_sel = if u.role != "admin" { " selected" } else { "" };
        let admin_sel = if u.role == "admin" { " selected" } else { "" };
        rows.push_str(&format!(
            r#"<tr><td>{email}</td><td>{role}</td><td>
<form method="post" action="/admin/users/role" style="display:inline">
  <input type="hidden" name="email" value="{email}">
  <select name="role"><option value="reader"{reader_sel}>reader</option><option value="admin"{admin_sel}>admin</option></select>
  <button type="submit">Set role</button>
</form></td></tr>
"#,
            email = html_escape(&u.email),
            role = html_escape(&u.role),
        ));
    }
    let body = format!(
        r#"<table border="1" cellpadding="4"><tr><th>Email</th><th>Role</th><th>Change role</th></tr>
{rows}</table>
<h3>Invite a user</h3>
<form method="post" action="/admin/users/invite" novalidate>
  <label>Login <input type="text" name="email" required></label>
  <label>Role <select name="role"><option value="reader">reader</option><option value="admin">admin</option></select></label>
  <button type="submit">Invite</button>
</form>"#
    );
    admin_page(&state, &claims, "Users", body).await
}

#[derive(Debug, Deserialize)]
struct InviteParams {
    email: String,
    #[serde(default = "default_invite_role")]
    role: String,
}

fn default_invite_role() -> String {
    "reader".to_string()
}

/// sha256 hex of a plaintext token — what actually lands in the DB.
fn token_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    hex::encode(h.finalize())
}

/// Fresh 256-bit plaintext token (the only copy that is emailed).
fn new_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

async fn admin_invite(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Form(p): Form<InviteParams>,
) -> Response {
    // Phase 5: when SMTP is configured, create an invitation token and email
    // the link. The user does NOT exist yet — it is created when the invitee
    // picks a password. Without SMTP we keep the legacy temp-password flow.
    if state.cfg.smtp.is_usable() {
        let token = new_token();
        if let Err(e) = state
            .store
            .create_invitation(&token_hash(&token), &p.email, &p.role, INVITE_TTL_SECS)
            .await
        {
            let body = format!(
                "<p style=\"color:red\">Failed to create invitation: {}</p><p><a href=\"/admin/users\">Back</a></p>",
                html_escape(&e.to_string())
            );
            return (
                StatusCode::BAD_REQUEST,
                app_page("Invitation failed", &body),
            )
                .into_response();
        }
        let url = format!("{}/invite/{}", state.cfg.base_url, token);
        let mail = invitation_email(&p.email, &url, &p.role);
        if let Err(e) = state.email.send(&mail).await {
            // The token is already stored but undeliverable: tell the admin and
            // show the link once so the invite is not silently lost.
            let body = format!(
                "<p style=\"color:red\">Invitation stored but email delivery failed: {}</p><p>Send this link manually:</p><p><code>{}</code></p><p><a href=\"/admin/users\">Back</a></p>",
                html_escape(&e.to_string()),
                html_escape(&url)
            );
            return (
                StatusCode::BAD_GATEWAY,
                app_page("Invitation sent (manual)", &body),
            )
                .into_response();
        }
        let body = format!(
            "<p>Invitation email sent to <strong>{}</strong> with role <strong>{}</strong>.</p><p>The account is created when they set a password (link valid 24h).</p><p><a href=\"/admin/users\">Back to users</a></p>",
            html_escape(&p.email),
            html_escape(&p.role)
        );
        return admin_page(&state, &claims, "Invitation sent", body).await;
    }

    // No SMTP configured: legacy flow, temp password shown once to the admin.
    let temp_password = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    match state
        .store
        .create_user(&p.email, &temp_password, &p.role)
        .await
    {
        Ok(()) => {
            let body = format!(
                r#"<p>User <strong>{}</strong> created with role <strong>{}</strong>.</p>
<p>Temporary password (shown once): <code>{}</code></p>
<p style="color:#666">Configure the <code>[smtp]</code> section to send invitations by email instead.</p>
<p><a href="/admin/users">Back to users</a></p>"#,
                html_escape(&p.email),
                html_escape(&p.role),
                temp_password
            );
            admin_page(&state, &claims, "User invited", body).await
        }
        Err(e) => {
            let body = format!(
                "<p style=\"color:red\">Failed to create user: {}</p><p><a href=\"/admin/users\">Back</a></p>",
                html_escape(&e.to_string())
            );
            (StatusCode::BAD_REQUEST, app_page("Invalid link", &body)).into_response()
        }
    }
}

// ---------- invitation acceptance (Phase 5) ----------

const RESET_REQUEST_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><title>MoriNet — Reset password</title>
<link rel="stylesheet" href="/assets/style.css"></head>
<body>
  <h1>Reset your password</h1>
  <p>Enter your login and we'll email you a reset link.</p>
  <form method="post" action="/reset" novalidate>
    <label>Login <input type="text" name="email" required></label>
    <button type="submit">Send the link</button>
  </form>
  <p><a href="/login">Back to sign in</a></p>
</body>
</html>"#;

async fn reset_request_form() -> Html<&'static str> {
    Html(RESET_REQUEST_HTML)
}

#[derive(Debug, Deserialize)]
struct ResetRequestParams {
    email: String,
}

async fn reset_request_submit(
    State(state): State<SharedState>,
    Form(p): Form<ResetRequestParams>,
) -> Response {
    let token = new_token();
    // Silently no-op for an unknown login: never disclose whether an account
    // exists (create_reset_token returns Ok without storing anything).
    if let Err(e) = state
        .store
        .create_reset_token(&token_hash(&token), &p.email, RESET_TTL_SECS)
        .await
    {
        let body = format!(
            "<p style=\"color:red\">Reset request failed: {}</p>",
            html_escape(&e.to_string())
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            app_page("Something went wrong", &body),
        )
            .into_response();
    }
    let known = state
        .store
        .role_for(&p.email)
        .await
        .unwrap_or(None)
        .is_some();
    if known {
        let url = format!("{}/reset/{}", state.cfg.base_url, token);
        if let Err(e) = state.email.send(&reset_email(&p.email, &url)).await {
            eprintln!("warning: reset email to {} failed: {e}", p.email);
        }
    }
    // Identical answer either way — no account enumeration.
    let body = r#"<p>If that account exists, a reset link is on its way.</p><p>Check your inbox (and spam folder).</p><p><a href="/login">Back to sign in</a></p>"#;
    app_page("Reset your password", body)
}

async fn reset_form(State(state): State<SharedState>, Path(token): Path<String>) -> Response {
    if state
        .store
        .validate_reset_token(&token_hash(&token))
        .await
        .unwrap_or(None)
        .is_none()
    {
        return invalid_token_page().await;
    }
    let body = format!(
        r#"<h2>Choose a new password</h2>
<form method="post" action="/reset/{t}" novalidate>
  <label>New password <input type="password" name="password" required></label>
  <button type="submit">Save</button>
</form>"#,
        t = html_escape(&token)
    );
    app_page("Reset your password", &body)
}

#[derive(Debug, Deserialize)]
struct NewPasswordParams {
    password: String,
}

async fn reset_submit(
    State(state): State<SharedState>,
    Path(token): Path<String>,
    Form(p): Form<NewPasswordParams>,
) -> Response {
    if p.password.len() < 8 {
        let body = format!(
            r#"<p style="color:red">Password too short (8 characters minimum).</p>
<form method="post" action="/reset/{t}" novalidate>
  <label>New password <input type="password" name="password" required></label>
  <button type="submit">Save</button>
</form>"#,
            t = html_escape(&token)
        );
        return (
            StatusCode::BAD_REQUEST,
            app_page("Reset your password", &body),
        )
            .into_response();
    }
    match state
        .store
        .consume_reset_token(&token_hash(&token), &p.password)
        .await
    {
        Ok(Some(_)) => {
            let body = r#"<p>Password updated. <a href="/login">Sign in</a>.</p>"#;
            app_page("Password updated", body)
        }
        Ok(None) => invalid_token_page().await,
        Err(e) => {
            let body = format!(
                "<p style=\"color:red\">Reset failed: {}</p>",
                html_escape(&e.to_string())
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                app_page("Something went wrong", &body),
            )
                .into_response()
        }
    }
}

async fn invite_accept_form(
    State(state): State<SharedState>,
    Path(token): Path<String>,
) -> Response {
    match state.store.validate_invitation(&token_hash(&token)).await {
        Ok(Some((email, role))) => {
            let body = format!(
                r#"<h2>Accept your invitation</h2>
<p>Set a password to activate your account.</p>
<form method="post" action="/invite/{t}" novalidate>
  <label>Login <input type="text" name="email" value="{e}" readonly></label>
  <label>Password <input type="password" name="password" required></label>
  <p>Role: <strong>{r}</strong></p>
  <button type="submit">Create my account</button>
</form>"#,
                t = html_escape(&token),
                e = html_escape(&email),
                r = html_escape(&role)
            );
            app_page("Accept your invitation", &body)
        }
        Ok(None) => invalid_token_page().await,
        Err(e) => {
            let body = format!(
                "<p style=\"color:red\">Invitation check failed: {}</p>",
                html_escape(&e.to_string())
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                app_page("Something went wrong", &body),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
struct AcceptInviteParams {
    /// Accepted but deliberately IGNORED: the identity and role come from the
    /// stored invitation, never from the form — a tampered field cannot
    /// escalate the account. Parsed only so browsers that post it still work.
    #[serde(default)]
    #[allow(dead_code)]
    email: String,
    password: String,
}

async fn invite_accept_submit(
    State(state): State<SharedState>,
    Path(token): Path<String>,
    Form(p): Form<AcceptInviteParams>,
) -> Response {
    if p.password.len() < 8 {
        let body = r#"<p style="color:red">Password too short (8 characters minimum).</p>"#;
        return (
            StatusCode::BAD_REQUEST,
            app_page("Accept your invitation", body),
        )
            .into_response();
    }
    match state
        .store
        .consume_invitation(&token_hash(&token), &p.password)
        .await
    {
        Ok(Some(email)) => {
            // The role comes from the stored invitation, never from the form:
            // a tampered `email` field cannot escalate to admin.
            let body = format!(
                r#"<p>Welcome to MoriNet, <strong>{}</strong>.</p><p><a href="/login">Sign in</a>.</p>"#,
                html_escape(&email)
            );
            app_page("Welcome!", &body)
        }
        Ok(None) => invalid_token_page().await,
        Err(e) => {
            let body = format!(
                "<p style=\"color:red\">Could not accept invitation: {}</p>",
                html_escape(&e.to_string())
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                app_page("Something went wrong", &body),
            )
                .into_response()
        }
    }
}

async fn invalid_token_page() -> Response {
    let body = r#"<p style="color:red">This link is invalid, already used, or expired.</p><p><a href="/login">Back to sign in</a></p>"#;
    (StatusCode::BAD_REQUEST, app_page("Link expired", body)).into_response()
}

/// `GET /admin/browse?path=/…` → JSON listing of server directories (REQ-UX-002).
/// Confined to the configured data dir: the admin picks where a vault lives on
/// THIS host, so browsing `/etc` is refused (403), not merely hidden.
async fn admin_browse(State(state): State<SharedState>, Query(q): Query<BrowseQuery>) -> Response {
    let root = state.cfg.data_dir.clone();
    // Default to the root when the admin opens the picker with no path.
    let raw = q.path.unwrap_or_else(|| "/".to_string());

    match browse::browse(&root, &raw) {
        Ok(listing) => Json(json!({
            "current": listing.current,
            "parent": listing.parent,
            "dirs": listing.dirs.iter().map(|d| json!({
                "name": d.name,
                "path": d.path,
                // The vault form wants an ABSOLUTE server path; `path` above is
                // root-relative but starts with `/`, which would REPLACE the
                // base in `join` — strip it first.
                "abs": root.join(d.path.trim_start_matches('/')).display().to_string(),
                "is_vault": d.is_vault,
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(e) => {
            let status =
                StatusCode::from_u16(e.as_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            if e == browse::BrowseError::OutsideRoot {
                eprintln!("admin browse refused an out-of-root path: {raw}");
            }
            (
                status,
                Json(json!({ "error": match e {
                    browse::BrowseError::OutsideRoot => "outside the allowed root",
                    browse::BrowseError::NotADirectory => "no such directory",
                    browse::BrowseError::Unreadable => "cannot read this directory",
                }})),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
struct BrowseQuery {
    path: Option<String>,
}

// ---------- groups (Phase 8) ----------

/// One form action; the pages are simple server-rendered forms with no JS.
#[derive(Debug, Deserialize)]
struct GroupParams {
    #[serde(default)]
    name: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    group_id: Option<i64>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    action: String,
}

/// `POST /admin/groups/{id}/limit` — quota input (empty = unlimited).
#[derive(Debug, Deserialize)]
struct GroupLimitParams {
    #[serde(default)]
    limit: String,
}

/// `POST /account/name` — display-name input (REQ-NAV-002).
#[derive(Debug, Deserialize)]
struct NameParams {
    #[serde(default)]
    name: String,
}

/// `POST /vaults/create` — personal vault load input (REQ-VLT-005).
#[derive(Debug, Deserialize)]
struct LoadVaultParams {
    #[serde(default)]
    name: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    token: String,
}

/// `POST /admin/users/role` — role-switch input (REQ-GRP-007).
#[derive(Debug, Deserialize)]
struct UserRoleParams {
    #[serde(default)]
    email: String,
    #[serde(default)]
    role: String,
}

async fn admin_groups(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
) -> Response {
    let groups = state.store.list_groups().await.unwrap_or_default();
    let users = state.store.list_users().await.unwrap_or_default();

    let mut blocks = String::new();
    for (gid, name, count, limit) in &groups {
        let members = state.store.group_members(*gid).await.unwrap_or_default();
        let mut mlist = String::new();
        for m in &members {
            mlist.push_str(&format!(
                r#"<li>{} <form method="post" action="/admin/groups/{gid}/members" style="display:inline">
<input type="hidden" name="email" value="{me}"><input type="hidden" name="action" value="remove">
<button type="submit">remove</button></form></li>
"#,
                html_escape(m),
                me = html_escape(m)
            ));
        }
        // Every user gets a row so adding is a single click, no free-text.
        let mut picker = String::new();
        for u in &users {
            if members.iter().any(|m| m == &u.email) {
                continue;
            }
            picker.push_str(&format!(
                r#"<option value="{}">{}</option>"#,
                html_escape(&u.email),
                html_escape(&u.email)
            ));
        }
        blocks.push_str(&format!(
            r#"<h3>{name} <small>({count} member(s), quota: {quota})</small></h3>
<form method="post" action="/admin/groups/{gid}/rename" style="display:inline">
  <input type="text" name="name" value="{name}" aria-label="group name">
  <button type="submit">Rename</button>
</form>
<form method="post" action="/admin/groups/{gid}/delete" style="display:inline;margin-left:8px">
  <button type="submit">Delete group</button>
</form>
<form method="post" action="/admin/groups/{gid}/limit" style="display:inline;margin-left:8px">
  <input type="number" name="limit" min="0" value="{limit_val}" style="width:5em" aria-label="personal vault limit">
  <button type="submit">Set quota</button>
</form>
<p>Members:</p>
<ul style="list-style:none;padding-left:0">{mlist}</ul>
<form method="post" action="/admin/groups/{gid}/members">
  <select name="email"><option value="">— add a user —</option>{picker}</select>
  <input type="hidden" name="action" value="add">
  <button type="submit">Add to group</button>
</form>
<hr>
"#,
            name = html_escape(name),
            count = count,
            quota = match limit {
                Some(n) => format!("{n} personal vault(s)"),
                None => "unlimited".to_string(),
            },
            limit_val = limit.map(|n| n.to_string()).unwrap_or_default(),
            mlist = mlist,
            picker = picker,
        ));
    }

    let body = format!(
        r#"<p>Groups decide who sees which global vault. A group can hold
<b>read</b> or <b>write</b> on each vault, assigned per vault.</p>
{blocks}
<h3>Create a group</h3>
<form method="post" action="/admin/groups/create" novalidate>
  <label>Name <input type="text" name="name" required></label>
  <button type="submit">Create</button>
</form>"#
    );
    admin_page(&state, &claims, "Groups", body).await
}

async fn admin_create_group(
    State(state): State<SharedState>,
    Form(p): Form<GroupParams>,
) -> Response {
    let name = p.name.trim();
    if name.is_empty() {
        let body = "<p>Group name required.</p>";
        return (StatusCode::BAD_REQUEST, Html(body.to_string())).into_response();
    }
    match state.store.create_group(name).await {
        Ok(_) => Redirect::to("/admin/groups").into_response(),
        Err(e) => {
            let body = format!(
                r#"<p style="color:red">Could not create the group: {}</p>
<p><em>A group with that name may already exist.</em></p>
<p><a href="/admin/groups">Back</a></p>"#,
                html_escape(&e.to_string())
            );
            (StatusCode::BAD_REQUEST, Html(body)).into_response()
        }
    }
}

async fn admin_delete_group(State(state): State<SharedState>, Path(id): Path<i64>) -> Response {
    // Members and vault assignments cascade (migration FKs).
    let _ = state.store.delete_group(id).await;
    Redirect::to("/admin/groups").into_response()
}

/// The server-side directory picker (Phase 7 / REQ-UX-001): a native
/// `<dialog>` that lists the allowed root via /admin/browse, descends into
/// dirs and fills the vault form on selection. No framework, no build step.
const PICKER_JS: &str = r#"(function () {
  function slugify(s) {
    return s.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "");
  }
  function loadPicker(path) {
    fetch("/admin/browse?path=" + encodeURIComponent(path))
      .then(function (r) { return r.json(); })
      .then(function (d) {
        if (d.error) { alert(d.error); return; }
        document.getElementById("picker-path").textContent = d.current;
        var ul = document.getElementById("picker-list");
        ul.innerHTML = "";
        (d.dirs || []).forEach(function (dir) {
          var li = document.createElement("li");
          var desc = document.createElement("button");
          desc.type = "button";
          desc.textContent = dir.name + " \u25B8";
          desc.className = "picker-descend";
          desc.addEventListener("click", function () { loadPicker(dir.path); });
          var sel = document.createElement("button");
          sel.type = "button";
          sel.textContent = "Select";
          sel.className = "picker-select";
          sel.addEventListener("click", function () {
            // Scope to the vault form: a bare [name="name"] would hit the
            // account menu's rename input in the shared header (pitfall).
            var form = document.querySelector('form[action="/admin/vaults/create"]');
            document.getElementById("lo-path").value = dir.abs || dir.path;
            var slug = form.querySelector('[name="slug"]');
            var name = form.querySelector('[name="name"]');
            if (slug && !slug.value) slug.value = slugify(dir.name);
            if (name && !name.value) name.value = dir.name;
            document.getElementById("dir-picker").close();
          });
          li.appendChild(desc);
          li.appendChild(sel);
          if (dir.is_vault) {
            var tag = document.createElement("small");
            tag.textContent = " (already a vault)";
            li.appendChild(tag);
          }
          ul.appendChild(li);
        });
        var up = document.getElementById("picker-up");
        up.style.display = d.parent === null || d.parent === undefined ? "none" : "";
        up.onclick = function () { loadPicker(d.parent); };
      });
  }
  window.openPicker = function () {
    loadPicker("/");
    document.getElementById("dir-picker").showModal();
  };
})();"#;

/// Menu ergonomics: one open menu at a time, Escape/outside-click closes
/// (native `<details>` does none of that on its own).
const MENU_JS: &str = r#"<script>
// menu-ergonomics: one open menu at a time; Escape or an outside click closes it.
(function () {
  var menus = function () { return Array.prototype.slice.call(document.querySelectorAll("details.menu")); };
  document.addEventListener("click", function (e) {
    menus().forEach(function (d) {
      if (d.open && !d.contains(e.target)) d.removeAttribute("open");
    });
  });
  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape") menus().forEach(function (d) { d.removeAttribute("open"); });
  });
})();
</script>"#;

/// Inline script on the index: the "Name" field defaults to the repository
/// directory name, live as the URL is typed or pasted. A name typed by hand is
/// never overwritten (UX feedback, 2026-10-21).
const AUTOFILL_NAME_JS: &str = r#"<script>
// morinet-autofill-name: default the vault name to the repository directory.
(function () {
  var url = document.querySelector('input[name="url"]');
  var name = document.querySelector('input[name="name"]');
  if (!url || !name) return;
  var touched = false;
  name.addEventListener("input", function () { touched = true; });
  function repoOf(u) {
    var t = (u || "").trim().replace(/\/+$/, "");
    if (!t || t.indexOf("://") === -1) return "";
    var last = t.split("/").pop();
    return last.replace(/\.git$/, "");
  }
  function sync() {
    if (touched) return;
    var r = repoOf(url.value);
    if (r) name.value = r;
  }
  url.addEventListener("input", sync);
  url.addEventListener("paste", function () { setTimeout(sync, 0); });
  sync();
})();
</script>"#;

/// Phase 15 (D-03/D-07/D-08, CONF-04): "Load local" two-phase fetch upload —
/// folds the Phase 14 picked-count script into the new flow. Clicking the
/// button opens the folder picker directly (name derived from the picked
/// folder — no name input, D-08); phase 1 POSTs the picked FileList, a 409
/// renders the rich conflict list with per-file wiki-changes links (D-07)
/// plus an "Upload anyway" button that re-sends the SAME in-memory FileList
/// with `force=1` — the user never re-picks the folder (D-03). Every dynamic
/// value (paths, actors) is rendered via `textContent`, never innerHTML —
/// XSS-safe against attacker-controlled vault content. Raw-string const:
/// brace-bearing JS never goes inside a `format!` (pitfall #25).
const LOCAL_UPLOAD_JS: &str = r#"<script>
// morinet-load-local: folder picker + two-phase upload with conflict list.
(function () {
  function el(tag, cls, text) {
    var node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text !== undefined) node.textContent = text; // XSS: textContent only
    return node;
  }
  function init() {
    var btn = document.getElementById("load-local-btn");
    var input = document.getElementById("local-files");
    var count = document.getElementById("up-count");
    var status = document.getElementById("upload-status");
    if (!btn || !input || !status) return;
    var picked = null; // FileList kept in memory between the two phases (D-03)

    function clearStatus() {
      while (status.firstChild) status.removeChild(status.firstChild);
    }
    function message(msg) {
      clearStatus();
      status.appendChild(el("p", "empty", msg));
    }
    function formName() {
      var rel = picked[0].webkitRelativePath || "";
      return rel ? rel.split("/")[0] : "";
    }
    function buildForm(force) {
      var fd = new FormData();
      fd.append("name", formName());
      if (force) fd.append("force", "1");
      for (var i = 0; i < picked.length; i++) {
        // webkitRelativePath as filename: the server's top-dir strip (14 D-03)
        // sees the same layout a native form upload sends.
        fd.append("files", picked[i], picked[i].webkitRelativePath || picked[i].name);
      }
      return fd;
    }
    function renderConflict(data) {
      clearStatus();
      var conflicts = data.conflicts || [];
      var slug = data.vault || "";
      status.appendChild(
        el("h3", null, conflicts.length + " files changed on the server")
      );
      var table = el("table");
      for (var i = 0; i < conflicts.length; i++) {
        var c = conflicts[i];
        var tr = el("tr");
        var tdPath = el("td");
        var link = el("a", null, c.path);
        link.href = "/vault/" + slug + "/stats"; // D-07 wiki-changes section
        tdPath.appendChild(link);
        tr.appendChild(tdPath);
        var lines = [];
        var chs = c.changes || [];
        for (var j = 0; j < chs.length; j++) {
          lines.push((chs[j].actor || "unknown") + " " + chs[j].kind + " " + chs[j].ts);
        }
        tr.appendChild(el("td", null, lines.join("; ")));
        table.appendChild(tr);
      }
      status.appendChild(table);
      var again = el("button", null, "Upload anyway");
      again.type = "button";
      again.addEventListener("click", function () { submit(true); });
      status.appendChild(again);
    }
    function submit(force) {
      if (!picked) return;
      message(force ? "Uploading (forced)..." : "Uploading...");
      fetch("/vaults/upload", { method: "POST", body: buildForm(force) })
        .then(function (res) {
          if (res.status === 409) {
            return res.json().then(function (d) { renderConflict(d); });
          }
          if (!res.ok) {
            return res.text().then(function (t) {
              message("Upload failed: " + t.slice(0, 200));
            });
          }
          window.location = res.url; // 303 target: /vault/{slug}/
        })
        .catch(function () { message("Upload failed: network error"); });
    }
    btn.addEventListener("click", function () {
      if (window.MORINET_LOCKED_MSG) {
        alert(window.MORINET_LOCKED_MSG); // locked popup (T-12-01: UX only)
        return;
      }
      input.click(); // D-08: open the folder picker directly
    });
    input.addEventListener("change", function () {
      var files = input.files;
      if (!files || files.length === 0) return;
      picked = files; // "Upload anyway" reuses this — no re-picking (D-03)
      var name = formName();
      if (count) {
        count.textContent =
          files.length + " files selected" + (name ? " (" + name + ")" : "");
      }
      submit(false);
    });
  }
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
</script>"#;

/// Phase 12 (D-04/D-05): rendered ONLY for a locked account — intercepts the
/// Load-vault submit and the Delete confirm with the required popup. UX only;
/// the server-side `is_locked` gates are the security boundary (T-12-01).
/// Raw-string const: brace-bearing JS never goes inside a `format!` (pitfall #25).
const LOCKED_ACCOUNT_JS: &str = r#"<script>
// morinet-locked-account: demo guard popup (UX only; the server refuses too).
(function () {
  var MSG = "demo account can't add or suppress vaults";
  function block(form) {
    // Strip the inline confirm FIRST: removeAttribute("onsubmit") unregisters
    // the handler slot, so assigning the property before stripping would be
    // wiped (checker fix W-4, order corrected — see 12-01-SUMMARY).
    form.removeAttribute("onsubmit");
    form.onsubmit = function (e) {
      e.preventDefault();
      alert(MSG);
      return false;
    };
  }
  function init() {
    // Phase 15 (D-08): the upload form is gone — the "Load local" button
    // checks this flag before opening the folder picker (same popup).
    window.MORINET_LOCKED_MSG = MSG;
    var load = document.querySelector('form[action="/vaults/create"]');
    if (load) block(load);
    var up = document.querySelector('form[action="/vaults/upload"]');
    if (up) block(up);
    var dels = document.querySelectorAll('form[action$="/delete"]');
    for (var i = 0; i < dels.length; i++) block(dels[i]);
  }
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
</script>"#;

/// The `origin` URL of a local git clone (used to recover a vault's upstream
/// when it was loaded before the source URL was recorded).
fn git_remote_url(clone_dir: &std::path::Path) -> Option<String> {
    let repo = git2::Repository::open(clone_dir).ok()?;
    let remote = repo.find_remote("origin").ok()?;
    let url = remote.url()?.to_string();
    // Normalize file:// URLs to a plain path-like URL the clone can re-use.
    Some(url)
}

/// The repository/directory name from a GitHub-style URL: the last path
/// segment, without a `.git` suffix (UX: the vault name defaults to it).
fn repo_name_from_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() || !trimmed.contains("://") {
        return String::new();
    }
    let last = trimmed.rsplit('/').next().unwrap_or("");
    last.strip_suffix(".git").unwrap_or(last).to_string()
}

/// `POST /vaults/{slug}/delete` — the owner removes their personal vault.
/// Owner-only (the store enforces it); the quota slot is freed at once.
async fn delete_my_vault(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Path(slug): Path<String>,
) -> Response {
    if is_locked(&state, &claims.email).await {
        return error_page("demo account can't add or suppress vaults");
    }
    match state
        .store
        .delete_personal_vault(&claims.email, &slug)
        .await
    {
        Ok(true) => {
            // Phase 14 (D-05): remove the uploaded source tree (repos/ dirs
            // are intentionally not removed here — unchanged behavior).
            // Defensive MEDIUM-1 guard: an owned row already implies a DB
            // slug, but never hand an unvalidated slug to remove_dir_all.
            if slug_is_upload_safe(&slug) {
                let _ =
                    tokio::fs::remove_dir_all(state.cfg.data_dir.join("uploads").join(&slug)).await;
            }
            Redirect::to("/").into_response()
        }
        Ok(false) => StatusCode::FORBIDDEN.into_response(),
        Err(e) => error_page(&format!("could not delete the vault: {e}")),
    }
}

/// `POST /vaults/{slug}/refresh` — re-pull the vault's upstream and rebuild so
/// pages added after the load appear without reloading (REQ-VLT-005).
/// Owner gate for the Edit page (LOCKED decision: owner-only, admins keep
/// their global power). A `personal` row in `accessible_vaults` is only ever
/// returned to the vault's owner (plan 01), so "has a personal row for this
/// slug" is exactly "is the owner" — no new store query needed.
async fn can_edit_vault(state: &SharedState, email: &str, slug: &str) -> bool {
    let role = state.store.role_for(email).await.ok().flatten();
    if role.as_deref() == Some("admin") {
        return true;
    }
    state
        .store
        .accessible_vaults(email)
        .await
        .unwrap_or_default()
        .iter()
        .any(|a| a.personal && a.vault.slug == slug)
}

/// Phase 12 (D-01/D-02): is `email` a locked (demo) account? Case-insensitive
/// against `cfg.locked_accounts`; admins are NEVER locked. Async because the
/// admin exemption needs `store.role_for` (checker fix W-3).
async fn is_locked(state: &SharedState, email: &str) -> bool {
    if state.cfg.locked_accounts.is_empty() {
        return false;
    }
    let role = state.store.role_for(email).await.ok().flatten();
    if role.as_deref() == Some("admin") {
        return false;
    }
    state
        .cfg
        .locked_accounts
        .iter()
        .any(|locked| locked.eq_ignore_ascii_case(email))
}

/// Phase 22 (D-03): normalize the Edit form's auto-refresh (value, unit)
/// pair into seconds — the scheduler's single source of truth. Empty or 0
/// value = disabled (`Ok(None)`); everything else is validated
/// REJECT-NEVER-COERCE (THEMES precedent in `vault_edit_submit`): a
/// non-numeric or negative value, an unknown unit, or an i64 overflow
/// returns `Err` with an owner-facing message and nothing is persisted.
fn normalize_auto_refresh(value: &str, unit: &str) -> Result<Option<i64>, String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None); // empty = disabled (D-03)
    }
    let n: i64 = value
        .parse()
        .map_err(|_| "auto-refresh value must be a whole number".to_string())?;
    if n == 0 {
        return Ok(None); // 0 = disabled (D-03)
    }
    if n < 0 {
        return Err("auto-refresh value must not be negative".to_string());
    }
    let mult: i64 = match unit.trim() {
        "minutes" => 60,
        "hours" => 3600,
        "days" => 86400,
        "weeks" => 604800,
        _ => return Err("unknown auto-refresh unit".to_string()),
    };
    n.checked_mul(mult)
        .map(Some)
        .ok_or_else(|| "auto-refresh value too large".to_string())
}

/// Phase 22 (D-03): de-normalize stored seconds into (value, unit) for the
/// Edit-form prefill — the LARGEST unit that divides evenly (weeks → days →
/// hours → minutes), else minutes. The minutes fallback covers hand-edited
/// values that are not multiples of 60 with ≤ 1 step of drift (90 s renders
/// as "1 minute"); the stored value is only rewritten when the owner submits.
fn denormalize_auto_refresh(secs: i64) -> (String, String) {
    for (mult, unit) in [
        (604800i64, "weeks"),
        (86400, "days"),
        (3600, "hours"),
        (60, "minutes"),
    ] {
        if secs >= mult && secs % mult == 0 {
            return ((secs / mult).to_string(), unit.to_string());
        }
    }
    ((secs / 60).max(1).to_string(), "minutes".to_string())
}

/// `POST /vault/{slug}/edit` fields. `allow_reshare` follows HTML checkbox
/// semantics: present (any value) = on, absent = off.
#[derive(Debug, Deserialize)]
struct EditForm {
    name: String,
    #[serde(default)]
    url: String,
    allow_reshare: Option<String>,
    /// Checkbox semantics: field present = on, absent = off (like
    /// `allow_reshare`). REQ-VOPT-001.
    #[serde(default)]
    keep_page_numbers: Option<String>,
    /// mdBook theme name, `""` = auto (REQ-VOPT-002). Validated against the
    /// server-side whitelist in `vault_edit_submit` — reject, never coerce.
    #[serde(default)]
    theme: String,
    /// Phase 22 (D-03): auto-refresh schedule — number input + unit select
    /// (minutes/hours/days/weeks). Rendered only for source-backed vaults;
    /// for a source-less vault the controls are absent, both fields deserialize
    /// to `""`, and `normalize_auto_refresh` returns `Ok(None)` = disabled —
    /// a harmless no-op for this setting. Validated reject-never-coerce, like
    /// `theme`.
    #[serde(default)]
    auto_refresh_value: String,
    #[serde(default)]
    auto_refresh_unit: String,
}

/// `GET /vault/{slug}/edit` — owner-only settings form (REQ-VLT-009).
async fn vault_edit_page(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Path(slug): Path<String>,
) -> Response {
    if !can_edit_vault(&state, &claims.email, &slug).await {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    let accessible = state
        .store
        .accessible_vaults(&claims.email)
        .await
        .unwrap_or_default();
    let Some(a) = accessible.iter().find(|a| a.vault.slug == slug) else {
        return error_page("vault not found");
    };
    let source = state
        .store
        .vault_source(&slug)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let reshare = state.store.allow_reshare(&slug).await.unwrap_or(false);
    let keep = state.store.keep_page_numbers(&slug).await.unwrap_or(false);
    let theme = state.store.theme(&slug).await.unwrap_or_default();
    // D-11: the theme select renders only for converted (llm-wiki pipeline)
    // vaults — converted ⇔ book_path contains the `.morinet-build` path
    // component (precedent: `source_dir_of` in webdav.rs). A native vault's
    // owner edits book.toml directly. The page-numbers checkbox shows for
    // every personal vault.
    let converted = std::path::Path::new(&a.vault.book_path)
        .components()
        .any(|c| c.as_os_str() == ".morinet-build");
    let theme_field = if converted {
        let sel = |v: &str| if theme == v { " selected" } else { "" };
        format!(
            r#"<div class="field field-wide" style="flex-basis:100%"><label for="ev-theme">Theme</label><select id="ev-theme" name="theme"><option value=""{t_auto}>auto</option><option value="light"{t_light}>light</option><option value="navy"{t_navy}>navy</option><option value="rust"{t_rust}>rust</option><option value="coal"{t_coal}>coal</option><option value="ayu"{t_ayu}>ayu</option></select></div>"#,
            t_auto = sel(""),
            t_light = sel("light"),
            t_navy = sel("navy"),
            t_rust = sel("rust"),
            t_coal = sel("coal"),
            t_ayu = sel("ayu"),
        )
    } else {
        String::new()
    };
    // Phase 22 (D-03/D-02): auto-refresh controls — gated to source-backed
    // vaults (the scheduler skips source-less vaults, 22-02 D-03, so the
    // schedule would be meaningless there). Store reads are best-effort:
    // a hiccup degrades to "never", never breaks the form.
    let ar_field = if source.is_empty() {
        String::new()
    } else {
        let ar_secs = state.store.auto_refresh_secs(&slug).await.ok().flatten();
        let ar_last = state.store.last_auto_refresh(&slug).await.ok().flatten();
        let ar_err = state
            .store
            .last_auto_refresh_error(&slug)
            .await
            .ok()
            .flatten();
        // D-03: NULL/0 (or a negative, hand-edited value) = disabled →
        // empty value box, minutes as the default unit.
        let (ar_val, ar_unit) = match ar_secs {
            Some(s) if s > 0 => denormalize_auto_refresh(s),
            _ => (String::new(), "minutes".to_string()),
        };
        let sel = |u: &str| if ar_unit == u { " selected" } else { "" };
        // D-02: owner-visible status line — every interpolated value
        // escaped (T-22-12). The stored value itself is never rewritten
        // until the owner submits.
        let status = match ar_last {
            Some(ts) => format!("Last auto-refresh: {}", html_escape(&ts)),
            None => "Last auto-refresh: never".to_string(),
        };
        let status = match ar_err {
            Some(msg) => format!("{status} — last error: {}", html_escape(&msg)),
            None => status,
        };
        format!(
            r#"<div class="field field-wide"><label for="ev-ar-value">Auto-refresh <small>(empty or 0 = off)</small></label><input id="ev-ar-value" type="number" name="auto_refresh_value" min="0" step="1" value="{v}"><select id="ev-ar-unit" name="auto_refresh_unit"><option value="minutes"{m}>minutes</option><option value="hours"{h}>hours</option><option value="days"{d}>days</option><option value="weeks"{w}>weeks</option></select><p><small>{status}</small></p></div>"#,
            v = html_escape(&ar_val),
            m = sel("minutes"),
            h = sel("hours"),
            d = sel("days"),
            w = sel("weeks"),
            status = status,
        )
    };
    let body = format!(
        r#"<section class="panel">
<h2>Edit vault</h2>
<form method="post" action="/vault/{s}/edit" class="stacked">
  <div class="field"><label for="ev-name">Name</label><input id="ev-name" type="text" name="name" value="{n}" required></div>
  <div class="field field-wide"><label for="ev-url">Source URL <small>(next Refresh pulls this repo)</small></label><input id="ev-url" type="url" name="url" value="{u}" placeholder="https://github.com/owner/repo"></div>
  <div class="field"><label><input id="ev-reshare" type="checkbox" name="allow_reshare"{c}> Allow sharees to re-share this vault</label></div>
  <div class="field"><label><input id="ev-keep" type="checkbox" name="keep_page_numbers"{k}> Keep chapter page numbers</label></div>{tf}{ar}
  <button type="submit">Save</button>
</form>
</section>
"#,
        s = html_escape(&slug),
        n = html_escape(&a.vault.name),
        u = html_escape(&source),
        c = if reshare { " checked" } else { "" },
        k = if keep { " checked" } else { "" },
        tf = theme_field,
        ar = ar_field,
    );
    nav_page(&state, &claims, "Edit vault", &body).await
}

/// `POST /vault/{slug}/edit` — persist rename / re-source / re-share toggle,
/// then return to the index (303 so a refresh does not resubmit).
async fn vault_edit_submit(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Path(slug): Path<String>,
    Form(p): Form<EditForm>,
) -> Response {
    if !can_edit_vault(&state, &claims.email, &slug).await {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    if is_locked(&state, &claims.email).await {
        return error_page("demo account can't add or suppress vaults");
    }
    // D-07: server-side theme whitelist — an unknown value rejects the whole
    // POST (400), it is never coerced to a default. `""` = mdBook auto.
    const THEMES: [&str; 6] = ["", "light", "navy", "rust", "coal", "ayu"];
    if !THEMES.contains(&p.theme.as_str()) {
        return error_page(&format!("unknown theme \"{}\"", p.theme));
    }
    // Phase 22 (D-03): auto-refresh value × unit → seconds, validated
    // REJECT-NEVER-COERCE like the theme whitelist above. Runs BEFORE any
    // setter, so an Err persists nothing — the stored schedule survives.
    let ar_secs = match normalize_auto_refresh(&p.auto_refresh_value, &p.auto_refresh_unit) {
        Ok(secs) => secs,
        Err(msg) => return error_page(&msg),
    };
    let name = p.name.trim();
    if name.is_empty() {
        return error_page("the name is required");
    }
    if let Err(e) = state.store.rename_vault(&slug, name).await {
        return error_page(&format!("could not rename the vault: {e}"));
    }
    // An empty URL field means "keep the current source" — never wipe it.
    let url = p.url.trim();
    if !url.is_empty() {
        if let Err(e) = state.store.set_vault_source(&slug, url).await {
            return error_page(&format!("could not set the source URL: {e}"));
        }
    }
    if let Err(e) = state
        .store
        .set_allow_reshare(&slug, p.allow_reshare.is_some())
        .await
    {
        return error_page(&format!("could not update the re-share setting: {e}"));
    }
    if let Err(e) = state
        .store
        .set_keep_page_numbers(&slug, p.keep_page_numbers.is_some())
        .await
    {
        return error_page(&format!("could not update the page-numbers setting: {e}"));
    }
    if let Err(e) = state.store.set_theme(&slug, &p.theme).await {
        return error_page(&format!("could not update the theme: {e}"));
    }
    // Phase 22 (D-03): persist the schedule — Some(secs) enables, None
    // disables (NULL). A source-less vault never renders the controls, so
    // its submit carries the serde-default "" fields → Ok(None) → NULL:
    // a harmless no-op for this setting.
    if let Err(e) = state.store.set_auto_refresh_secs(&slug, ar_secs).await {
        return error_page(&format!("could not update the auto-refresh setting: {e}"));
    }
    Redirect::to("/").into_response()
}

/// `POST /vault/{slug}/share` fields: sharee address + role.
#[derive(Debug, Deserialize)]
struct ShareAddForm {
    #[serde(default)]
    email: String,
    #[serde(default)]
    role: String,
}

/// `POST /vault/{slug}/share/revoke` fields.
#[derive(Debug, Deserialize)]
struct ShareEmailForm {
    #[serde(default)]
    email: String,
}

/// `GET /vault/{slug}/share` — share table + add form (REQ-VLT-010). Gated by
/// `can_share`: owner, admin, or a sharee of a re-shareable vault.
async fn vault_share_page(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Path(slug): Path<String>,
) -> Response {
    if !state
        .store
        .can_share(&claims.email, &slug)
        .await
        .unwrap_or(false)
    {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    let shares = state.store.list_shares(&slug).await.unwrap_or_default();
    let mut rows = String::new();
    for (email, role, hidden, created) in &shares {
        // Unknown addresses get a pending hint: the sharer typed the address
        // themselves, so this is not cross-user enumeration (T-10.1-08).
        let pending = match state.store.user_exists(email).await {
            Ok(false) => " <small class=\"muted\">pending — not registered yet</small>",
            _ => "",
        };
        let hidden_mark = if *hidden {
            " <small class=\"muted\">hidden from your view</small>"
        } else {
            ""
        };
        rows.push_str(&format!(
            r#"<tr><td>{e}{p}{h}</td><td>{r}</td><td>{c}</td><td><form method="post" action="/vault/{s}/share/revoke"><input type="hidden" name="email" value="{e}"><button type="submit" class="btn-quiet">Revoke</button></form></td></tr>"#,
            e = html_escape(email),
            p = pending,
            h = hidden_mark,
            r = html_escape(role),
            c = html_escape(created),
            s = html_escape(&slug),
        ));
    }
    let table = if rows.is_empty() {
        r#"<p class="empty">Not shared with anyone yet.</p>"#.to_string()
    } else {
        format!(
            r#"<table><thead><tr><th>Sharee</th><th>Role</th><th>Since</th><th></th></tr></thead><tbody>{rows}</tbody></table>"#
        )
    };
    let name = state
        .store
        .vault_name(&slug)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| slug.clone());
    let body = format!(
        r#"<section class="panel">
<h2>Share "{n}"</h2>
{table}
<form method="post" action="/vault/{s}/share" class="stacked">
  <div class="field"><label for="sh-email">Email</label><input id="sh-email" type="email" name="email" required></div>
  <div class="field"><label for="sh-role">Role</label><select id="sh-role" name="role"><option value="reader">reader</option><option value="writer">writer</option></select></div>
  <button type="submit">Share</button>
</form>
</section>
"#,
        n = html_escape(&name),
        s = html_escape(&slug),
    );
    nav_page(&state, &claims, "Share vault", &body).await
}

/// `POST /vault/{slug}/share` — upsert a share (email may be unregistered;
/// the page shows it as pending until the account exists).
async fn vault_share_add(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Path(slug): Path<String>,
    Form(p): Form<ShareAddForm>,
) -> Response {
    if !state
        .store
        .can_share(&claims.email, &slug)
        .await
        .unwrap_or(false)
    {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    if is_locked(&state, &claims.email).await {
        return error_page("demo account can't add or suppress vaults");
    }
    let email = p.email.trim();
    if email.is_empty() {
        return error_page("the email is required");
    }
    let role = if p.role == "writer" {
        "writer"
    } else {
        "reader"
    };
    if let Err(e) = state.store.share_vault(&slug, email, role).await {
        return error_page(&format!("could not share the vault: {e}"));
    }
    // Safe: share_vault succeeded, so `slug` is a registered vault slug.
    Redirect::to(&format!("/vault/{slug}/share")).into_response()
}

/// `POST /vault/{slug}/share/revoke` — delete a share row outright.
async fn vault_share_revoke(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Path(slug): Path<String>,
    Form(p): Form<ShareEmailForm>,
) -> Response {
    if !state
        .store
        .can_share(&claims.email, &slug)
        .await
        .unwrap_or(false)
    {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    if is_locked(&state, &claims.email).await {
        return error_page("demo account can't add or suppress vaults");
    }
    let email = p.email.trim();
    if email.is_empty() {
        return error_page("the email is required");
    }
    if let Err(e) = state.store.revoke_share(&slug, email).await {
        return error_page(&format!("could not revoke the share: {e}"));
    }
    Redirect::to(&format!("/vault/{slug}/share")).into_response()
}

/// `POST /vault/{slug}/share/hide` — "remove from my view": sets the hidden
/// flag on the CALLER's own direct share only. Any direct sharee may do it;
/// the owner's share list is untouched.
async fn vault_share_hide(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Path(slug): Path<String>,
) -> Response {
    let is_direct_sharee = state
        .store
        .accessible_vaults(&claims.email)
        .await
        .unwrap_or_default()
        .iter()
        .any(|a| a.vault.slug == slug && a.direct_share);
    if !is_direct_sharee {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    if let Err(e) = state.store.hide_share(&slug, &claims.email).await {
        return error_page(&format!("could not hide the vault: {e}"));
    }
    Redirect::to("/").into_response()
}

/// Recursive byte sum over a directory. Unreadable entries are skipped and a
/// missing dir yields 0 — the stats panel degrades to "—", never a 500.
fn dir_size_bytes(dir: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            total += dir_size_bytes(&p);
        } else if let Ok(m) = std::fs::metadata(&p) {
            total += m.len();
        }
    }
    total
}

/// Human-readable size: plain bytes below 1 KiB, then KB/MB/GB with one decimal.
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = bytes as f64;
    let mut i = 0usize;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// Fire-and-forget web hit (REQ-VLT-012): the store error is dropped inside
/// the spawned task, so a logging failure can never change the response.
fn log_web_access(state: &AppState, email: &str, slug: &str, path: &str) {
    let store = state.store.clone();
    let email = email.to_string();
    let slug = slug.to_string();
    let path = path.to_string();
    tokio::spawn(async move {
        let _ = store.log_access(&email, &slug, "web", &path).await;
    });
}

/// D-06: strict whitelist for the `?days=` chip — anything else falls back to
/// 90 (the retention ceiling), so the value reaching SQL is always one of
/// three bound integers, never attacker text (T-19-12).
fn stats_days(raw: Option<&str>) -> i64 {
    match raw {
        Some("7") => 7,
        Some("30") => 30,
        Some("90") => 90,
        _ => 90,
    }
}

/// D-04: top words from raw search queries — lowercased whitespace-split
/// tokens with `chars().count() >= 3`, no stopword list and no punctuation
/// stripping (locked wording). Sorted by (count DESC, word ASC), capped at
/// `top`.
fn top_words(queries: &[String], top: usize) -> Vec<(String, usize)> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for q in queries {
        for tok in q.to_lowercase().split_whitespace() {
            if tok.chars().count() >= 3 {
                *counts.entry(tok.to_string()).or_insert(0) += 1;
            }
        }
    }
    let mut entries: Vec<(String, usize)> = counts.into_iter().collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    entries.truncate(top);
    entries
}

#[derive(serde::Deserialize)]
struct StatsQuery {
    days: Option<String>,
}

/// `GET /vault/{slug}/stats` (REQ-VLT-011). Owner/admin: full panel. Any
/// other viewer WITH access (direct share hidden=0 or group grant — proven by
/// their `accessible_vaults` row): ONLY their own hit count. No access: 403.
async fn vault_stats(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Path(slug): Path<String>,
    Query(q): Query<StatsQuery>,
) -> Response {
    // D-06: one window for EVERY section on the page (chips below).
    let days = stats_days(q.days.as_deref());
    // D-06: fixed 7/30/90-day chips — plain menu-btn links, zero new CSS
    // (D-03); the active chip is marked for assistive tech.
    let chips = format!(
        r#"<p><a class="menu-btn" href="/vault/{slug}/stats?days=7"{a7}>7 days</a> <a class="menu-btn" href="/vault/{slug}/stats?days=30"{a30}>30 days</a> <a class="menu-btn" href="/vault/{slug}/stats?days=90"{a90}>90 days</a></p>"#,
        slug = html_escape(&slug),
        a7 = if days == 7 {
            r#" aria-current="true""#
        } else {
            ""
        },
        a30 = if days == 30 {
            r#" aria-current="true""#
        } else {
            ""
        },
        a90 = if days == 90 {
            r#" aria-current="true""#
        } else {
            ""
        },
    );
    let is_admin = state
        .store
        .role_for(&claims.email)
        .await
        .ok()
        .flatten()
        .as_deref()
        == Some("admin");
    let accessible = state
        .store
        .accessible_vaults(&claims.email)
        .await
        .unwrap_or_default();
    let Some(entry) = accessible.iter().find(|a| a.vault.slug == slug) else {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    };
    if !(entry.personal || is_admin) {
        // Sharee branch: a single line, nothing from the owner panel (T-10.1-07).
        let n = state
            .store
            .stats_own_count(&slug, &claims.email, days)
            .await
            .unwrap_or(0);
        let body = format!(
            r#"<section class="panel">
<h2>Statistics</h2>
{chips}
<p>You have accessed this vault {n} time(s).</p>
</section>
"#
        );
        return nav_page(&state, &claims, "Statistics", &body).await;
    }
    let book_dir = PathBuf::from(&entry.vault.book_path);
    let pages = webdav::source_dir_of(&book_dir)
        .map(|d| crate::mcp::list_md_files(&d).len().to_string())
        .unwrap_or_else(|| "—".to_string());
    let size = if book_dir.is_dir() {
        human_size(dir_size_bytes(&book_dir))
    } else {
        "—".to_string()
    };
    let last_refresh = state
        .store
        .vault_last_refreshed(&slug)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "—".to_string());
    let source = state
        .store
        .vault_source(&slug)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    // OKF conformance line (D-05): owner panel only; defensive serde —
    // unparseable stats render nothing (T-18-03).
    let okf_line = state
        .store
        .vault_okf(&slug)
        .await
        .ok()
        .flatten()
        .as_deref()
        .and_then(|j| serde_json::from_str::<crate::okf::OkfStats>(j).ok())
        .map(|stats| {
            let text = match &stats.version {
                Some(v) => format!(
                    "OKF v{} — {}/{} concepts",
                    html_escape(v),
                    stats.concepts,
                    stats.total
                ),
                None => "not an OKF bundle".to_string(),
            };
            format!(
                "<p><strong>OKF conformance:</strong> {text} (index.md: {idx}, log.md: {log}, scanned {date}).</p>",
                idx = if stats.has_index { "yes" } else { "no" },
                log = if stats.has_log { "yes" } else { "no" },
                date = epoch_secs_to_utc_date(stats.scanned_at),
            )
        })
        .unwrap_or_default();
    // Paths in the tables come from the request URL (attacker-controlled) —
    // escape them like every other interpolated string (T-10.1-09).
    let day_rows: String = state
        .store
        .stats_per_day(&slug, days)
        .await
        .unwrap_or_default()
        .iter()
        .map(|(d, src, n)| {
            format!(
                r#"<tr><td>{d}</td><td>{s}</td><td>{n}</td></tr>"#,
                d = html_escape(d),
                s = html_escape(src),
                n = n
            )
        })
        .collect();
    let top_rows: String = state
        .store
        .stats_top_pages(&slug, days)
        .await
        .unwrap_or_default()
        .iter()
        .map(|(p, n)| {
            format!(
                r#"<tr><td>{p}</td><td>{n}</td></tr>"#,
                p = html_escape(p),
                n = n
            )
        })
        .collect();
    // MCP activity section (STAT-03, D-03): two-column request↔outcome,
    // newest-first from the query (ts DESC, id DESC). Best-effort like the
    // siblings. Every interpolated field is html_escaped — args/excerpts
    // originate from note content and tool input (T-19-10, same rule as
    // T-10.1-09 above); latency/size are i64, safe unescaped.
    let mcp_html = match state.store.recent_mcp_activity(&slug, days, 20).await {
        Ok(rows) if !rows.is_empty() => {
            let body: String = rows
                .iter()
                .map(|(_ts, tool, email, args, status, latency_ms, resp_size, excerpt)| {
                    format!(
                        r#"<tr><td>{tool} — {args}<br><small>{email}</small></td><td>{status} · {lat} ms · {size} B<br>{excerpt}</td></tr>"#,
                        tool = html_escape(tool),
                        args = html_escape(args),
                        email = html_escape(email),
                        status = html_escape(status),
                        lat = latency_ms,
                        size = resp_size,
                        excerpt = html_escape(excerpt),
                    )
                })
                .collect();
            format!(
                r#"<h2>MCP activity</h2>
<table><thead><tr><th>Request</th><th>Outcome</th></tr></thead><tbody>{body}</tbody></table>"#
            )
        }
        _ => "<p>No MCP activity recorded yet.</p>".to_string(),
    };
    // Search keywords section (STAT-04, D-04): top queries ranked + top words
    // from up to 200 recent raw queries. Same best-effort + escaping rules.
    let top_queries = state
        .store
        .top_search_queries(&slug, days, 10)
        .await
        .unwrap_or_default();
    let words = top_words(
        &state
            .store
            .recent_search_queries(&slug, days, 200)
            .await
            .unwrap_or_default(),
        10,
    );
    let search_html = if top_queries.is_empty() && words.is_empty() {
        "<p>No searches recorded yet.</p>".to_string()
    } else {
        let q_rows: String = top_queries
            .iter()
            .map(|(q, n)| {
                format!(
                    r#"<tr><td>{q}</td><td>{n}</td></tr>"#,
                    q = html_escape(q),
                    n = n
                )
            })
            .collect();
        let w_items: String = words
            .iter()
            .map(|(w, n)| format!("<li>{w} ({n})</li>", w = html_escape(w), n = n))
            .collect();
        format!(
            r#"<h2>Search keywords</h2>
<table><thead><tr><th>Query</th><th>Hits</th></tr></thead><tbody>{q_rows}</tbody></table>
<h3>Top words</h3>
<ul>{w_items}</ul>"#
        )
    };
    // Wiki changes section (D-06): best-effort like the sibling stats
    // queries — a read error degrades to the empty state, never breaks the
    // page. ts/kind/path all get html_escape: paths come from repo filenames
    // and WebDAV PUT targets (attacker-controlled, T-13-08, same rule as
    // T-10.1-09 above).
    let changes = state
        .store
        .recent_vault_changes(&slug, 5, 30, days)
        .await
        .unwrap_or_default();
    // Group consecutive rows sharing event_id (query is already newest-first).
    let mut groups: Vec<(String, String, Vec<String>)> = Vec::new();
    for (event_id, ts, kind, path) in changes {
        // D-08: display prettification only; stored vocabulary stays exact.
        let mut label = kind;
        if let Some(first) = label.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
        let row = format!(
            r#"<tr><td>{k}</td><td>{p}</td></tr>"#,
            k = html_escape(&label),
            p = html_escape(&path)
        );
        match groups.last_mut() {
            Some((eid, _, rows)) if *eid == event_id => rows.push(row),
            _ => groups.push((event_id, ts, vec![row])),
        }
    }
    let changes_html: String = if groups.is_empty() {
        "<p>No changes recorded yet.</p>".to_string()
    } else {
        groups
            .iter()
            .map(|(_, ts, rows)| {
                format!(
                    r#"<h3>{ts} — {n} change(s)</h3>
<table><thead><tr><th>Change</th><th>Path</th></tr></thead><tbody>{rows}</tbody></table>"#,
                    ts = html_escape(ts),
                    n = rows.len(),
                    rows = rows.concat(),
                )
            })
            .collect()
    };
    // Dead links section (Phase 22, D-08/D-10): owner panel only — the
    // sharee early-return above structurally precedes this code (T-22-27).
    // Rendered from the STORED dead_links_json only, never re-scanned at
    // render. Defensive serde (the okf_line T-18-03 pattern): NULL (never
    // scanned) or unparseable → the section is omitted ENTIRELY, never a
    // panic, never a broken page (T-22-24). Every interpolated target/page/
    // kind goes through html_escape — the strings originate from vault
    // content, i.e. attacker-controlled (T-22-23). Zero new CSS: reuses the
    // Wiki-changes h2/table/p conventions (Phase 19 D-03).
    let dead_links_html: String = state
        .store
        .vault_dead_links(&slug)
        .await
        .ok()
        .flatten()
        .and_then(|j| serde_json::from_str::<crate::dead_links::DeadLinkReport>(&j).ok())
        .map(|report| {
            let date = epoch_secs_to_utc_date(report.scanned_at);
            if report.total == 0 {
                return format!(
                    "<h2 id=\"dead-links\">Dead links</h2>\n<p>No dead links found (scanned {date}).</p>"
                );
            }
            let rows: String = report
                .links
                .iter()
                .map(|l| {
                    format!(
                        "<tr><td>{t}</td><td>{p}</td><td>{k}</td></tr>",
                        t = html_escape(&l.target),
                        p = html_escape(&l.page),
                        k = html_escape(&l.kind),
                    )
                })
                .collect();
            // total keeps the TRUE count beyond the cap: show the overflow.
            let overflow = if report.total > report.links.len() {
                format!(
                    "<p>+{} more not shown.</p>",
                    report.total - report.links.len()
                )
            } else {
                String::new()
            };
            format!(
                "<h2 id=\"dead-links\">Dead links</h2>\n<p>{} dead link(s) found (scanned {date}).</p>\n<table><thead><tr><th>Target</th><th>Page</th><th>Kind</th></tr></thead><tbody>{rows}</tbody></table>{overflow}",
                report.total,
            )
        })
        .unwrap_or_default();
    let body = format!(
        r#"<section class="panel">
<h2>Statistics</h2>
{chips}
<dl class="stats">
  <dt>Pages</dt><dd>{pages}</dd>
  <dt>Disk size</dt><dd>{size}</dd>
  <dt>Last refresh</dt><dd>{lr}</dd>
  <dt>Source</dt><dd>{src} <a class="btn-ghost" href="/vault/{slug}/okf-export.zip">Export OKF bundle</a></dd>
</dl>
{okf_line}<h2>Activity by day</h2>
<table><thead><tr><th>Day</th><th>Source</th><th>Hits</th></tr></thead><tbody>{day_rows}</tbody></table>
<h2>Top pages</h2>
<table><thead><tr><th>Page</th><th>Hits</th></tr></thead><tbody>{top_rows}</tbody></table>
{mcp_html}
{search_html}
<h2>Wiki changes</h2>
{changes_html}
{dead_links_html}
</section>
"#,
        pages = pages,
        size = size,
        lr = html_escape(&last_refresh),
        src = html_escape(&source),
        slug = html_escape(&slug),
        chips = chips,
        okf_line = okf_line,
        day_rows = day_rows,
        top_rows = top_rows,
        changes_html = changes_html,
        dead_links_html = dead_links_html,
    );
    nav_page(&state, &claims, "Statistics", &body).await
}

/// Global cap on concurrent bundle exports (SEC N-18-01): each export can
/// buffer up to the 256 MiB caps twice (raw + deflated) on the blocking
/// pool, so unbounded parallel exports from one user could force OOM.
/// Two permits bounds worst-case memory at ~1 GiB; extra requests queue
/// (backpressure) rather than fail.
static EXPORT_SEMAPHORE: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(2));

/// `GET /vault/{slug}/okf-export.zip` (OKF-03, D-06): stream the vault
/// source as an in-memory OKF zip bundle — byte-identical entries, virtual
/// root `index.md` when absent (see `crate::okf::build_bundle_zip`).
/// Deliberate divergence from `vault_stats`' 403 (PATTERNS §6): store error,
/// unknown slug, no access, and missing source all collapse to ONE 404
/// shape, so the route cannot be used to enumerate private slugs (T-18-09).
async fn okf_export(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Path(slug): Path<String>,
) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, "vault not found").into_response();
    // Read gate via access_for; a store error is treated as invisible.
    match state.store.access_for(&claims.email, &slug).await {
        Ok(a) if a.can_read() => {}
        _ => return not_found(),
    }
    // Book dir from the same accessible-vaults row the stats panel uses.
    let book_path = state
        .store
        .accessible_vaults(&claims.email)
        .await
        .unwrap_or_default()
        .iter()
        .find(|a| a.vault.slug == slug)
        .map(|a| a.vault.book_path.clone());
    let Some(src) = book_path
        .as_deref()
        .and_then(|p| webdav::source_dir_of(&PathBuf::from(p)))
    else {
        return not_found();
    };
    // Missing source dir is invisible, same 404 collapse (T-18-09, REV-18 M-01).
    if !src.is_dir() {
        return not_found();
    }
    // One export per permit at a time, process-wide (N-18-01).
    let _permit = match EXPORT_SEMAPHORE.acquire().await {
        Ok(p) => p,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    // Sync FS walk + deflate off the async worker (REV-18 M-03); failures
    // log detail server-side and answer a bare 500 (REV-18 M-01: no paths
    // in user-facing errors).
    let build = tokio::task::spawn_blocking(move || crate::okf::build_bundle_zip(&src)).await;
    let bytes = match build {
        Ok(Ok(b)) => b,
        Ok(Err(e)) => {
            eprintln!("okf-export: {slug}: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    // Slug is [a-z0-9-] by vault slug rules; sanitize defensively anyway so
    // the download filename can never carry quotes or path separators.
    let safe_slug: String = slug
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/zip")
        .header(
            CONTENT_DISPOSITION,
            format!("attachment; filename=\"{safe_slug}-okf.zip\""),
        )
        .body(axum::body::Body::from(bytes))
        .unwrap()
}

/// HEAD oid of a clone dir; `None` if the dir is missing or unborn.
fn git_head_oid(repo_dir: &std::path::Path) -> Option<git2::Oid> {
    let repo = git2::Repository::open(repo_dir).ok()?;
    let head = repo.head().ok()?;
    let commit = head.peel_to_commit().ok()?;
    Some(commit.id())
}

/// Diff two commit trees → `(kind, repo-relative path)` per changed file
/// (D-01). No `find_similar`: renames surface as removed + added (D-08).
fn diff_commit_trees(
    repo_dir: &std::path::Path,
    old: git2::Oid,
    new: git2::Oid,
) -> anyhow::Result<Vec<(&'static str, String)>> {
    let repo = git2::Repository::open(repo_dir)?;
    let old_tree = repo.find_commit(old)?.tree()?;
    let new_tree = repo.find_commit(new)?.tree()?;
    let diff = repo.diff_tree_to_tree(Some(&old_tree), Some(&new_tree), None)?;
    let mut out = Vec::new();
    for delta in diff.deltas() {
        let kind = match delta.status() {
            git2::Delta::Added => "added",
            git2::Delta::Modified => "modified",
            git2::Delta::Deleted => "removed",
            _ => continue,
        };
        let path = match delta.status() {
            git2::Delta::Deleted => delta.old_file().path(),
            _ => delta.new_file().path(),
        };
        if let Some(p) = path {
            // Review LOW-01: git paths are slash-separated on every platform,
            // so no backslash normalization — a backslash is a legal Linux
            // filename character and must survive untouched.
            out.push((kind, p.to_string_lossy().into_owned()));
        }
    }
    Ok(out)
}

/// Diff → rows: one uuid v4 `event_id` per refresh (D-03), one row per
/// changed path. Errors propagate to the caller's best-effort `Err` arm (D-04).
async fn record_vault_changes(
    store: &Store,
    slug: &str,
    repo_dir: &std::path::Path,
    old: git2::Oid,
    new: git2::Oid,
) -> anyhow::Result<()> {
    let changes = diff_commit_trees(repo_dir, old, new)?;
    if changes.is_empty() {
        return Ok(());
    }
    let event_id = uuid::Uuid::new_v4().to_string();
    for (kind, path) in changes {
        // Refresh path: no interactive actor (D-06 scopes actor to
        // PUT/upload/force) and never a force-overwrite.
        store
            .log_vault_change(slug, &event_id, kind, &path, "", false)
            .await?;
    }
    Ok(())
}

/// Phase 18 (D-02): best-effort OKF conformance scan of the vault SOURCE dir
/// (never the generated `.morinet-build/` book). Takes the vault's
/// `book_path`, which may be a mdBook `book` dir or a source dir directly
/// (uploads vaults) — `source_dir_of` resolves both. Same error contract as
/// `record_vault_changes`: `anyhow::Result` up to the caller's `eprintln!`
/// arm. `source_dir_of` never checks existence, so the `is_dir` guard is what
/// makes the missing-source skip real. The single `set_vault_okf` write
/// happens only after a complete scan — a failure leaves previous stats
/// untouched (D-02). `pub` so the background sync loop in main.rs reuses it.
pub async fn record_okf_scan(
    store: &Store,
    slug: &str,
    vault_dir: &std::path::Path,
) -> anyhow::Result<()> {
    let Some(src) = webdav::source_dir_of(vault_dir) else {
        return Ok(());
    };
    if !src.is_dir() {
        return Ok(());
    }
    let stats = crate::okf::scan_conformance(&src)?;
    store
        .set_vault_okf(slug, &serde_json::to_string(&stats)?)
        .await
}

/// Phase 22 (D-09): best-effort dead-links scan of the vault SOURCE dir —
/// the EXACT structural mirror of [`record_okf_scan`]: `source_dir_of` →
/// `is_dir` guard → scan → persist. The single `set_vault_dead_links` write
/// happens only after a COMPLETE scan — a failure leaves the previous report
/// untouched (T-22-20: never persist a partial scan). Same error contract:
/// `anyhow::Result` up to the caller's best-effort `eprintln!` arm; the
/// refresh outcome never depends on it (a refresh over a vault full of dead
/// links still succeeds — criterion 3). `pub` so the background sync loop in
/// main.rs reuses it.
pub async fn record_dead_links_scan(
    store: &Store,
    slug: &str,
    vault_dir: &std::path::Path,
) -> anyhow::Result<()> {
    // `vault_dir` is the book path: both native (`<src>/book`) and converted
    // (`<src>/.morinet-build/book`) layouts resolve to the markdown source
    // dir — the generated book itself is never scanned.
    let Some(src) = webdav::source_dir_of(vault_dir) else {
        return Ok(());
    };
    if !src.is_dir() {
        return Ok(());
    }
    let report = crate::dead_links::scan(&src)?;
    store
        .set_vault_dead_links(slug, &serde_json::to_string(&report)?)
        .await
}

/// Phase 22 (D-05): the ONE sync→build→seed→log core, shared by the HTTP
/// handler (`refresh_my_vault`) and the auto-refresh scheduler
/// (`auto_refresh_tick`) — so every auto run lands in the wiki-changes log
/// exactly like a manual Refresh (criterion 1). Stage errors are FLATTENED
/// with `map_err` into the handler's exact strings (T-22-08): `convert()`
/// adds its own context layers, and anyhow's `{e:#}` would render the FULL
/// chain — more verbose than today's `format!("refresh failed: {e}")`.
/// Flattening reproduces today's strings byte-for-byte under ANY underlying
/// chain. Returns the book_dir. 22-04 wires the dead-links scan in HERE —
/// the single call site.
pub async fn refresh_vault(
    store: &Store,
    data_dir: &std::path::Path,
    slug: &str,
) -> anyhow::Result<PathBuf> {
    // The upstream URL is normally remembered at load time. For a vault loaded
    // before that column existed, recover it from the clone's git remote.
    let url = match store.vault_source(slug).await.ok().flatten() {
        Some(u) => u,
        None => match git_remote_url(&data_dir.join("repos").join(slug)) {
            Some(u) => {
                let _ = store.set_vault_source(slug, &u).await;
                u
            }
            None => {
                anyhow::bail!(
                    "this vault has no upstream to refresh (it was not loaded from GitHub)"
                )
            }
        },
    };
    let Some(name) = store.vault_name(slug).await.ok().flatten() else {
        anyhow::bail!("unknown vault");
    };
    use crate::sources::VaultSource as _;
    let repo_dir = data_dir.join("repos").join(slug);
    let old_head = git_head_oid(&repo_dir);
    let src = crate::sources::GitSource::github(url, None, repo_dir.clone());
    let book_dir = src
        .sync()
        .and_then(|d| src.build(&d, &name))
        .map_err(|e| anyhow::anyhow!("refresh failed: {e}"))?;
    store
        .seed_vault(slug, &name, &book_dir)
        .await
        .map_err(|e| anyhow::anyhow!("could not register the refreshed book: {e}"))?;
    // Best-effort change log (D-04): only when HEAD actually moved; any
    // failure is eprintln'd and never changes the caller's outcome.
    if let (Some(old), Some(new)) = (old_head, git_head_oid(&repo_dir)) {
        if old != new {
            if let Err(e) = record_vault_changes(store, slug, &repo_dir, old, new).await {
                eprintln!("vault-changes: refresh log failed for {slug}: {e}");
            }
        }
    }
    // Best-effort OKF rescan (D-02): never changes the outcome.
    if let Err(e) = record_okf_scan(store, slug, &book_dir).await {
        eprintln!("okf-scan: scan failed for {slug}: {e}");
    }
    // Best-effort dead-links scan (D-09 / criterion 3): the refresh outcome
    // NEVER depends on it — a vault full of dead links still builds and
    // 303-redirects; a scan failure is logged, never fatal, and the previous
    // report stays untouched (T-22-20).
    if let Err(e) = record_dead_links_scan(store, slug, &book_dir).await {
        eprintln!("dead-links: scan failed for {slug}: {e}");
    }
    Ok(book_dir)
}

/// `POST /vaults/{slug}/refresh` — Phase 22 (D-05): the HTTP layer is ONLY
/// the access gate + redirect/error mapping; the sync→build→seed→log core
/// lives in `refresh_vault`, shared with the scheduler. Stage errors are
/// pre-flattened there (T-22-08), so the plain `{e}` render below reproduces
/// the pre-extraction handler's strings byte-for-byte.
async fn refresh_my_vault(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Path(slug): Path<String>,
) -> Response {
    let access = match state.store.access_for(&claims.email, &slug).await {
        Ok(a) => a,
        Err(e) => return error_page(&format!("access check failed: {e}")),
    };
    if !access.can_write() {
        return StatusCode::FORBIDDEN.into_response();
    }
    match refresh_vault(&state.store, &state.cfg.data_dir, &slug).await {
        Ok(_) => Redirect::to(&format!("/vault/{slug}/")).into_response(),
        Err(e) => error_page(&format!("{e}")),
    }
}

/// Phase 22 (D-04/D-06): one best-effort scheduler tick — refresh every due
/// vault SEQUENTIALLY (no join_all: a slow git clone must not pile up; ticks
/// never overlap) with per-vault error isolation (T-22-06): a failure is
/// eprintln'd + recorded in `last_auto_refresh_error`, and `last_auto_refresh`
/// is NOT advanced → the vault retries next tick while the book keeps serving.
/// Returns the number of successful refreshes. A failing due query degrades
/// to `0` — the loop never panics, never wedges.
pub async fn auto_refresh_tick(store: &Store, data_dir: &std::path::Path) -> usize {
    let due = match store.auto_refresh_due_slugs().await {
        Ok(d) => d,
        Err(e) => {
            eprintln!("auto-refresh: due query failed: {e}");
            return 0;
        }
    };
    let mut ok = 0;
    for slug in due {
        // D-03 defensive skip: a vault with no refreshable source is logged
        // and skipped — never written to the error column. (Checker W3: this
        // pre-check uses `vault_source` only, NOT refresh_vault's git-remote
        // fallback, so a legacy vault (source_url NULL + git remote, never
        // refreshed) is skipped here though a manual Refresh would succeed —
        // accepted limitation, recorded in the SUMMARY.)
        match store.vault_source(&slug).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                eprintln!("auto-refresh: '{slug}' skipped, no refreshable source");
                continue;
            }
            Err(e) => {
                // Degraded DB on the pre-check: record it and keep the loop
                // alive (T-22-06) — same isolation as a failed run.
                eprintln!("auto-refresh: '{slug}' source lookup failed: {e}");
                if let Err(e2) = store.set_auto_refresh_error(&slug, &format!("{e}")).await {
                    eprintln!("auto-refresh: '{slug}' error record failed: {e2}");
                }
                continue;
            }
        }
        match refresh_vault(store, data_dir, &slug).await {
            Ok(_) => {
                if let Err(e) = store.mark_auto_refresh_ok(&slug).await {
                    // Bookkeeping failures must not stop the loop (D-06).
                    eprintln!("auto-refresh: '{slug}' stamp failed: {e}");
                }
                ok += 1;
            }
            Err(e) => {
                // D-06: record + retry next tick; last_auto_refresh untouched.
                eprintln!("auto-refresh: '{slug}' failed: {e}");
                if let Err(e2) = store.set_auto_refresh_error(&slug, &format!("{e}")).await {
                    eprintln!("auto-refresh: '{slug}' error record failed: {e2}");
                }
            }
        }
    }
    ok
}

/// Phase 22 (D-01): the global sync loop's skip decision, extracted as a pure
/// predicate so the no-double-refresh guarantee is locked by an automated test
/// (`global_loop_skips_predicate`, checker W5) instead of source inspection
/// alone. True only when the vault opted into per-vault auto-refresh
/// (`Some(s)` with `s > 0`); called from main.rs's global loop body.
pub fn global_loop_skips(auto_refresh_secs: Option<i64>) -> bool {
    matches!(auto_refresh_secs, Some(s) if s > 0)
}

/// `POST /vaults/create` — a signed-in user loads a GitHub vault into their
/// PERSONAL space (REQ-VLT-005/008). The quota is checked first so the common
/// "limit reached" answer never clones anything; the slug is derived from the
/// name, and the build runs the llm-wiki converter when needed (AD-14).
async fn load_personal_vault(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Form(p): Form<LoadVaultParams>,
) -> Response {
    if is_locked(&state, &claims.email).await {
        return error_page("demo account can't add or suppress vaults");
    }
    let url = p.url.trim();
    if url.is_empty() {
        return error_page("the GitHub URL is required");
    }
    // The name defaults to the repository directory name; the user may rename it.
    let name = {
        let typed = p.name.trim();
        if typed.is_empty() {
            repo_name_from_url(url)
        } else {
            typed.to_string()
        }
    };
    if name.is_empty() {
        return error_page("the name is required (it defaults to the repository name)");
    }
    // Quota first — no network on refusal (REQ-VLT-008).
    match state
        .store
        .effective_personal_vault_limit(&claims.email)
        .await
    {
        Ok(Some(limit)) => {
            let used = state
                .store
                .count_personal_vaults(&claims.email)
                .await
                .unwrap_or(0);
            if used >= limit {
                return error_page(&format!(
                    "personal vault limit reached: {used}/{limit} — ask an admin for a larger group"
                ));
            }
        }
        Ok(None) => {}
        Err(e) => return error_page(&format!("quota check failed: {e}")),
    }
    // Slug from the name: lowercase, [a-z0-9-] only (safe in /vault/<slug>/).
    let slug = vault_slug_from_name(&name);
    if slug.is_empty() {
        return error_page("the name must contain letters or digits");
    }
    // Clone + build (the shared dispatch converts llm-wiki vaults, AD-14).
    use crate::sources::VaultSource as _;
    let data_dir = state.cfg.data_dir.clone();
    let token = (!p.token.trim().is_empty()).then(|| p.token.trim().to_string());
    let src = crate::sources::GitSource::github(
        url.to_string(),
        token,
        data_dir.join("repos").join(&slug),
    );
    let book_dir = match src.sync().and_then(|d| src.build(&d, &name)) {
        Ok(b) => b,
        Err(e) => return error_page(&format!("sync/build failed: {e}")),
    };
    match state
        .store
        .create_personal_vault(&claims.email, &slug, &name, &book_dir)
        .await
    {
        Ok(()) => {
            // Remember the upstream so the vault can be refreshed later.
            let _ = state.store.set_vault_source(&slug, url).await;
            // Best-effort OKF scan (D-02): never changes the redirect.
            if let Err(e) = record_okf_scan(&state.store, &slug, &book_dir).await {
                eprintln!("okf-scan: scan failed for {slug}: {e}");
            }
            Redirect::to(&format!("/vault/{slug}/")).into_response()
        }
        Err(e) if e.to_string().contains("UNIQUE") => error_page(&format!(
            "the slug '{slug}' is already taken — rename the vault"
        )),
        Err(e) => error_page(&format!("could not register the vault: {e}")),
    }
}

/// Phase 14 (D-02): body limit raised for the upload route ONLY — every other
/// route keeps axum's 2 MB default. In-code caps: 5 MB per file, 2000 files.
const UPLOAD_BODY_LIMIT: usize = 256 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
const MAX_FILES: usize = 2000;

/// Shared slug derivation (Phase 14): lowercase `[a-z0-9-]`, safe in
/// `/vault/<slug>/`. Used by BOTH the GitHub load and the local upload so the
/// two paths can never drift.
fn vault_slug_from_name(name: &str) -> String {
    name.to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

/// Verdict for one client-supplied multipart filename (D-03 — every name is
/// untrusted). `Rejected` aborts the WHOLE upload; `Ignored` skips the part.
enum SanitizedName {
    Write(PathBuf),
    Ignored,
    Rejected,
}

/// Strict sanitizer for client filenames (D-03). Backslashes, drive prefixes
/// and NUL are rejected outright, never normalized; `.`/`..`/empty segments and
/// absolute paths abort the upload; the top-level picked directory is stripped;
/// dotfiles, `.git/` entries and non-markdown files are silently skipped.
fn sanitize_upload_name(raw: &str) -> SanitizedName {
    if raw.is_empty() || raw.contains('\\') || raw.contains(':') || raw.contains('\0') {
        return SanitizedName::Rejected;
    }
    if raw.starts_with('/') {
        return SanitizedName::Rejected;
    }
    let segments: Vec<&str> = raw.split('/').collect();
    if segments
        .iter()
        .any(|s| *s == ".." || *s == "." || s.is_empty())
    {
        return SanitizedName::Rejected;
    }
    // Strip the top-level picked directory name (`MyWiki/index.md` →
    // `index.md`); a bare single segment (plain multi-file picker) is kept.
    let rel: &[&str] = if segments.len() >= 2 {
        &segments[1..]
    } else {
        &segments[..]
    };
    if rel.is_empty() {
        return SanitizedName::Rejected;
    }
    // Covers `.git/...`, `.DS_Store`, `.obsidian/...` — safe to skip: the
    // converter needs no `.obsidian` dir (obsidian::convert::detect).
    if rel.iter().any(|s| s.starts_with('.')) {
        return SanitizedName::Ignored;
    }
    let ext = std::path::Path::new(rel[rel.len() - 1])
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext != "md" && ext != "markdown" {
        return SanitizedName::Ignored;
    }
    SanitizedName::Write(rel.iter().collect())
}

/// D-02/D-05: every post-write failure stores nothing — remove the uploads
/// tree best-effort, then render the error page.
async fn fail_upload(dir: &std::path::Path, msg: &str) -> Response {
    let _ = tokio::fs::remove_dir_all(dir).await;
    error_page(msg)
}

/// True when `slug` is upload-safe: the exact charset `vault_slug_from_name`
/// emits. Delete flows must never hand an unvalidated path slug (matchit
/// matches `/admin/vaults/../delete` with slug `..`) to `remove_dir_all`.
fn slug_is_upload_safe(slug: &str) -> bool {
    !slug.is_empty()
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `POST /vaults/upload` — load a vault from the user's own machine (Phase 14,
/// D-01..D-05). Mirrors `load_personal_vault`'s gate order; the tree lands in
/// `data_dir/uploads/<slug>` and goes through the SAME `LocalSource` build
/// dispatch (AD-14). `vault_source` is NEVER set — Refresh keeps answering
/// "no upstream to refresh" for uploaded vaults (D-04).
async fn upload_local_vault(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    mut mp: axum::extract::Multipart,
) -> Response {
    // Gate order mirrors load_personal_vault (D-05): locked refusal FIRST.
    if is_locked(&state, &claims.email).await {
        return error_page("demo account can't add or suppress vaults");
    }
    // The `name` text field must arrive before any file part (browser forms
    // send it first per DOM order); nothing is on disk yet at this point.
    let name = loop {
        let field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => return error_page("the name is required"),
            Err(e) => return error_page(&format!("could not read the upload: {e}")),
        };
        if field.file_name().is_some() {
            return error_page("the name field must come first");
        }
        if field.name() == Some("name") {
            let v = field.text().await.unwrap_or_default().trim().to_string();
            if v.is_empty() {
                return error_page("the name is required");
            }
            break v;
        }
    };
    let slug = vault_slug_from_name(&name);
    if slug.is_empty() {
        return error_page("the name must contain letters or digits");
    }
    // Phase 15 (D-01/D-04): re-uploading the SAME name over an OWNED uploaded
    // vault is the UPDATE path, not a slug collision. Eligible when the slug
    // is registered, uploaded (`vault_source` None — git-sourced vaults keep
    // Refresh semantics) and the user is the vault's owner (admins keep their
    // global power). REV-15-01: the gate is `can_edit_vault` — the SAME owner
    // gate the Edit page uses (`owner_id` via `accessible_vaults`), NOT
    // `list_vaults_for`, whose non-admin branch reads only the legacy
    // `vault_acl` table that production never populates. Everything else
    // falls through to the unchanged "already taken" refusal below.
    let update_mode = match state.store.vault_name(&slug).await.ok().flatten() {
        Some(_) => {
            let uploaded = state
                .store
                .vault_source(&slug)
                .await
                .ok()
                .flatten()
                .is_none();
            let owned = can_edit_vault(&state, &claims.email, &slug).await;
            uploaded && owned
        }
        None => false,
    };
    // Quota BEFORE any disk write (D-05) — same messages as the GitHub load.
    // Phase 15: quota gates CREATION only — a user at their limit must still
    // be able to UPDATE an existing vault.
    if !update_mode {
        match state
            .store
            .effective_personal_vault_limit(&claims.email)
            .await
        {
            Ok(Some(limit)) => {
                let used = state
                    .store
                    .count_personal_vaults(&claims.email)
                    .await
                    .unwrap_or(0);
                if used >= limit {
                    return error_page(&format!(
                        "personal vault limit reached: {used}/{limit} — ask an admin for a larger group"
                    ));
                }
            }
            Ok(None) => {}
            Err(e) => return error_page(&format!("quota check failed: {e}")),
        }
    }
    let uploads_root = state.cfg.data_dir.join("uploads");
    let dir = uploads_root.join(&slug);
    if !update_mode {
        // Slug-collision pre-check BEFORE any disk touch (T-14-07): an uploaded
        // vault's served book lives INSIDE uploads/<slug>, so a registered vault
        // must be refused here (sequential UX). Dir existence is deliberately NOT
        // checked — the exclusive create_dir below owns that race instead.
        if state.store.vault_name(&slug).await.ok().flatten().is_some() {
            return error_page(&format!(
                "the slug '{slug}' is already taken — rename the vault"
            ));
        }
        // HIGH-1: EXCLUSIVE creation — exactly one concurrent upload can win
        // uploads/<slug>, so every path that reaches writing provably owns the
        // dir and fail_upload's wipe can never destroy another request's tree.
        if let Err(e) = tokio::fs::create_dir_all(&uploads_root).await {
            return error_page(&format!("could not create the upload dir: {e}"));
        }
        if let Err(e) = tokio::fs::create_dir(&dir).await {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                // LOW-2: best-effort cleanup even though create_dir failed.
                return fail_upload(&dir, &format!("could not create the upload dir: {e}")).await;
            }
            // No vault row owns the slug (pre-check above), so the dir is an
            // orphan from a crashed upload or a concurrent in-flight request.
            // One-shot recovery: wipe once and retry exclusively; if the retry
            // also fails, another request is actively recreating the dir.
            let _ = tokio::fs::remove_dir_all(&dir).await;
            if tokio::fs::create_dir(&dir).await.is_err() {
                return error_page(
                    "an upload for this name is already in progress — rename the vault",
                );
            }
        }
    }
    // Phase 15 (D-02): the update path streams into a staging dir and only
    // touches the LIVE tree after the conflict gate, via write_source_atomic
    // under the per-vault lock. `work_dir` is the tree THIS request owns: the
    // fresh uploads/<slug> dir (new vault) or its staging dir (update) — so
    // fail_upload's tree wipe is never reachable on a live tree.
    let staging_dir = if update_mode {
        let s = uploads_root
            .join(".staging")
            .join(format!("{slug}-{}", uuid::Uuid::new_v4()));
        if let Err(e) = tokio::fs::create_dir_all(&s).await {
            return error_page(&format!("could not create the upload dir: {e}"));
        }
        Some(s)
    } else {
        None
    };
    let work_dir: &std::path::Path = staging_dir.as_ref().unwrap_or(&dir);
    let root = match work_dir.canonicalize() {
        Ok(r) => r,
        // LOW-2: we own the dir at this point — clean it up before erroring.
        Err(e) => {
            return fail_upload(work_dir, &format!("could not create the upload dir: {e}")).await
        }
    };
    // Stream each file part to disk (never buffered in RAM, D-02).
    let mut wrote_markdown = false;
    let mut file_count: usize = 0;
    let mut force_flag = false;
    loop {
        let mut field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                return fail_upload(work_dir, &format!("could not read the upload: {e}")).await
            }
        };
        let raw = match field.file_name() {
            Some(f) => f.to_string(),
            None => {
                // Extra text fields are not files; the two-phase JS (D-03)
                // may append `force=1` AFTER the file parts.
                if field.name() == Some("force") {
                    force_flag = field.text().await.unwrap_or_default().trim() == "1";
                }
                continue;
            }
        };
        let rel = match sanitize_upload_name(&raw) {
            SanitizedName::Rejected => {
                return fail_upload(work_dir, "invalid file path in upload").await
            }
            SanitizedName::Ignored => continue,
            SanitizedName::Write(p) => p,
        };
        file_count += 1;
        if file_count > MAX_FILES {
            return fail_upload(work_dir, "too many files: max 2000 per upload").await;
        }
        let target = work_dir.join(&rel);
        let parent = target.parent().unwrap_or(work_dir);
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            return fail_upload(work_dir, &format!("could not write the upload: {e}")).await;
        }
        // Defense-in-depth (D-03): the joined parent must resolve inside the
        // canonicalized uploads root before ANY byte is written.
        match parent.canonicalize() {
            Ok(p) if p.starts_with(&root) => {}
            _ => return fail_upload(work_dir, "invalid file path in upload").await,
        }
        let mut out = match tokio::fs::File::create(&target).await {
            Ok(f) => f,
            Err(e) => {
                return fail_upload(work_dir, &format!("could not write the upload: {e}")).await
            }
        };
        let mut total: u64 = 0;
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    total += chunk.len() as u64;
                    if total > MAX_FILE_BYTES {
                        return fail_upload(work_dir, "file too large: max 5 MB per file").await;
                    }
                    if let Err(e) = tokio::io::AsyncWriteExt::write_all(&mut out, &chunk).await {
                        return fail_upload(work_dir, &format!("could not write the upload: {e}"))
                            .await;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    return fail_upload(work_dir, &format!("could not read the upload: {e}")).await
                }
            }
        }
        wrote_markdown = true; // every Write-sanitized part is markdown
    }
    if !wrote_markdown {
        return fail_upload(work_dir, "no markdown files found").await;
    }
    // Phase 15 (D-01): the update path hands off to the conflict gate — the
    // staged tree is compared, (force-)applied to the live tree, audited and
    // rebuilt there. The new-vault path below is unchanged.
    if update_mode {
        let staging = staging_dir
            .as_ref()
            .expect("update_mode always stages before writing");
        return finish_upload_update(
            &state,
            &claims.email,
            &slug,
            &name,
            &dir,
            staging,
            force_flag,
        )
        .await;
    }
    // Build through the SHARED dispatch (D-04) — same shape as the GitHub load.
    use crate::sources::{LocalSource, VaultSource as _};
    let src = LocalSource { path: dir.clone() };
    let book_dir = match src.sync().and_then(|d| src.build(&d, &name)) {
        Ok(b) => b,
        Err(e) => return fail_upload(&dir, &format!("sync/build failed: {e}")).await,
    };
    // Register with identical owner/quota semantics; NEVER set_vault_source —
    // uploaded vaults have no upstream (D-04).
    match state
        .store
        .create_personal_vault(&claims.email, &slug, &name, &book_dir)
        .await
    {
        Ok(()) => {
            // Best-effort OKF scan (D-02): never changes the redirect.
            if let Err(e) = record_okf_scan(&state.store, &slug, &book_dir).await {
                eprintln!("okf-scan: scan failed for {slug}: {e}");
            }
            Redirect::to(&format!("/vault/{slug}/")).into_response()
        }
        Err(e) if e.to_string().contains("UNIQUE") => {
            fail_upload(
                &dir,
                &format!("the slug '{slug}' is already taken — rename the vault"),
            )
            .await
        }
        Err(e) => fail_upload(&dir, &format!("could not register the vault: {e}")).await,
    }
}

/// Recursively list the files under `root` as forward-slash relative paths
/// (the stored conflict/audit path form), sorted for deterministic order.
async fn collect_rel_files(root: &std::path::Path) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut rd = tokio::fs::read_dir(&dir).await?;
        while let Some(ent) = rd.next_entry().await? {
            if ent.file_type().await?.is_dir() {
                stack.push(ent.path());
            } else if let Ok(rel) = ent.path().strip_prefix(root) {
                out.push(
                    rel.to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/"),
                );
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Error exit for the update path: drop the staging dir (the ONLY tree this
/// request owns there), render the error page. Never touches the live tree.
async fn abort_staging(staging: &std::path::Path, msg: &str) -> Response {
    let _ = tokio::fs::remove_dir_all(staging).await;
    error_page(msg)
}

/// Phase 15 (D-01/D-02/D-04..D-06): finish an upload UPDATE. The staged tree
/// was streamed and sanitized by `upload_local_vault`; here it is compared
/// against the live `uploads/<slug>` tree (conflict = present on BOTH sides
/// with a different sha256), gated on `force_flag`, applied file-by-file via
/// the ONE shared atomic helper under the per-vault write lock (same lock as
/// WebDAV PUT — 15-03), audited, and rebuilt. Server-only files are never
/// deleted (D-02: force never deletes); the live tree is never wiped.
async fn finish_upload_update(
    state: &SharedState,
    actor: &str,
    slug: &str,
    name: &str,
    dir: &std::path::Path,
    staging: &std::path::Path,
    force_flag: bool,
) -> Response {
    let staged = match collect_rel_files(staging).await {
        Ok(f) => f,
        Err(e) => {
            return abort_staging(staging, &format!("could not read the upload: {e}")).await;
        }
    };
    // D-02: conflict = both sides present, different content hash (quoted
    // sha256 via the ONE etag helper — "one hash, three consumers").
    // REV-15-02 (criterion 7): the scan runs UNDER the same per-vault write
    // lock as the apply, so a WebDAV PUT landing between scan and write is
    // impossible — check→write is one atomic section (same contract as the
    // WebDAV PUT handler). The 409 JSON build (DB reads) happens after the
    // guard drops.
    let mut audit: Vec<(String, &'static str)> = Vec::new();
    let conflicts: Vec<(String, String)> = {
        // 15-03 pattern: bind the Arc to a local first, then lock.
        let lock = vault_lock(state, dir);
        let _guard = lock.lock().await;
        let mut conflicts: Vec<(String, String)> = Vec::new(); // (rel, server etag)
        for rel in &staged {
            let incoming = match tokio::fs::read(staging.join(rel)).await {
                Ok(b) => b,
                Err(e) => {
                    return abort_staging(staging, &format!("could not read the upload: {e}"))
                        .await;
                }
            };
            if let Ok(current) = tokio::fs::read(dir.join(rel)).await {
                let server_etag = webdav::etag_of(&current);
                if server_etag != webdav::etag_of(&incoming) {
                    conflicts.push((rel.clone(), server_etag));
                }
            }
        }
        if conflicts.is_empty() || force_flag {
            // Apply under the SAME guard (criterion 7): each file lands
            // atomically via the ONE shared helper. The lock is released
            // before the rebuild (15-03 pattern).
            for rel in &staged {
                let target = dir.join(rel);
                if let Some(parent) = target.parent() {
                    if let Err(e) = tokio::fs::create_dir_all(parent).await {
                        return abort_staging(staging, &format!("could not write the upload: {e}"))
                            .await;
                    }
                }
                let bytes = match tokio::fs::read(staging.join(rel)).await {
                    Ok(b) => b,
                    Err(e) => {
                        return abort_staging(staging, &format!("could not read the upload: {e}"))
                            .await;
                    }
                };
                // Review LOW-02 style: on a metadata error assume "modified".
                let existed = tokio::fs::try_exists(&target).await.unwrap_or(true);
                if let Err(e) = webdav::write_source_atomic(&target, &bytes).await {
                    return abort_staging(staging, &format!("could not write the upload: {e}"))
                        .await;
                }
                audit.push((rel.clone(), if existed { "modified" } else { "added" }));
            }
        }
        conflicts
    };
    if !conflicts.is_empty() && !force_flag {
        // Rich conflict JSON for the two-phase fetch flow (D-03): per-file
        // server ETag + who/when rows from vault_changes (D-07 data). The
        // endpoint is owner-only, so this leaks nothing to non-owners.
        let mut items = Vec::with_capacity(conflicts.len());
        for (path, server_etag) in &conflicts {
            let changes: Vec<serde_json::Value> = state
                .store
                .vault_changes_for_path(slug, path, 5)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|(ts, kind, actor, _event_id, _forced)| {
                    serde_json::json!({ "ts": ts, "kind": kind, "actor": actor })
                })
                .collect();
            items.push(serde_json::json!({
                "path": path,
                "server_etag": server_etag,
                "changes": changes,
            }));
        }
        let body = serde_json::json!({
            "status": "conflict",
            "vault": slug,
            "conflicts": items,
        });
        let _ = tokio::fs::remove_dir_all(staging).await;
        return (
            StatusCode::CONFLICT,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        )
            .into_response();
    }
    let _ = tokio::fs::remove_dir_all(staging).await;
    // D-05/D-06: one event_id per update operation; overwritten files are
    // `modified`, local-only files `added`; forced flag + real actor.
    // Best-effort (Phase 13 D-04): fire-and-forget, log-and-swallow.
    {
        let store = state.store.clone();
        let slug_c = slug.to_string();
        let actor_c = actor.to_string();
        tokio::spawn(async move {
            let event_id = uuid::Uuid::new_v4().to_string();
            for (path, kind) in audit {
                if let Err(e) = store
                    .log_vault_change(&slug_c, &event_id, kind, &path, &actor_c, force_flag)
                    .await
                {
                    eprintln!("vault-changes: upload update log failed for {slug_c}: {e}");
                }
            }
        });
    }
    // Rebuild through the SHARED dispatch so the served HTML reflects the
    // update (AD-10) — the vault row already exists, nothing to register.
    use crate::sources::{LocalSource, VaultSource as _};
    let src = LocalSource {
        path: dir.to_path_buf(),
    };
    if let Err(e) = src.sync().and_then(|d| src.build(&d, name)) {
        return error_page(&format!("sync/build failed: {e}"));
    }
    // Best-effort OKF rescan (D-02): the applied files mutated the source.
    if let Err(e) = record_okf_scan(&state.store, slug, dir).await {
        eprintln!("okf-scan: scan failed for {slug}: {e}");
    }
    Redirect::to(&format!("/vault/{slug}/")).into_response()
}

/// `POST /admin/groups/{id}/limit` — set the personal-vault quota (REQ-GRP-005).
/// Empty input = unlimited (NULL). A negative or non-numeric value is refused.
async fn admin_group_limit(
    State(state): State<SharedState>,
    Path(id): Path<i64>,
    Form(p): Form<GroupLimitParams>,
) -> Response {
    let raw = p.limit.trim();
    let limit = if raw.is_empty() {
        None
    } else {
        match raw.parse::<i64>() {
            Ok(n) if n >= 0 => Some(n),
            _ => {
                let body = r#"<p style="color:red">Quota must be a number (or empty for unlimited).</p>
<p><a href="/admin/groups">Back</a></p>"#;
                return (StatusCode::BAD_REQUEST, Html(body.to_string())).into_response();
            }
        }
    };
    if let Err(e) = state.store.set_group_limit(id, limit).await {
        let body = format!(
            r#"<p style="color:red">Could not set the quota: {}</p>
<p><a href="/admin/groups">Back</a></p>"#,
            html_escape(&e.to_string())
        );
        return (StatusCode::INTERNAL_SERVER_ERROR, Html(body)).into_response();
    }
    Redirect::to("/admin/groups").into_response()
}

async fn admin_rename_group(
    State(state): State<SharedState>,
    Path(id): Path<i64>,
    Form(p): Form<GroupParams>,
) -> Response {
    let name = p.name.trim();
    if !name.is_empty() {
        let _ = state.store.rename_group(id, name).await;
    }
    Redirect::to("/admin/groups").into_response()
}

async fn admin_group_members(
    State(state): State<SharedState>,
    Path(id): Path<i64>,
    Form(p): Form<GroupParams>,
) -> Response {
    let email = p.email.trim();
    if !email.is_empty() {
        if p.action == "remove" {
            let _ = state.store.remove_group_member(id, email).await;
        } else {
            let _ = state.store.add_group_member(id, email).await;
        }
    }
    Redirect::to("/admin/groups").into_response()
}

/// Assign groups a role on one global vault (REQ-VLT-004).
async fn admin_vault_groups(
    State(state): State<SharedState>,
    Path(slug): Path<String>,
    Form(p): Form<GroupParams>,
) -> Response {
    if let Some(gid) = p.group_id {
        match p.role.as_deref() {
            Some("none") | Some("") => {
                let _ = state.store.clear_vault_group_role(&slug, gid).await;
            }
            Some("read") => {
                let _ = state.store.set_vault_group_role(&slug, gid, "read").await;
            }
            Some("write") => {
                let _ = state.store.set_vault_group_role(&slug, gid, "write").await;
            }
            _ => {}
        }
    }
    Redirect::to(&format!("/admin/vaults/{}/perms", slug)).into_response()
}

async fn admin_vaults(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
) -> Response {
    let vaults = state.store.list_all_vaults().await.unwrap_or_default();
    use crate::obsidian::convert::{detect, VaultFormat};
    let mut rows = String::new();
    for v in &vaults {
        // PRD-6: a vault matching neither llm-wiki nor mdBook format is flagged.
        let warn = match webdav::source_dir_of(std::path::Path::new(&v.book_path)) {
            Some(src) if matches!(detect(&src), VaultFormat::Neither) => {
                " <em class=\"vault-warn\">⚠ LLM-Wiki not detected: this vault might not work as expected</em>"
            }
            _ => "",
        };
        rows.push_str(&format!(
            r#"<tr><td><a href="/admin/vaults/{s}/perms">{s}</a></td><td>{n}{warn}</td><td><form method="post" action="/admin/vaults/{s}/delete" style="display:inline"><button type="submit">Delete</button></form></td></tr>
"#,
            s = html_escape(&v.slug),
            n = html_escape(&v.name)
        ));
    }
    let body = format!(
        r#"<table border="1" cellpadding="4"><tr><th>Slug</th><th>Name</th><th></th></tr>
{rows}</table>
<h3>Add a vault</h3>
<form method="post" action="/admin/vaults/create" novalidate>
  <label>Slug <input type="text" name="slug" required></label>
  <label>Name <input type="text" name="name" required></label>
  <label>Kind <select name="kind" onchange="document.getElementById('gh-fields').style.display = this.value==='github'?'block':'none'; document.getElementById('lo-fields').style.display = this.value==='local'?'block':'none';"><option value="local">local</option><option value="github">github</option></select></label>
  <span id="lo-fields"><label>Book dir path <input type="text" name="path" id="lo-path"></label> <button type="button" onclick="openPicker()">Browse…</button></span>
  <span id="gh-fields" style="display:none"><label>Git URL <input type="text" name="url"></label><label>Token <input type="text" name="token"></label></span>
  <button type="submit">Add</button>
</form>
<p><em>Note:</em> a vault is an <strong>llm-wiki / Obsidian</strong> directory (wikilinks + frontmatter) — a local path or a git repo; MoriNet converts and builds it automatically, re-syncing every 5 min. mdBook-native repos keep working. A directory matching neither format is flagged.</p>
<dialog id="dir-picker">
  <div class="picker-bar">
    <button type="button" id="picker-up">\u2191 Up</button>
    <span id="picker-path">/</span>
  </div>
  <ul id="picker-list"></ul>
  <button type="button" onclick="document.getElementById('dir-picker').close()">Cancel</button>
</dialog>
<script>{picker}</script>"#,
        picker = PICKER_JS,
    );
    admin_page(&state, &claims, "Vaults", body).await
}

#[derive(Debug, Deserialize)]
struct CreateVaultParams {
    slug: String,
    name: String,
    kind: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    token: String,
}

async fn admin_create_vault(
    State(state): State<SharedState>,
    Form(p): Form<CreateVaultParams>,
) -> Response {
    // Resolve + build now so failures surface immediately in the admin UI.
    use crate::sources::{GitSource, LocalSource, VaultSource};
    let data_dir = state.cfg.data_dir.clone();
    let result = match p.kind.as_str() {
        "local" => {
            let src = LocalSource {
                path: PathBuf::from(&p.path),
            };
            src.sync().and_then(|d| src.build(&d, &p.name))
        }
        "github" => {
            let src = GitSource::github(
                p.url.clone(),
                (!p.token.is_empty()).then(|| p.token.clone()),
                data_dir.join("repos").join(&p.slug),
            );
            src.sync().and_then(|d| src.build(&d, &p.name))
        }
        other => return error_page(&format!("unknown kind '{other}'")),
    };

    match result {
        Ok(book_dir) => match state.store.seed_vault(&p.slug, &p.name, &book_dir).await {
            Ok(()) => {
                // Best-effort OKF scan (D-02): never changes the redirect.
                if let Err(e) = record_okf_scan(&state.store, &p.slug, &book_dir).await {
                    eprintln!("okf-scan: scan failed for {}: {e}", p.slug);
                }
                Redirect::to("/admin/vaults").into_response()
            }
            Err(e) => error_page(&format!("seed failed: {e}")),
        },
        Err(e) => error_page(&format!("sync/build failed: {e}")),
    }
}

pub(crate) fn error_page(msg: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Html(format!(
            r#"<html lang="en"><head><meta charset="utf-8"><title>MoriNet — Error</title>
<link rel="stylesheet" href="/assets/style.css"></head><body>
<p style="color:red">{}</p><p><a href="/admin/vaults">Back to vaults</a></p>
</body></html>"#,
            html_escape(msg)
        )),
    )
        .into_response()
}

async fn admin_perms(
    State(state): State<SharedState>,
    Extension(claims): Extension<Claims>,
    Path(slug): Path<String>,
) -> Response {
    let groups = state.store.list_groups().await.unwrap_or_default();
    let assigned = state
        .store
        .vault_group_roles(&slug)
        .await
        .unwrap_or_default();
    let vault = state
        .store
        .list_all_vaults()
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|v| v.slug == slug);

    let Some(vault) = vault else {
        let body =
            r#"<p style="color:red">No such vault.</p><p><a href="/admin/vaults">Back</a></p>"#;
        return (StatusCode::NOT_FOUND, Html(body.to_string())).into_response();
    };

    let personal = vault.scope == "personal";
    let mut rows = String::new();
    for (gid, name, _count, _limit) in &groups {
        let role = assigned
            .iter()
            .find(|(g, _, _)| g == gid)
            .map(|(_, _, r)| r.as_str())
            .unwrap_or("none");
        let row = format!(
            r#"<tr><td>{}</td>
<td><form method="post" action="/admin/vaults/{slug}/groups">
  <input type="hidden" name="group_id" value="{gid}">
  <select name="role">
    <option value="none"{nsel}>no access</option>
    <option value="read"{rsel}>read</option>
    <option value="write"{wsel}>write</option>
  </select>
  <button type="submit">Apply</button>
</form></td></tr>
"#,
            html_escape(name),
            nsel = if role == "none" { " selected" } else { "" },
            rsel = if role == "read" { " selected" } else { "" },
            wsel = if role == "write" { " selected" } else { "" },
        );
        rows.push_str(&row);
    }

    let note = if personal {
        format!(
            "<p style=\"color:#b45309\"><strong>Personal vault</strong> — it belongs to \
             <strong>{}</strong> and stays private. Groups do not apply.</p>",
            html_escape(vault.owner_email.as_deref().unwrap_or("its owner"))
        )
    } else {
        "<p>Global vault — groups below decide who can read or write it.</p>".to_string()
    };

    let body = format!(
        r#"<p>Vault: <strong>{name}</strong> <code>{slug}</code></p>
{note}
<table border="1" cellpadding="4"><tr><th>Group</th><th>Role</th></tr>
{rows}</table>
<p><a href="/admin/vaults">Back to vaults</a> · <a href="/admin/groups">Manage groups</a></p>"#,
        name = html_escape(&vault.name),
        slug = html_escape(&slug),
    );
    admin_page(&state, &claims, "Vault permissions", body).await
}

async fn admin_delete_vault(
    State(state): State<SharedState>,
    Path(slug): Path<String>,
) -> Response {
    match state.store.delete_vault(&slug).await {
        Ok(()) => {
            // Phase 14 (D-05): remove the uploaded source tree (repos/ dirs
            // are intentionally not removed here — unchanged behavior).
            // MEDIUM-1: only DB-charset slugs may reach the filesystem —
            // matchit hands `..` to this handler for /admin/vaults/../delete.
            if slug_is_upload_safe(&slug) {
                let _ =
                    tokio::fs::remove_dir_all(state.cfg.data_dir.join("uploads").join(&slug)).await;
            }
            Redirect::to("/admin/vaults").into_response()
        }
        Err(e) => error_page(&format!("delete failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use tower::ServiceExt; // oneshot

    use crate::email::SmtpConfig;
    use base64::Engine;

    fn test_config() -> RuntimeConfig {
        RuntimeConfig {
            bind_addr: "127.0.0.1:0".to_string(),
            base_url: "http://localhost:8080".to_string(),
            cookie_secret: b"test-secret-0123456789abcdef".to_vec(),
            cookie_name: "morinet_session".to_string(),
            admin_email: "admin@example.com".to_string(),
            admin_password: "test-pass-9f3a".to_string(),
            smtp: Default::default(), // Phase 5: no SMTP in tests unless asked
            data_dir: std::env::temp_dir().join("morinet-test-data"),
            vault_book_dir: None, // Phase 2: book dirs live in the vaults table
            locked_accounts: Vec::new(), // Phase 12: guard off unless a test opts in
            oidc: None,           // Phase 17: SSO off unless a test opts in
        }
    }

    async fn fixture_store() -> Store {
        let store = Store::connect_memory().await.expect("memory store");
        store
            .ensure_admin("admin@example.com", "test-pass-9f3a")
            .await
            .unwrap();
        let book = std::env::temp_dir().join(format!("morinet-vault-{}", std::process::id()));
        std::fs::create_dir_all(&book).unwrap();
        std::fs::write(
            book.join("index.html"),
            "<html><body><h1>MoriNet demo vault</h1></body></html>",
        )
        .unwrap();
        std::fs::write(
            book.join("notes.html"),
            "<html><body>notes page</body></html>",
        )
        .unwrap();
        store.seed_vault("demo", "Demo vault", &book).await.unwrap();
        store
    }

    async fn test_router() -> (Router, SharedState) {
        let cfg = test_config();
        let store = fixture_store().await;
        let email: Arc<dyn EmailSender> = Arc::new(InMemorySender::new());
        let state: SharedState = Arc::new(AppState {
            codec: SessionCodec::new(cfg.cookie_secret.clone()),
            cfg,
            store,
            email,
            vault_locks: std::sync::Mutex::new(std::collections::HashMap::new()),
            api_rate: std::sync::Mutex::new(std::collections::HashMap::new()),
        });
        (
            build_router_with_email(state.cfg.clone(), state.store.clone(), state.email.clone()),
            state,
        )
    }

    /// Router with a usable [smtp] section + an inspectable sender, so the
    /// email paths (invite / reset) can be exercised end to end.
    fn smtp_cfg() -> SmtpConfig {
        SmtpConfig {
            host: Some("smtp.test".into()),
            from: Some("bot@mori.test".into()),
            port: Some(587),
            starttls: Some(true),
            user: None,
            pass: None,
        }
    }

    async fn test_router_with_email(
        cfg: RuntimeConfig,
    ) -> (Router, SharedState, Arc<InMemorySender>) {
        let store = fixture_store().await;
        let sender = Arc::new(InMemorySender::new());
        let state: SharedState = Arc::new(AppState {
            codec: SessionCodec::new(cfg.cookie_secret.clone()),
            cfg,
            store,
            email: sender.clone(),
            vault_locks: std::sync::Mutex::new(std::collections::HashMap::new()),
            api_rate: std::sync::Mutex::new(std::collections::HashMap::new()),
        });
        (
            build_router_with_email(state.cfg.clone(), state.store.clone(), state.email.clone()),
            state,
            sender,
        )
    }

    async fn req(
        app: Router,
        method: &str,
        uri: &str,
        headers: HeaderMap,
        body: Option<Body>,
    ) -> Response {
        let mut builder = Request::builder().method(method).uri(uri);
        for (k, v) in headers.iter() {
            builder = builder.header(k, v);
        }
        app.oneshot(builder.body(body.unwrap_or_else(Body::empty)).unwrap())
            .await
            .unwrap()
    }

    fn login_headers() -> HeaderMap {
        HeaderMap::from_iter([(
            axum::http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        )])
    }

    async fn login_cookie(app: &Router) -> String {
        let res = req(
            app.clone(),
            "POST",
            "/login",
            login_headers(),
            Some(Body::from(
                "email=admin%40example.com&password=test-pass-9f3a",
            )),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let set_cookie = res
            .headers()
            .get(SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        set_cookie.split(';').next().unwrap().to_string()
    }

    #[tokio::test]
    async fn health_is_public_and_ok() {
        let (app, _) = test_router().await;
        let res = req(app, "GET", "/health", HeaderMap::new(), None).await;
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn login_form_is_public() {
        let (app, _) = test_router().await;
        let res = req(app, "GET", "/login", HeaderMap::new(), None).await;
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn anonymous_index_redirects_to_login() {
        let (app, _) = test_router().await;
        let res = req(app, "GET", "/", HeaderMap::new(), None).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers().get("location").unwrap(), "/login");
    }

    #[tokio::test]
    async fn bad_credentials_return_401() {
        let (app, _) = test_router().await;
        let res = req(
            app,
            "POST",
            "/login",
            login_headers(),
            Some(Body::from("email=admin@example.com&password=WRONG")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn good_credentials_set_cookie_and_redirect() {
        let (app, _) = test_router().await;
        let res = req(
            app,
            "POST",
            "/login",
            login_headers(),
            Some(Body::from(
                "email=admin%40example.com&password=test-pass-9f3a",
            )),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let set_cookie = res
            .headers()
            .get(SET_COOKIE)
            .expect("Set-Cookie on successful login")
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            set_cookie.starts_with("morinet_session="),
            "got: {set_cookie}"
        );
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Lax"));
    }

    #[tokio::test]
    async fn login_only_works_against_db_users() {
        let (app, _) = test_router().await;
        // An unknown user must get 401 (no env-only admin anymore).
        let res = req(
            app,
            "POST",
            "/login",
            login_headers(),
            Some(Body::from("email=stranger@example.com&password=x")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn index_lists_accessible_vaults() {
        let (app, _) = test_router().await;
        let cookie = login_cookie(&app).await;
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        let res = req(app, "GET", "/", headers, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), 8192).await.unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("/vault/demo/"), "index lists demo: {body}");
        assert!(body.contains("Demo vault"), "index shows name: {body}");
    }

    // ---------- Phase 10.1: 3-section index (10.1-02 Task 1) ----------

    fn cookie_hdr(cookie: &str) -> HeaderMap {
        HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())])
    }

    async fn body_text(res: Response) -> String {
        String::from_utf8_lossy(&to_bytes(res.into_body(), 65536).await.unwrap()).to_string()
    }

    /// Seed `pal@example.com` (reader) owning a personal vault `mine`, plus a
    /// direct share of the fixture `demo` vault at the given role — one row
    /// per index section.
    async fn seed_owner_and_shared_share(state: &SharedState, share_role: &str) {
        state
            .store
            .create_user("pal@example.com", "pw", "reader")
            .await
            .unwrap();
        let book = std::env::temp_dir().join(format!(
            "morinet-vault-{}-mine-{}",
            std::process::id(),
            share_role
        ));
        std::fs::create_dir_all(&book).unwrap();
        std::fs::write(
            book.join("index.html"),
            "<html><body>mine page</body></html>",
        )
        .unwrap();
        state
            .store
            .create_personal_vault("pal@example.com", "mine", "My Book", &book)
            .await
            .unwrap();
        state
            .store
            .share_vault("demo", "pal@example.com", share_role)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn index_has_three_sections() {
        let (app, _) = test_router().await;
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert_eq!(
            body.matches("<section class=\"panel\"").count(),
            3,
            "exactly three panels: {body}"
        );
        assert!(
            body.contains("<h2>My vaults</h2>"),
            "my-vaults heading: {body}"
        );
        assert!(
            body.contains("<h2>Shared with me</h2>"),
            "shared heading: {body}"
        );
        assert!(
            body.contains("<h2>Load a vault</h2>"),
            "load heading: {body}"
        );
    }

    #[tokio::test]
    async fn index_row_parity_between_sections() {
        // Both lists render through the SAME vault_row helper: identical class
        // structure and the Statistics action on every row.
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(body.contains("/vault/mine/"), "own row: {body}");
        assert!(body.contains("/vault/demo/"), "shared row: {body}");
        // Structural parity: two rows, same markup skeleton, both with the
        // Statistics action (the one action every row carries).
        assert_eq!(body.matches("class=\"vault-name\"").count(), 2, "{body}");
        assert_eq!(body.matches("class=\"vault-actions\"").count(), 2, "{body}");
        assert_eq!(body.matches(">Statistics</a>").count(), 2, "{body}");
    }

    #[tokio::test]
    async fn index_shared_writer_row_has_refresh() {
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "writer").await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(
            body.contains("action=\"/vaults/demo/refresh\""),
            "writer share row has Refresh: {body}"
        );
    }

    #[tokio::test]
    async fn index_shared_reader_row_has_no_refresh_no_edit() {
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(
            !body.contains("action=\"/vaults/demo/refresh\""),
            "reader share row has no Refresh: {body}"
        );
        assert!(
            !body.contains("/vault/demo/edit"),
            "reader share row has no Edit: {body}"
        );
        // The sharee's OWN row still carries the owner actions.
        assert!(
            body.contains("/vault/mine/edit"),
            "own row has Edit: {body}"
        );
    }

    // ---------- Phase 10.1: Edit page (10.1-02 Task 2) ----------

    /// Personal vault `mine` owned by `pal@example.com` (no share).
    async fn seed_edit_fixture(state: &SharedState) {
        state
            .store
            .create_user("pal@example.com", "pw", "reader")
            .await
            .unwrap();
        let book = std::env::temp_dir().join(format!(
            "morinet-vault-{}-edit-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&book).unwrap();
        std::fs::write(
            book.join("index.html"),
            "<html><body>mine page</body></html>",
        )
        .unwrap();
        state
            .store
            .create_personal_vault("pal@example.com", "mine", "My Book", &book)
            .await
            .unwrap();
    }

    fn form_headers(cookie: &str) -> HeaderMap {
        let mut h = login_headers();
        h.insert(COOKIE, cookie.parse().unwrap());
        h
    }

    #[tokio::test]
    async fn edit_page_owner_shows_form() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/mine/edit", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(body.contains("name=\"name\""), "name field: {body}");
        assert!(body.contains("name=\"url\""), "url field: {body}");
        assert!(
            body.contains("name=\"allow_reshare\""),
            "allow_reshare checkbox: {body}"
        );
        assert!(body.contains("My Book"), "name prefilled: {body}");
    }

    #[tokio::test]
    async fn edit_page_sharee_forbidden() {
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/demo/edit", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn edit_submit_renames_resources_and_sets_reshare() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(
            app.clone(),
            "POST",
            "/vault/mine/edit",
            form_headers(&cookie),
            Some(Body::from(
                "name=New+Name&url=https%3A%2F%2Fgithub.com%2Fo%2Fr&allow_reshare=on",
            )),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let vaults = state
            .store
            .accessible_vaults("pal@example.com")
            .await
            .unwrap();
        assert_eq!(vaults[0].vault.name, "New Name", "renamed in store");
        assert_eq!(
            state.store.vault_source("mine").await.unwrap().as_deref(),
            Some("https://github.com/o/r"),
            "source URL persisted"
        );
        assert!(state.store.allow_reshare("mine").await.unwrap());
        // The index row shows the new name.
        let res = req(app, "GET", "/", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(body.contains("New Name"), "index shows new name: {body}");
    }

    #[tokio::test]
    async fn edit_submit_without_checkbox_clears_reshare() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        state.store.set_allow_reshare("mine", true).await.unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(
            app,
            "POST",
            "/vault/mine/edit",
            form_headers(&cookie),
            Some(Body::from("name=My+Book&url=")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert!(
            !state.store.allow_reshare("mine").await.unwrap(),
            "absent checkbox clears the toggle"
        );
    }

    // ---------- Phase 12 / PLAN 12-02 Task 2: display options on the Edit page ----------

    #[tokio::test]
    async fn edit_page_shows_display_options() {
        // A vault loaded through the llm-wiki pipeline (converted): the Edit
        // page shows the page-numbers checkbox AND the theme select (D-11).
        let (app, state) = test_router().await;
        state
            .store
            .create_user("disp@example.com", "pw", "reader")
            .await
            .unwrap();
        let g = state.store.create_group("free").await.unwrap();
        state.store.set_group_limit(g, Some(2)).await.unwrap();
        state
            .store
            .add_group_member(g, "disp@example.com")
            .await
            .unwrap();
        let url = wiki_repo("dispwiki-edit");
        let cookie = login_as(&app, "disp@example.com", "pw").await;
        let res = req(
            app.clone(),
            "POST",
            "/vaults/create",
            form_headers(&cookie),
            Some(Body::from(format!("name=DispWiki&url={url}"))),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let res = req(
            app,
            "GET",
            "/vault/dispwiki/edit",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        let body = body_text(res).await;
        assert!(
            body.contains("name=\"keep_page_numbers\""),
            "page-numbers checkbox missing: {body}"
        );
        assert!(body.contains("name=\"theme\""), "theme select missing");
        for opt in ["light", "navy", "rust", "coal", "ayu"] {
            assert!(
                body.contains(&format!("option value=\"{opt}\"")),
                "theme option {opt} missing"
            );
        }
        assert!(
            body.contains("<option value=\"\""),
            "auto option (value='') missing"
        );
    }

    #[tokio::test]
    async fn edit_page_native_vault_hides_theme_select() {
        // D-11: a native (non-converted) personal vault gets the checkbox but
        // no theme select — its owner edits book.toml directly.
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/mine/edit", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(
            body.contains("name=\"keep_page_numbers\""),
            "page-numbers checkbox missing: {body}"
        );
        assert!(
            !body.contains("name=\"theme\""),
            "theme select must not render for a native vault"
        );
    }

    #[tokio::test]
    async fn edit_page_theme_field_sits_below_checkboxes_above_save() {
        // UI-03 / D-06 (issue #13): on a converted vault's Edit page the Theme
        // field must sit BELOW the "allow…" checkbox line and directly ABOVE
        // Save. The mechanism is `field-wide` (flex: 1 1 20rem, style.css:256)
        // forcing the Theme field onto its own flex row; assert the rendered
        // source order ev-reshare < ev-keep < theme-field < Save.
        let (app, state) = test_router().await;
        state
            .store
            .create_user("order@example.com", "pw", "reader")
            .await
            .unwrap();
        let g = state.store.create_group("free").await.unwrap();
        state.store.set_group_limit(g, Some(2)).await.unwrap();
        state
            .store
            .add_group_member(g, "order@example.com")
            .await
            .unwrap();
        let url = wiki_repo("orderwiki-edit");
        let cookie = login_as(&app, "order@example.com", "pw").await;
        let res = req(
            app.clone(),
            "POST",
            "/vaults/create",
            form_headers(&cookie),
            Some(Body::from(format!("name=OrderWiki&url={url}"))),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let res = req(
            app,
            "GET",
            "/vault/orderwiki/edit",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        let body = body_text(res).await;
        let theme_div =
            "class=\"field field-wide\" style=\"flex-basis:100%\"><label for=\"ev-theme\"";
        let i_reshare = body
            .find("id=\"ev-reshare\"")
            .expect("ev-reshare checkbox missing");
        let i_keep = body
            .find("id=\"ev-keep\"")
            .expect("ev-keep checkbox missing");
        let i_theme = body
            .find(theme_div)
            .unwrap_or_else(|| panic!("theme field must carry field-wide: {body}"));
        let i_save = body.find(">Save</button>").expect("Save button missing");
        assert!(
            i_reshare < i_keep && i_keep < i_theme && i_theme < i_save,
            "expected ev-reshare < ev-keep < ev-theme < Save, got {i_reshare} < {i_keep} < {i_theme} < {i_save}"
        );
    }

    #[tokio::test]
    async fn edit_submit_persists_display_options() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(
            app,
            "POST",
            "/vault/mine/edit",
            form_headers(&cookie),
            Some(Body::from(
                "name=My+Book&url=&keep_page_numbers=on&theme=coal",
            )),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert!(state.store.keep_page_numbers("mine").await.unwrap());
        assert_eq!(state.store.theme("mine").await.unwrap(), "coal");
    }

    #[tokio::test]
    async fn edit_submit_without_checkbox_clears_keep_page_numbers() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        state
            .store
            .set_keep_page_numbers("mine", true)
            .await
            .unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(
            app,
            "POST",
            "/vault/mine/edit",
            form_headers(&cookie),
            Some(Body::from("name=My+Book&url=")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert!(
            !state.store.keep_page_numbers("mine").await.unwrap(),
            "absent checkbox clears the toggle"
        );
    }

    #[tokio::test]
    async fn edit_submit_rejects_bad_theme() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        state.store.set_theme("mine", "coal").await.unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(
            app,
            "POST",
            "/vault/mine/edit",
            form_headers(&cookie),
            Some(Body::from("name=My+Book&url=&theme=hacker")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        // REJECT, not coerce: the stored theme is untouched.
        assert_eq!(state.store.theme("mine").await.unwrap(), "coal");
    }

    // ---------- Phase 22 / PLAN 22-03: auto-refresh Edit controls ----------
    //
    // D-03: value box + unit selector (minutes/hours/days/weeks) on the Edit
    // form, normalized value×unit → auto_refresh_secs on submit, de-normalized
    // on render (largest unit that divides evenly, else minutes), empty/0 =
    // disabled. Controls render only for source-backed vaults. Validation is
    // REJECT-NEVER-COERCE (THEMES precedent at :2625).

    #[test]
    fn normalize_auto_refresh_valid() {
        // The plan's table: value × unit → seconds, both sides trimmed.
        assert_eq!(normalize_auto_refresh("30", "minutes").unwrap(), Some(1800));
        assert_eq!(normalize_auto_refresh("1", "hours").unwrap(), Some(3600));
        assert_eq!(normalize_auto_refresh("2", "days").unwrap(), Some(172800));
        assert_eq!(normalize_auto_refresh("1", "weeks").unwrap(), Some(604800));
        assert_eq!(
            normalize_auto_refresh(" 15 ", " minutes ").unwrap(),
            Some(900)
        );
    }

    #[test]
    fn normalize_auto_refresh_empty_and_zero_disable() {
        // D-03: empty or 0 = disabled — the unit is never looked at.
        assert_eq!(normalize_auto_refresh("", "").unwrap(), None);
        assert_eq!(normalize_auto_refresh("0", "minutes").unwrap(), None);
        assert_eq!(normalize_auto_refresh("   ", "hours").unwrap(), None);
    }

    #[test]
    fn normalize_auto_refresh_rejects_bad_input() {
        // Reject, never coerce — exact owner-facing messages.
        assert_eq!(
            normalize_auto_refresh("abc", "minutes").unwrap_err(),
            "auto-refresh value must be a whole number"
        );
        assert_eq!(
            normalize_auto_refresh("-5", "minutes").unwrap_err(),
            "auto-refresh value must not be negative"
        );
        assert_eq!(
            normalize_auto_refresh("1", "fortnights").unwrap_err(),
            "unknown auto-refresh unit"
        );
        // Empty unit with a non-empty value is rejected, not defaulted.
        assert_eq!(
            normalize_auto_refresh("1", "").unwrap_err(),
            "unknown auto-refresh unit"
        );
        // T-22-13 overflow: 1.6e13 weeks × 604800 = 9.68e18 > i64::MAX.
        // NOTE: the plan's example ("999999999999", "weeks" = 6.05e17) does
        // NOT overflow i64 — a value that actually overflows is used here
        // (documented in 22-03-SUMMARY.md).
        assert_eq!(
            normalize_auto_refresh("16000000000000", "weeks").unwrap_err(),
            "auto-refresh value too large"
        );
    }

    #[test]
    fn denormalize_auto_refresh_largest_even_divisor() {
        // The plan's table: largest unit that divides evenly, else minutes.
        assert_eq!(
            denormalize_auto_refresh(3600),
            ("1".to_string(), "hours".to_string())
        );
        assert_eq!(
            denormalize_auto_refresh(604800),
            ("1".to_string(), "weeks".to_string())
        );
        assert_eq!(
            denormalize_auto_refresh(1209600),
            ("2".to_string(), "weeks".to_string())
        );
        assert_eq!(
            denormalize_auto_refresh(5400),
            ("90".to_string(), "minutes".to_string())
        );
        // Drift case: 90 s is not a multiple of 60 → minutes fallback, ≤1 step.
        assert_eq!(
            denormalize_auto_refresh(90),
            ("1".to_string(), "minutes".to_string())
        );
    }

    #[test]
    fn auto_refresh_roundtrip_property() {
        // For every legal (v, unit) with v in 1..=50: the rendered pair
        // re-normalizes to the SAME seconds — the render→submit cycle is
        // stable. The pair is NOT always (v, unit) verbatim: D-03's
        // largest-unit rule canonicalizes 24 hours → 1 day, 7 days → 1 week
        // etc. (the plan's literal pair-equality claim fails for those 9 of
        // 200 combinations; seconds-equality is the true invariant — see
        // 22-03-SUMMARY.md).
        let units = [
            ("minutes", 60i64),
            ("hours", 3600),
            ("days", 86400),
            ("weeks", 604800),
        ];
        for (unit, mult) in units {
            for v in 1..=50i64 {
                let secs = normalize_auto_refresh(&v.to_string(), unit)
                    .unwrap()
                    .unwrap();
                assert_eq!(secs, v * mult, "{v} {unit}");
                let (dv, du) = denormalize_auto_refresh(secs);
                assert_eq!(
                    normalize_auto_refresh(&dv, &du).unwrap(),
                    Some(secs),
                    "seconds drift for {v} {unit} → {dv} {du}"
                );
            }
        }
        // Exact-pair round-trip wherever the submitted unit IS canonical.
        for v in 1..=50i64 {
            assert_eq!(
                denormalize_auto_refresh(v * 60),
                (v.to_string(), "minutes".to_string())
            );
        }
        for v in 1..=23i64 {
            assert_eq!(
                denormalize_auto_refresh(v * 3600),
                (v.to_string(), "hours".to_string())
            );
        }
        for v in 1..=6i64 {
            assert_eq!(
                denormalize_auto_refresh(v * 86400),
                (v.to_string(), "days".to_string())
            );
        }
        for v in 1..=50i64 {
            assert_eq!(
                denormalize_auto_refresh(v * 604800),
                (v.to_string(), "weeks".to_string())
            );
        }
    }

    #[tokio::test]
    async fn edit_submit_auto_refresh_persists() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        // Source-backed so the schedule is meaningful (D-03 gate).
        state
            .store
            .set_vault_source("mine", "https://github.com/o/r")
            .await
            .unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(
            app,
            "POST",
            "/vault/mine/edit",
            form_headers(&cookie),
            Some(Body::from(
                "name=My+Book&url=&auto_refresh_value=15&auto_refresh_unit=minutes",
            )),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            state.store.auto_refresh_secs("mine").await.unwrap(),
            Some(900),
            "15 minutes persisted as 900 seconds"
        );
    }

    #[tokio::test]
    async fn edit_submit_auto_refresh_empty_disables() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        state
            .store
            .set_vault_source("mine", "https://github.com/o/r")
            .await
            .unwrap();
        // Pre-set a schedule so the empty submit must CLEAR it (D-03:
        // empty/0 = disabled) rather than merely stay at the fixture's NULL.
        state
            .store
            .set_auto_refresh_secs("mine", Some(1800))
            .await
            .unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(
            app,
            "POST",
            "/vault/mine/edit",
            form_headers(&cookie),
            Some(Body::from(
                "name=My+Book&url=&auto_refresh_value=&auto_refresh_unit=minutes",
            )),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            state.store.auto_refresh_secs("mine").await.unwrap(),
            None,
            "empty value disables (D-03)"
        );
    }

    #[tokio::test]
    async fn edit_submit_auto_refresh_rejects_bad_unit() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        state
            .store
            .set_vault_source("mine", "https://github.com/o/r")
            .await
            .unwrap();
        state
            .store
            .set_auto_refresh_secs("mine", Some(1800))
            .await
            .unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(
            app,
            "POST",
            "/vault/mine/edit",
            form_headers(&cookie),
            Some(Body::from(
                "name=Renamed&url=&auto_refresh_value=1&auto_refresh_unit=fortnights",
            )),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body = body_text(res).await;
        assert!(
            body.contains("unknown auto-refresh unit"),
            "owner-facing error: {body}"
        );
        // REJECT, not coerce: the previously stored schedule survives, and
        // NOTHING else was persisted either (validation runs before the
        // rename — the name is still the fixture's).
        assert_eq!(
            state.store.auto_refresh_secs("mine").await.unwrap(),
            Some(1800)
        );
        assert_eq!(
            state.store.vault_name("mine").await.unwrap().as_deref(),
            Some("My Book")
        );
    }

    #[tokio::test]
    async fn edit_page_shows_auto_refresh_controls() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        state
            .store
            .set_vault_source("mine", "https://github.com/o/r")
            .await
            .unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/mine/edit", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains("name=\"auto_refresh_value\""),
            "value box: {body}"
        );
        assert!(
            body.contains("name=\"auto_refresh_unit\""),
            "unit select: {body}"
        );
        for u in ["minutes", "hours", "days", "weeks"] {
            assert!(
                body.contains(&format!("value=\"{u}\"")),
                "unit option {u}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn edit_page_prefills_auto_refresh() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        state
            .store
            .set_vault_source("mine", "https://github.com/o/r")
            .await
            .unwrap();
        // 7200 s de-normalizes to (2, hours) — the largest even divisor.
        state
            .store
            .set_auto_refresh_secs("mine", Some(7200))
            .await
            .unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/mine/edit", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(
            body.contains("name=\"auto_refresh_value\" min=\"0\" step=\"1\" value=\"2\""),
            "prefilled value box: {body}"
        );
        assert!(
            body.contains("<option value=\"hours\" selected>"),
            "hours option selected: {body}"
        );
        assert!(
            !body.contains("<option value=\"minutes\" selected>"),
            "minutes must not be selected: {body}"
        );
    }

    #[tokio::test]
    async fn edit_page_hides_auto_refresh_without_source() {
        // D-03 gate: an uploaded/local vault (no source_url) sees NO controls.
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/mine/edit", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(
            !body.contains("auto_refresh_value"),
            "controls must not render for a source-less vault: {body}"
        );
        assert!(
            !body.contains("Last auto-refresh"),
            "the status line is gated with the controls: {body}"
        );
    }

    #[tokio::test]
    async fn edit_page_status_line_never() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        state
            .store
            .set_vault_source("mine", "https://github.com/o/r")
            .await
            .unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/mine/edit", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(
            body.contains("Last auto-refresh: never"),
            "fresh source-backed vault shows 'never': {body}"
        );
    }

    #[tokio::test]
    async fn edit_page_status_line_escapes_error() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        state
            .store
            .set_vault_source("mine", "https://github.com/o/r")
            .await
            .unwrap();
        state
            .store
            .set_auto_refresh_error("mine", "<script>alert(1)</script>")
            .await
            .unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/mine/edit", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        // T-22-12: the stored error renders escaped …
        assert!(
            body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
            "escaped error message: {body}"
        );
        // … and the RAW payload never appears. Scoped to the payload, not to
        // every `<script>`: the nav shell legitimately ships MENU_JS (the
        // repo's precedent, stats_wiki_changes_escapes_paths, asserts the
        // same way).
        assert!(
            !body.contains("<script>alert"),
            "raw script payload leaked: {body}"
        );
        assert!(
            body.contains("last error:"),
            "error suffix rendered: {body}"
        );
    }

    #[tokio::test]
    async fn edit_page_status_line_shows_timestamp() {
        let (app, state) = test_router().await;
        seed_edit_fixture(&state).await;
        state
            .store
            .set_vault_source("mine", "https://github.com/o/r")
            .await
            .unwrap();
        state.store.mark_auto_refresh_ok("mine").await.unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/mine/edit", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(
            body.contains("Last auto-refresh: 20"),
            "a successful run stamps a timestamp (D-02): {body}"
        );
        assert!(
            !body.contains("Last auto-refresh: never"),
            "a stamp is not 'never': {body}"
        );
    }

    #[tokio::test]
    async fn admin_reads_vault_files() {
        let (app, _) = test_router().await;
        let cookie = login_cookie(&app).await;
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        let res = req(app.clone(), "GET", "/vault/demo/", headers.clone(), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        // 1 MiB (not the old 65536): the served page inlines MORINET_JS
        // chrome, which keeps growing with each UI phase — keep a generous
        // fixed headroom so chrome growth never flakes this test.
        let body = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("MoriNet demo vault"));

        let res = req(app, "GET", "/vault/demo/notes.html", headers, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("notes page"));
    }

    #[tokio::test]
    async fn path_traversal_is_blocked() {
        let (app, _) = test_router().await;
        let cookie = login_cookie(&app).await;
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        let res = req(app, "GET", "/vault/demo/../etc/passwd", headers, None).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn tampered_cookie_is_redirected_to_login() {
        let (app, _) = test_router().await;
        let evil = "morinet_session=aGF4.bogus.sig".parse().unwrap();
        let headers = HeaderMap::from_iter([(COOKIE, evil)]);
        let res = req(app, "GET", "/vault/demo/", headers, None).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers().get("location").unwrap(), "/login");
    }

    #[tokio::test]
    async fn reader_without_acl_gets_403_on_vault() {
        let (app, state) = test_router().await;
        // Create a reader with no ACL grants.
        state
            .store
            .create_user("reader@example.com", "pw", "reader")
            .await
            .unwrap();

        // Reader can log in.
        let res = req(
            app.clone(),
            "POST",
            "/login",
            login_headers(),
            Some(Body::from("email=reader%40example.com&password=pw")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let set_cookie = res
            .headers()
            .get(SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let cookie = set_cookie.split(';').next().unwrap().to_string();
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);

        // But vault access is forbidden (REQ-VAULT-004).
        let res = req(app, "GET", "/vault/demo/", headers, None).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    // ---------- Phase 4: admin-ui ----------

    async fn admin_cookie(app: &Router) -> String {
        login_cookie(app).await // fixture admin is role=admin
    }

    async fn reader_cookie(app: &Router, state: &SharedState) -> String {
        state
            .store
            .create_user("plain@example.com", "pw", "reader")
            .await
            .unwrap();
        let res = req(
            app.clone(),
            "POST",
            "/login",
            login_headers(),
            Some(Body::from("email=plain%40example.com&password=pw")),
        )
        .await;
        let set_cookie = res
            .headers()
            .get(SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        set_cookie.split(';').next().unwrap().to_string()
    }

    #[tokio::test]
    async fn admin_pages_require_admin_role() {
        let (app, state) = test_router().await;
        let reader = reader_cookie(&app, &state).await;
        let headers = HeaderMap::from_iter([(COOKIE, reader.parse().unwrap())]);
        for uri in ["/admin", "/admin/users", "/admin/vaults"] {
            let res = req(app.clone(), "GET", uri, headers.clone(), None).await;
            assert_eq!(
                res.status(),
                StatusCode::FORBIDDEN,
                "{uri} must be 403 for readers"
            );
        }
    }

    #[tokio::test]
    async fn admin_sees_users_page_and_dashboard() {
        let (app, _) = test_router().await;
        let cookie = admin_cookie(&app).await;
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);

        let res = req(app.clone(), "GET", "/admin", headers.clone(), None).await;
        assert_eq!(res.status(), StatusCode::OK);

        let res = req(app, "GET", "/admin/users", headers, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), 8192).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("admin@example.com"));
    }

    #[tokio::test]
    async fn logout_clears_the_cookie_and_redirects_to_login() {
        // REQ-ACC-003: POST /logout expires the session cookie and returns to /login.
        let (app, _) = test_router().await;
        let cookie = login_cookie(&app).await;
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        let res = req(app, "POST", "/logout", headers, None).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers().get("location").unwrap(), "/login");
        let set_cookie = res.headers().get(SET_COOKIE).unwrap().to_str().unwrap();
        assert!(
            set_cookie.contains("Max-Age=0"),
            "cookie must be expired: {set_cookie}"
        );
    }

    // ---------- personal vault loading (REQ-VLT-005/008) ----------

    /// Log in with arbitrary credentials and return the session cookie.
    async fn login_as(app: &Router, email: &str, password: &str) -> String {
        let res = req(
            app.clone(),
            "POST",
            "/login",
            login_headers(),
            Some(Body::from(format!(
                "email={}&password={}",
                email.replace('@', "%40"),
                password
            ))),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        res.headers()
            .get(SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }

    /// A tiny llm-wiki git repo the loader can clone over `file://` (no network).
    fn wiki_repo(test_name: &str) -> String {
        let root = std::env::temp_dir().join(format!("morinet-wikirepo-{test_name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("entities")).unwrap();
        std::fs::write(root.join("index.md"), "# Home\n\nSee [[king-crimson]].\n").unwrap();
        std::fs::write(
            root.join("entities/king-crimson.md"),
            "---\ntitle: King Crimson\ntype: entity\n---\n\nKC.\n",
        )
        .unwrap();
        for cmd in [
            vec!["git", "init", "-q"],
            vec!["git", "add", "."],
            vec![
                "git",
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "init",
            ],
        ] {
            let out = std::process::Command::new(cmd[0])
                .args(&cmd[1..])
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(out.status.success(), "{cmd:?} failed: {out:?}");
        }
        format!("file://{}", root.display())
    }

    /// Add a commit to a fixture repo created by `wiki_repo`.
    fn wiki_repo_commit(test_name: &str, file: &str, content: &str) {
        let root = std::env::temp_dir().join(format!("morinet-wikirepo-{test_name}"));
        std::fs::write(root.join(file), content).unwrap();
        for cmd in [
            vec!["git", "add", "."],
            vec![
                "git",
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "update",
            ],
        ] {
            let out = std::process::Command::new(cmd[0])
                .args(&cmd[1..])
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(out.status.success(), "{cmd:?} failed: {out:?}");
        }
    }

    #[tokio::test]
    async fn owner_can_delete_their_personal_vault_and_reuse_the_quota() {
        // REQ-VLT-005 follow-up: without a delete, the 2-vault quota could be
        // exhausted for life. Delete is owner-only and frees the slot.
        let (app, state) = test_router().await;
        state
            .store
            .create_user("demo@x.fr", "pw", "reader")
            .await
            .unwrap();
        let g = state.store.create_group("free").await.unwrap();
        state.store.set_group_limit(g, Some(1)).await.unwrap();
        state.store.add_group_member(g, "demo@x.fr").await.unwrap();
        let url = wiki_repo("pv-delete");
        let cookie = login_as(&app, "demo@x.fr", "pw").await;
        let mut headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/create",
            headers.clone(),
            Some(Body::from(format!("name=Del One&url={url}"))),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        // Quota (1) is now full.
        let res = req(
            app.clone(),
            "POST",
            "/vaults/create",
            headers.clone(),
            Some(Body::from(format!("name=Del Two&url={url}"))),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        // Delete the vault → slot free again, index stops listing it.
        let res = req(
            app.clone(),
            "POST",
            "/vaults/del-one/delete",
            headers.clone(),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            state
                .store
                .count_personal_vaults("demo@x.fr")
                .await
                .unwrap(),
            0
        );
        let res = req(app.clone(), "GET", "/", headers.clone(), None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("Del One (private)"));
        // The freed slot works again.
        let res = req(
            app,
            "POST",
            "/vaults/create",
            headers,
            Some(Body::from(format!("name=Del Two&url={url}"))),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
    }

    #[tokio::test]
    async fn non_owner_cannot_delete_a_personal_vault() {
        let (app, state) = test_router().await;
        state
            .store
            .create_user("a@x.fr", "pw", "reader")
            .await
            .unwrap();
        state
            .store
            .create_user("b@x.fr", "pw", "reader")
            .await
            .unwrap();
        state
            .store
            .create_personal_vault(
                "a@x.fr",
                "mine",
                "Mine",
                std::path::Path::new("/tmp/mine/book"),
            )
            .await
            .unwrap();
        let cookie = login_as(&app, "b@x.fr", "pw").await;
        let mut headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let res = req(app, "POST", "/vaults/mine/delete", headers, None).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            state.store.count_personal_vaults("a@x.fr").await.unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn refresh_pulls_the_latest_commit() {
        // The loaded vault remembers its source; refresh re-pulls and rebuilds,
        // so new upstream pages appear without reloading.
        let (app, state) = test_router().await;
        state
            .store
            .create_user("demo@x.fr", "pw", "reader")
            .await
            .unwrap();
        let g = state.store.create_group("free").await.unwrap();
        state.store.set_group_limit(g, Some(2)).await.unwrap();
        state.store.add_group_member(g, "demo@x.fr").await.unwrap();
        let url = wiki_repo("pv-refresh");
        let cookie = login_as(&app, "demo@x.fr", "pw").await;
        let mut headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/create",
            headers.clone(),
            Some(Body::from(format!("name=Refresh One&url={url}"))),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        // A new page lands upstream after the load.
        wiki_repo_commit("pv-refresh", "new-page.md", "# New Page\n\nFresh.\n");
        let res = req(
            app.clone(),
            "POST",
            "/vaults/refresh-one/refresh",
            headers.clone(),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            res.headers().get("location").unwrap(),
            "/vault/refresh-one/"
        );
        let res = req(
            app,
            "GET",
            "/vault/refresh-one/new-page.html",
            headers,
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("Fresh"));
    }

    // ---------- Phase 13 / PLAN 13-01 Task 2: vault_changes capture ----------

    /// Stage everything (including deletions) and commit; return the new HEAD oid.
    fn commit_all(repo: &git2::Repository, msg: &str) -> git2::Oid {
        let mut index = repo.index().unwrap();
        index
            .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("test", "test@test").unwrap();
        let parents: Vec<git2::Commit> = match repo.head() {
            Ok(h) => vec![h.peel_to_commit().unwrap()],
            Err(_) => Vec::new(),
        };
        let refs: Vec<&git2::Commit> = parents.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, &refs)
            .unwrap()
    }

    #[test]
    fn diff_commit_trees_maps_kinds() {
        // D-01/D-08: added/modified/removed map exactly, repo-relative paths.
        let dir = std::env::temp_dir().join("morinet-difftree-maps-kinds");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = git2::Repository::init(&dir).unwrap();
        // Commit 1: a.md + b.md.
        std::fs::write(dir.join("a.md"), "one\n").unwrap();
        std::fs::write(dir.join("b.md"), "b\n").unwrap();
        let oid1 = commit_all(&repo, "c1");
        // Commit 2: adds c.md, modifies a.md, deletes b.md.
        std::fs::write(dir.join("a.md"), "two\n").unwrap();
        std::fs::write(dir.join("c.md"), "c\n").unwrap();
        // Review LOW-01: a backslash is a legal Linux filename character —
        // git paths are slash-separated, so it must survive untouched.
        std::fs::write(dir.join("back\\slash.md"), "x\n").unwrap();
        std::fs::remove_file(dir.join("b.md")).unwrap();
        let oid2 = commit_all(&repo, "c2");

        let mut changes = diff_commit_trees(&dir, oid1, oid2).unwrap();
        changes.sort();
        assert_eq!(
            changes,
            vec![
                ("added", "back\\slash.md".to_string()),
                ("added", "c.md".to_string()),
                ("modified", "a.md".to_string()),
                ("removed", "b.md".to_string()),
            ]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Login + load a git-sourced vault; returns the cookie+form headers.
    async fn load_git_vault(app: &Router, email: &str, name: &str, url: &str) -> HeaderMap {
        let cookie = login_as(app, email, "pw").await;
        let mut headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/create",
            headers.clone(),
            Some(Body::from(format!("name={name}&url={url}"))),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        headers
    }

    #[tokio::test]
    async fn refresh_records_vault_changes() {
        // A refresh whose HEAD moved writes one grouped vault_changes event;
        // the response itself is unchanged (D-01, D-04).
        let (app, state) = test_router().await;
        state
            .store
            .create_user("chg@x.fr", "pw", "reader")
            .await
            .unwrap();
        let g = state.store.create_group("free").await.unwrap();
        state.store.set_group_limit(g, Some(2)).await.unwrap();
        state.store.add_group_member(g, "chg@x.fr").await.unwrap();
        let url = wiki_repo("pv-refresh-chg");
        let headers = load_git_vault(&app, "chg@x.fr", "Refresh Chg", &url).await;
        // Upstream moves: one new page + one modified page.
        wiki_repo_commit("pv-refresh-chg", "new-page.md", "# New Page\n\nFresh.\n");
        wiki_repo_commit("pv-refresh-chg", "index.md", "# Home\n\nChanged.\n");
        let res = req(
            app.clone(),
            "POST",
            "/vaults/refresh-chg/refresh",
            headers,
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let rows = state
            .store
            .recent_vault_changes("refresh-chg", 5, 30, 90)
            .await
            .unwrap();
        let mut kinds: Vec<(String, String)> =
            rows.iter().map(|r| (r.2.clone(), r.3.clone())).collect();
        kinds.sort();
        assert!(
            kinds.contains(&("added".to_string(), "new-page.md".to_string())),
            "expected added new-page.md, got {kinds:?}"
        );
        assert!(
            kinds.contains(&("modified".to_string(), "index.md".to_string())),
            "expected modified index.md, got {kinds:?}"
        );
        // All rows of the refresh share ONE event_id (D-03).
        let event_ids: std::collections::HashSet<&str> =
            rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(event_ids.len(), 1, "one refresh = one event_id");
    }

    #[tokio::test]
    async fn refresh_noop_records_nothing() {
        // HEAD did not move → zero vault_changes rows (D-01).
        let (app, state) = test_router().await;
        state
            .store
            .create_user("noop@x.fr", "pw", "reader")
            .await
            .unwrap();
        let g = state.store.create_group("free").await.unwrap();
        state.store.set_group_limit(g, Some(2)).await.unwrap();
        state.store.add_group_member(g, "noop@x.fr").await.unwrap();
        let url = wiki_repo("pv-refresh-noop");
        let headers = load_git_vault(&app, "noop@x.fr", "Refresh Noop", &url).await;
        let res = req(
            app.clone(),
            "POST",
            "/vaults/refresh-noop/refresh",
            headers,
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let rows = state
            .store
            .recent_vault_changes("refresh-noop", 5, 30, 90)
            .await
            .unwrap();
        assert!(rows.is_empty(), "no-op refresh must log nothing");
    }

    // ---------- Phase 22 / PLAN 22-02: shared refresh core + scheduler tick ----------

    /// Unique-per-test temp data dir (never keyed by PID alone — the
    /// export-suite flake rule): the `repos/<slug>` clones land here,
    /// isolated from every sibling test.
    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("morinet-22-02-{tag}-data"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// T-22-08: the extracted core bails with the EXISTING no-upstream string,
    /// byte-identical, when the vault has neither a source_url nor a clone.
    #[tokio::test]
    async fn refresh_vault_no_upstream_bails() {
        let store = fixture_store().await;
        let data_dir = temp_data_dir("rv-noup");
        store
            .seed_vault("rvnoup", "RV Noup", &data_dir.join("dummy"))
            .await
            .unwrap();
        // No source_url, no repos/<slug> clone → nothing to recover.
        let err = refresh_vault(&store, &data_dir, "rvnoup")
            .await
            .unwrap_err();
        assert_eq!(
            format!("{err}"),
            "this vault has no upstream to refresh (it was not loaded from GitHub)"
        );
    }

    /// D-05 / criterion 1: the shared core, called directly (the scheduler's
    /// exact call shape), logs wiki changes with actor '' and forced false —
    /// the same semantics a manual Refresh produces.
    #[tokio::test]
    async fn refresh_vault_direct_call_logs_changes() {
        let store = fixture_store().await;
        let data_dir = temp_data_dir("rv-direct");
        let url = wiki_repo("22-02-direct");
        store
            .seed_vault("rvdirect", "RV Direct", &data_dir.join("dummy"))
            .await
            .unwrap();
        store.set_vault_source("rvdirect", &url).await.unwrap();
        // First call clones at HEAD1 (old_head None → no rows) and builds.
        let book1 = refresh_vault(&store, &data_dir, "rvdirect").await.unwrap();
        assert!(
            book1.join("index.html").is_file(),
            "built book at {book1:?}"
        );
        // Upstream moves; the second call must log the change.
        wiki_repo_commit("22-02-direct", "new-page.md", "# New Page\n\nFresh.\n");
        let book2 = refresh_vault(&store, &data_dir, "rvdirect").await.unwrap();
        assert!(
            book2.join("index.html").is_file(),
            "rebuilt book at {book2:?}"
        );
        // D-05 semantics: actor '' / forced false on every row.
        let rows = store
            .vault_changes_for_path("rvdirect", "new-page.md", 10)
            .await
            .unwrap();
        assert!(!rows.is_empty(), "expected change rows for new-page.md");
        for (_ts, kind, actor, _event_id, forced) in &rows {
            assert_eq!(kind, "added");
            assert_eq!(actor, "", "D-05: refresh rows carry actor ''");
            assert_eq!(*forced, 0, "D-05: refresh rows are never forced");
        }
    }

    /// T-22-08: stage errors are FLATTENED with map_err — both the plain
    /// `{e}` render (what the handler emits) and the `{e:#}` alternate stay
    /// the single-line "refresh failed: ..." string of the old handler.
    #[tokio::test]
    async fn refresh_error_stage_parity() {
        let store = fixture_store().await;
        let data_dir = temp_data_dir("rv-parity");
        store
            .seed_vault("rvparity", "RV Parity", &data_dir.join("dummy"))
            .await
            .unwrap();
        store
            .set_vault_source("rvparity", "file:///nonexistent-morinet-22-02-parity.git")
            .await
            .unwrap();
        let err = refresh_vault(&store, &data_dir, "rvparity")
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").starts_with("refresh failed: "),
            "alternate render over-expanded: {err:#}"
        );
        assert!(
            format!("{err}").starts_with("refresh failed: "),
            "plain render drifted: {err}"
        );
    }

    /// D-04 / criterion 1: a due vault refreshes itself on the tick — book
    /// rebuilt, last_auto_refresh stamped, and the run lands in the
    /// wiki-changes log exactly like a manual Refresh (actor '' / forced 0).
    #[tokio::test]
    async fn auto_refresh_tick_refreshes_due_vault() {
        let store = fixture_store().await;
        let data_dir = temp_data_dir("tick-ok");
        let url = wiki_repo("22-02-tick-ok");
        // Vault "loaded" at HEAD1: clone the fixture into repos/<slug>.
        let repo_dir = data_dir.join("repos").join("tickok");
        std::fs::create_dir_all(repo_dir.parent().unwrap()).unwrap();
        let out = std::process::Command::new("git")
            .args(["clone", "-q", url.as_str(), repo_dir.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(out.status.success(), "fixture clone failed: {out:?}");
        store
            .seed_vault("tickok", "Tick Ok", &data_dir.join("dummy"))
            .await
            .unwrap();
        store.set_vault_source("tickok", &url).await.unwrap();
        store
            .set_auto_refresh_secs("tickok", Some(60))
            .await
            .unwrap();
        assert!(
            store.last_auto_refresh("tickok").await.unwrap().is_none(),
            "setup: never auto-refreshed"
        );
        // Upstream moves after the load.
        wiki_repo_commit("22-02-tick-ok", "new-page.md", "# New Page\n\nFresh.\n");

        let n = auto_refresh_tick(&store, &data_dir).await;
        assert_eq!(n, 1, "one due vault refreshed");
        // Book rebuilt: book_path moved off the dummy seed onto the real book.
        let (book_path,): (String,) =
            sqlx::query_as("SELECT book_path FROM vaults WHERE slug = 'tickok'")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_ne!(book_path, data_dir.join("dummy").display().to_string());
        assert!(
            std::path::Path::new(&book_path)
                .join("index.html")
                .is_file(),
            "book not rebuilt at {book_path}"
        );
        // last_auto_refresh advanced.
        assert!(
            store.last_auto_refresh("tickok").await.unwrap().is_some(),
            "stamp not advanced"
        );
        // Criterion 1: the auto run logged wiki-changes like a manual Refresh.
        let rows = store
            .recent_vault_changes("tickok", 5, 30, 90)
            .await
            .unwrap();
        assert!(
            rows.iter().any(|r| r.2 == "added" && r.3 == "new-page.md"),
            "expected added new-page.md, got {rows:?}"
        );
        let per_path = store
            .vault_changes_for_path("tickok", "new-page.md", 10)
            .await
            .unwrap();
        assert!(!per_path.is_empty(), "no change rows for new-page.md");
        for (_ts, _kind, actor, _event_id, forced) in &per_path {
            assert_eq!(actor, "", "D-05: auto-refresh rows carry actor ''");
            assert_eq!(*forced, 0, "D-05: auto-refresh rows are never forced");
        }
    }

    /// D-06 / criterion 2 + T-22-06: a failing auto-run is recorded, never
    /// advances last_auto_refresh (so the next tick retries), and never stops
    /// the other vaults in the same tick (per-vault isolation).
    #[tokio::test]
    async fn auto_refresh_tick_records_failure_without_advancing() {
        let store = fixture_store().await;
        let data_dir = temp_data_dir("tick-fail");
        store
            .seed_vault("failvault", "Fail Vault", &data_dir.join("dummy"))
            .await
            .unwrap();
        store
            .set_vault_source("failvault", "file:///nonexistent-morinet-22-02-fail.git")
            .await
            .unwrap();
        store
            .set_auto_refresh_secs("failvault", Some(60))
            .await
            .unwrap();

        // Tick 1: the clone fails → recorded, nothing counted, no advance.
        let n = auto_refresh_tick(&store, &data_dir).await;
        assert_eq!(n, 0, "a failed refresh counts as nothing");
        let err = store
            .last_auto_refresh_error("failvault")
            .await
            .unwrap()
            .expect("failure recorded in the error column");
        assert!(err.contains("refresh failed"), "error column: {err}");
        assert!(
            store
                .last_auto_refresh("failvault")
                .await
                .unwrap()
                .is_none(),
            "failed run must NOT advance last_auto_refresh (D-06)"
        );

        // Tick 2: still due (never advanced) → retries and fails the same way.
        let n2 = auto_refresh_tick(&store, &data_dir).await;
        assert_eq!(n2, 0, "retry of the broken vault still fails");
        assert!(
            store
                .last_auto_refresh_error("failvault")
                .await
                .unwrap()
                .is_some(),
            "error column still set after the retry tick"
        );
        assert!(
            store
                .last_auto_refresh("failvault")
                .await
                .unwrap()
                .is_none(),
            "still never advanced across retries"
        );

        // Per-vault isolation (T-22-06): a healthy vault due in the SAME tick
        // still refreshes despite the broken one failing.
        let url = wiki_repo("22-02-iso");
        store
            .seed_vault("okvault", "Ok Vault", &data_dir.join("dummy"))
            .await
            .unwrap();
        store.set_vault_source("okvault", &url).await.unwrap();
        store
            .set_auto_refresh_secs("okvault", Some(60))
            .await
            .unwrap();
        let n3 = auto_refresh_tick(&store, &data_dir).await;
        assert_eq!(
            n3, 1,
            "the healthy vault refreshes alongside the broken one"
        );
        assert!(
            store.last_auto_refresh("okvault").await.unwrap().is_some(),
            "healthy vault stamped"
        );
        assert!(
            store
                .last_auto_refresh("failvault")
                .await
                .unwrap()
                .is_none(),
            "broken vault still not advanced"
        );
        assert!(
            store
                .last_auto_refresh_error("failvault")
                .await
                .unwrap()
                .is_some(),
            "broken vault error still recorded"
        );
    }

    /// D-02 / criterion 4: disabled (NULL) and fresh vaults are never due;
    /// disabling an enabled vault removes it from the due query — scheduled
    /// runs stop, and no columns are written for skipped vaults.
    #[tokio::test]
    async fn auto_refresh_tick_skips_disabled_and_fresh() {
        let store = fixture_store().await;
        let data_dir = temp_data_dir("tick-skip");
        let url = wiki_repo("22-02-skip");

        // A: never opted in (secs NULL). A valid source makes a regression
        // loud — the vault would actually refresh and get stamped.
        store
            .seed_vault("dis-one", "Dis One", &data_dir.join("dummy"))
            .await
            .unwrap();
        store.set_vault_source("dis-one", &url).await.unwrap();

        // B: opted in but FRESH (stamped just now). Broken source on purpose:
        // if the freshness guard ever regresses, the refresh fails and writes
        // the error column — detectable instead of silent.
        store
            .seed_vault("fresh-one", "Fresh One", &data_dir.join("dummy"))
            .await
            .unwrap();
        store
            .set_vault_source("fresh-one", "file:///nonexistent-morinet-22-02-fresh.git")
            .await
            .unwrap();
        store
            .set_auto_refresh_secs("fresh-one", Some(60))
            .await
            .unwrap();
        store.mark_auto_refresh_ok("fresh-one").await.unwrap();
        let fresh_before = store
            .last_auto_refresh("fresh-one")
            .await
            .unwrap()
            .expect("stamped by setup");

        // C: was enabled AND due (last NULL) — then DISABLED (criterion 4).
        store
            .seed_vault("off-one", "Off One", &data_dir.join("dummy"))
            .await
            .unwrap();
        store.set_vault_source("off-one", &url).await.unwrap();
        store
            .set_auto_refresh_secs("off-one", Some(60))
            .await
            .unwrap();
        store.set_auto_refresh_secs("off-one", None).await.unwrap();

        // D: enabled AND due (secs=60, last NULL) but NO refreshable source
        // (no source_url, no repos/<slug> clone) → D-03 defensive skip:
        // logged, never written to the error column. If the pre-check ever
        // regressed, refresh_vault would bail "no upstream" and write the
        // error column — detectable here.
        store
            .seed_vault("nosrc-one", "NoSrc One", &data_dir.join("dummy"))
            .await
            .unwrap();
        store
            .set_auto_refresh_secs("nosrc-one", Some(60))
            .await
            .unwrap();

        let n = auto_refresh_tick(&store, &data_dir).await;
        assert_eq!(
            n, 0,
            "nothing is due: disabled + fresh + source-less vaults only"
        );
        // A: no column writes.
        assert!(
            store.last_auto_refresh("dis-one").await.unwrap().is_none(),
            "never-opted-in vault must not be stamped"
        );
        assert!(
            store
                .last_auto_refresh_error("dis-one")
                .await
                .unwrap()
                .is_none(),
            "A: no error written"
        );
        // B: stamp unchanged, no error.
        assert_eq!(
            store.last_auto_refresh("fresh-one").await.unwrap().unwrap(),
            fresh_before,
            "fresh vault must not be re-stamped"
        );
        assert!(
            store
                .last_auto_refresh_error("fresh-one")
                .await
                .unwrap()
                .is_none(),
            "B: no error written"
        );
        // C: disabling removed it from the due query.
        assert!(
            store.last_auto_refresh("off-one").await.unwrap().is_none(),
            "disabled vault must not be stamped"
        );
        assert!(
            store
                .last_auto_refresh_error("off-one")
                .await
                .unwrap()
                .is_none(),
            "C: no error written"
        );
        // D: due but source-less → skipped with NO column writes (D-03).
        assert!(
            store
                .last_auto_refresh("nosrc-one")
                .await
                .unwrap()
                .is_none(),
            "D: source-less vault must not be stamped"
        );
        assert!(
            store
                .last_auto_refresh_error("nosrc-one")
                .await
                .unwrap()
                .is_none(),
            "D: source-less vault must never hit the error column"
        );
    }

    /// D-01 (checker W5): the global loop's skip decision is a pure
    /// predicate — only opted-in vaults (Some(s) with s > 0) are skipped.
    #[test]
    fn global_loop_skips_predicate() {
        assert!(!global_loop_skips(None));
        assert!(!global_loop_skips(Some(0)));
        assert!(!global_loop_skips(Some(-1)));
        assert!(global_loop_skips(Some(60)));
        assert!(global_loop_skips(Some(3600)));
    }

    #[tokio::test]
    async fn webdav_put_records_change() {
        // D-02: one event per PUT for the single written path — added on first
        // write, modified on rewrite; the 201 response never depends on it.
        let (app, state) = test_router().await;
        let src = seed_wiki_vault_named(&state, "wikidav-chg").await;
        let res = dav_request(
            app.clone(),
            "PUT",
            "/webdav/wikidav-chg/concepts/new.md",
            basic("admin@example.com", "test-pass-9f3a"),
            Some("---\ntitle: New Page\ntype: concept\n---\n\nFresh.\n"),
        )
        .await;
        assert_eq!(res.status(), StatusCode::CREATED);
        // The record is spawned fire-and-forget: poll briefly.
        let mut rows = Vec::new();
        for _ in 0..50 {
            rows = state
                .store
                .recent_vault_changes("wikidav-chg", 5, 30, 90)
                .await
                .unwrap();
            if !rows.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(rows.len(), 1, "one event per PUT");
        assert_eq!(
            (rows[0].2.as_str(), rows[0].3.as_str()),
            ("added", "concepts/new.md")
        );
        let first_event = rows[0].0.clone();
        // Same path again → modified, its own event_id.
        let res = dav_request(
            app,
            "PUT",
            "/webdav/wikidav-chg/concepts/new.md",
            basic("admin@example.com", "test-pass-9f3a"),
            Some("---\ntitle: New Page\ntype: concept\n---\n\nTwice.\n"),
        )
        .await;
        assert_eq!(res.status(), StatusCode::CREATED);
        let mut rows2 = Vec::new();
        for _ in 0..50 {
            rows2 = state
                .store
                .recent_vault_changes("wikidav-chg", 5, 30, 90)
                .await
                .unwrap();
            if rows2.len() >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(rows2.len(), 2);
        assert_eq!(
            (rows2[0].2.as_str(), rows2[0].3.as_str()),
            ("modified", "concepts/new.md"),
            "newest row first"
        );
        assert_ne!(rows2[0].0, first_event, "each PUT gets its own event_id");
        std::fs::remove_dir_all(&src).ok();
    }

    #[tokio::test]
    async fn the_upstream_url_is_recovered_from_the_git_remote() {
        // A vault loaded BEFORE the source URL was recorded has an empty
        // source_url; the refresh recovers it from the clone's git remote.
        let url = wiki_repo("remote-url");
        let root = std::env::temp_dir().join("morinet-wikirepo-remote-url");
        let clone = std::env::temp_dir().join("morinet-clone-remote-url");
        let _ = std::fs::remove_dir_all(&clone);
        let out = std::process::Command::new("git")
            .args(["clone", "-q", &url, clone.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(out.status.success(), "clone failed: {out:?}");
        let found = git_remote_url(&clone).expect("remote url");
        assert!(
            found.contains("morinet-wikirepo-remote-url"),
            "remote url points at the repo: {found}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn vault_name_is_derived_from_the_repo_url() {
        // UX (2026-10-21): the "Name" field defaults to the repository
        // directory name (the last path segment of the GitHub URL), and the
        // user can still rename it before loading.
        assert_eq!(
            repo_name_from_url("https://github.com/lejeunecedric/B3Wiki"),
            "B3Wiki"
        );
        assert_eq!(
            repo_name_from_url("https://github.com/lejeunecedric/B3Wiki/"),
            "B3Wiki"
        );
        assert_eq!(
            repo_name_from_url("https://github.com/lejeunecedric/B3Wiki.git"),
            "B3Wiki"
        );
        assert_eq!(
            repo_name_from_url("https://gitlab.com/grp/sub/proj"),
            "proj"
        );
        assert_eq!(repo_name_from_url(""), "");
        assert_eq!(repo_name_from_url("not a url"), "");
    }

    #[tokio::test]
    async fn the_load_form_prefills_the_name_from_the_url() {
        // The index ships a tiny inline script: typing/pasting a URL fills the
        // name field (unless the user already typed one).
        let (app, _) = test_router().await;
        let cookie = admin_cookie(&app).await;
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        let res = req(app, "GET", "/", headers, None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("morinet-autofill-name"),
            "autofill script present"
        );
        assert!(text.contains("input[name=\"url\"]"), "url field present");
    }

    // ---------- Phase 9 nav shell: shared header + account menu ----------

    #[tokio::test]
    async fn the_account_menu_shows_name_email_and_logout() {
        // REQ-NAV-002: the shared header carries the account menu — display
        // name (editable), email and a logout button.
        let (app, state) = test_router().await;
        state
            .store
            .set_display_name("admin@example.com", "Cédric")
            .await
            .unwrap();
        let cookie = admin_cookie(&app).await;
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        let res = req(app.clone(), "GET", "/", headers, None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("Cédric"), "display name shown: {text}");
        assert!(text.contains("admin@example.com"), "email shown: {text}");
        assert!(
            text.contains("href=\"/account\""),
            "account page link: {text}"
        );
        assert!(text.contains("action=\"/logout\""), "logout button: {text}");
        // The rename form lives on the account page, not in the dropdown.
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        let res = req(app.clone(), "GET", "/account", headers, None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("action=\"/account/name\""),
            "rename form on /account: {text}"
        );
    }

    #[tokio::test]
    async fn a_user_renames_themselves_from_the_account_menu() {
        let (app, state) = test_router().await;
        let cookie = admin_cookie(&app).await;
        let mut headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let res = req(
            app.clone(),
            "POST",
            "/account/name",
            headers.clone(),
            Some(Body::from("name=Alice")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            state
                .store
                .display_name_for("admin@example.com")
                .await
                .unwrap()
                .as_deref(),
            Some("Alice")
        );
        let res = req(app, "GET", "/", headers, None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("Alice"));
    }

    #[tokio::test]
    async fn the_admin_menu_only_appears_for_admins() {
        // REQ-NAV-004: the admin menu is rendered ONLY for role=admin.
        let (app, state) = test_router().await;
        state
            .store
            .create_user("reader@x.fr", "pw", "reader")
            .await
            .unwrap();
        let cookie = login_as(&app, "reader@x.fr", "pw").await;
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        let res = req(app.clone(), "GET", "/", headers.clone(), None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            !text.contains("href=\"/admin\""),
            "no admin entry for a reader: {text}"
        );
        let cookie = admin_cookie(&app).await;
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        let res = req(app, "GET", "/", headers, None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        // The admin entry is a single link — the section links live in the tab
        // bar on admin pages (no duplicated nav lists).
        assert!(
            text.contains("href=\"/admin\""),
            "admin entry for an admin: {text}"
        );
    }

    // ---------- Phase 7: server-side directory picker (REQ-UX-001) ----------

    #[tokio::test]
    async fn the_vaults_page_carries_the_directory_picker() {
        // REQ-UX-001: adding a local vault no longer requires typing a server
        // path — the picker lists the allowed root and fills the form.
        let (app, _) = test_router().await;
        let cookie = admin_cookie(&app).await;
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        let res = req(app.clone(), "GET", "/admin/vaults", headers.clone(), None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("id=\"dir-picker\""), "picker dialog: {text}");
        assert!(text.contains("openPicker()"), "browse button wired: {text}");
        // And the listing API answers for the admin.
        let res = req(app, "GET", "/admin/browse?path=/", headers, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("\"dirs\""), "json listing: {text}");
        assert!(text.contains("\"current\""), "json current path: {text}");
        assert!(text.contains("\"abs\""), "json absolute path: {text}");
    }

    #[tokio::test]
    async fn loading_a_vault_requires_a_session() {
        let (app, _) = test_router().await;
        let res = req(
            app,
            "POST",
            "/vaults/create",
            login_headers(),
            Some(Body::from("name=X&url=file:///nope")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers().get("location").unwrap(), "/login");
    }

    #[tokio::test]
    async fn loading_a_vault_is_refused_when_the_quota_is_reached() {
        // REQ-VLT-008: the quota is checked BEFORE anything is cloned — a
        // "limit reached" answer never touches the network (the URL below is
        // garbage; a clone attempt would say "sync/build failed" instead).
        let (app, state) = test_router().await;
        state
            .store
            .create_user("demo@x.fr", "pw", "reader")
            .await
            .unwrap();
        let g = state.store.create_group("free").await.unwrap();
        state.store.set_group_limit(g, Some(0)).await.unwrap();
        state.store.add_group_member(g, "demo@x.fr").await.unwrap();
        let cookie = login_as(&app, "demo@x.fr", "pw").await;
        let mut headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let res = req(
            app,
            "POST",
            "/vaults/create",
            headers,
            Some(Body::from("name=B3Wiki&url=file:///does-not-exist")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("limit reached"), "quota message: {text}");
        assert!(!text.contains("sync/build"), "must not have cloned: {text}");
    }

    #[tokio::test]
    async fn loading_a_vault_registers_a_personal_vault() {
        // REQ-VLT-005: a signed-in user loads a GitHub-style vault into their
        // personal space; it lands in "My vaults" and counts against the quota.
        let (app, state) = test_router().await;
        state
            .store
            .create_user("demo@x.fr", "pw", "reader")
            .await
            .unwrap();
        let g = state.store.create_group("free").await.unwrap();
        state.store.set_group_limit(g, Some(2)).await.unwrap();
        state.store.add_group_member(g, "demo@x.fr").await.unwrap();
        let url = wiki_repo("load-ok");
        let cookie = login_as(&app, "demo@x.fr", "pw").await;
        let mut headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/create",
            headers.clone(),
            Some(Body::from(format!("name=B3Wiki&url={url}"))),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers().get("location").unwrap(), "/vault/b3wiki/");
        assert_eq!(
            state
                .store
                .count_personal_vaults("demo@x.fr")
                .await
                .unwrap(),
            1
        );
        // The loaded vault appears in the user's index.
        let res = req(app, "GET", "/", headers, None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("B3Wiki"),
            "index lists the loaded vault: {text}"
        );
    }

    #[tokio::test]
    async fn admin_can_set_a_group_quota_from_the_ui() {
        // REQ-GRP-005: the admin groups page edits the quota — a number pins it,
        // an empty input restores unlimited, garbage is refused (pitfall #14:
        // asserted at the route level, not just the store).
        let (app, _) = test_router().await;
        let cookie = admin_cookie(&app).await;
        let mut headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );

        // Create a group, then find its id in the form actions of the page.
        let res = req(
            app.clone(),
            "POST",
            "/admin/groups/create",
            headers.clone(),
            Some(Body::from("name=free")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let res = req(app.clone(), "GET", "/admin/groups", headers.clone(), None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let html = String::from_utf8_lossy(&body);
        assert!(
            html.contains("quota: unlimited"),
            "fresh group is unlimited: {html}"
        );
        let gid = html
            .split("/admin/groups/")
            .filter_map(|chunk| chunk.split('/').next().unwrap().parse::<i64>().ok())
            .next()
            .expect("a group id in the page");

        // Pin the quota at 5.
        let res = req(
            app.clone(),
            "POST",
            &format!("/admin/groups/{gid}/limit"),
            headers.clone(),
            Some(Body::from("limit=5")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let res = req(app.clone(), "GET", "/admin/groups", headers.clone(), None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        assert!(
            String::from_utf8_lossy(&body).contains("quota: 5 personal vault(s)"),
            "quota shown after set"
        );

        // Garbage is refused.
        let res = req(
            app.clone(),
            "POST",
            &format!("/admin/groups/{gid}/limit"),
            headers.clone(),
            Some(Body::from("limit=abc")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        // Empty restores unlimited.
        let res = req(
            app.clone(),
            "POST",
            &format!("/admin/groups/{gid}/limit"),
            headers.clone(),
            Some(Body::from("limit=")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let res = req(app, "GET", "/admin/groups", headers, None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("quota: unlimited"));
    }

    #[tokio::test]
    async fn admin_can_switch_a_user_role_from_the_ui() {
        // REQ-GRP-007: POST /admin/users/role flips the role and the plan
        // group (demoted users land in `free`), asserted at the route level.
        let (app, _) = test_router().await;
        let cookie = admin_cookie(&app).await;
        let mut headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        // Invite a reader, then demote/switch through the route.
        let res = req(
            app.clone(),
            "POST",
            "/admin/users/invite",
            headers.clone(),
            Some(Body::from("email=demo%40example.com&role=reader")),
        )
        .await;
        // No SMTP in tests → the temp-password flow answers 200 with the
        // one-time password page (SMTP would 303 back to the list).
        assert!(res.status().is_success() || res.status() == StatusCode::SEE_OTHER);
        let res = req(
            app.clone(),
            "POST",
            "/admin/users/role",
            headers.clone(),
            Some(Body::from("email=demo%40example.com&role=admin")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let res = req(app.clone(), "GET", "/admin/users", headers.clone(), None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("demo@example.com"));
        // Unknown role is refused.
        let res = req(
            app,
            "POST",
            "/admin/users/role",
            headers,
            Some(Body::from("email=demo%40example.com&role=superuser")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn admin_about_shows_version_and_repo() {
        // REQ-ADMIN-007: the About page shows the installed version (from
        // crate::version(), so it tracks every release) + the GitHub repo URL.
        let (app, _) = test_router().await;
        let cookie = admin_cookie(&app).await;
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        let res = req(app, "GET", "/admin/about", headers, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), 8192).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains(&format!("morinet {}", crate::version())),
            "version shown: {text}"
        );
        assert!(
            text.contains("https://github.com/lejeunecedric/MoriNet"),
            "repo shown: {text}"
        );
    }

    #[tokio::test]
    async fn invite_creates_reader_with_temp_password() {
        let (app, state) = test_router().await;
        let cookie = admin_cookie(&app).await;

        let res = req(
            app,
            "POST",
            "/admin/users/invite",
            {
                let mut h = login_headers();
                h.insert(COOKIE, cookie.parse().unwrap());
                h
            },
            Some(Body::from("email=newbie@example.com&role=reader")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), 8192).await.unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("newbie@example.com"), "confirmation: {body}");
        assert!(
            body.contains("Temporary password"),
            "temp password shown once"
        );

        // The user exists with role=reader and can log in with the temp password.
        let user = state
            .store
            .verify_login("newbie@example.com", "pw")
            .await
            .unwrap();
        assert!(user.is_none(), "placeholder pw must not work");

        // Extract the temp password from the page and verify it works.
        let start = body.find("<code>").unwrap() + 6;
        let end = body[start..].find("</code>").unwrap() + start;
        let temp_password = body[start..end].to_string();
        let user = state
            .store
            .verify_login("newbie@example.com", &temp_password)
            .await
            .unwrap()
            .expect("temp password verifies");
        assert_eq!(user.role, "reader");
    }

    #[tokio::test]
    async fn admin_assigns_a_group_read_on_a_vault() {
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "admin-assigns-a-group-read-on-a-vault").await;
        state
            .store
            .create_user("reader@example.com", "Read!pw123", "reader")
            .await
            .unwrap();
        let cookie = admin_cookie(&app).await;

        // Before any assignment the reader is refused on the WebDAV surface.
        assert_eq!(
            state
                .store
                .access_for("reader@example.com", "dav")
                .await
                .unwrap(),
            crate::store::Access::None
        );

        // Create a group, put the reader in it, grant it 'read'.
        let gid = state.store.create_group("Readers").await.unwrap();
        state
            .store
            .add_group_member(gid, "reader@example.com")
            .await
            .unwrap();
        let res = req(
            app.clone(),
            "POST",
            "/admin/vaults/dav/groups",
            {
                let mut h = login_headers();
                h.insert(COOKIE, cookie.parse().unwrap());
                h
            },
            Some(Body::from(format!("group_id={gid}&role=read"))),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER, "assignment redirects");
        assert_eq!(
            state
                .store
                .access_for("reader@example.com", "dav")
                .await
                .unwrap(),
            crate::store::Access::Read,
            "the group grant now grants access"
        );

        // Revoke it.
        let res = req(
            app,
            "POST",
            "/admin/vaults/dav/groups",
            {
                let mut h = login_headers();
                h.insert(COOKIE, cookie.parse().unwrap());
                h
            },
            Some(Body::from(format!("group_id={gid}&role=none"))),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            state
                .store
                .access_for("reader@example.com", "dav")
                .await
                .unwrap(),
            crate::store::Access::None,
            "revoked immediately"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- Phase 5: invitation + reset over HTTP ----------

    /// Extract the `/invite/{token}` token from a captured invitation email.
    fn invite_token_from(mail: &crate::email::Email) -> String {
        let marker = "/invite/";
        let start = mail.body_html.find(marker).expect("invite link in body") + marker.len();
        let end = mail.body_html[start..]
            .find(['"', '<'])
            .expect("token ends at quote/tag");
        mail.body_html[start..start + end].to_string()
    }

    fn reset_token_from(mail: &crate::email::Email) -> String {
        let marker = "/reset/";
        let start = mail.body_html.find(marker).expect("reset link in body") + marker.len();
        let end = mail.body_html[start..]
            .find(['"', '<'])
            .expect("token ends at quote/tag");
        mail.body_html[start..start + end].to_string()
    }

    fn email_cfg() -> RuntimeConfig {
        RuntimeConfig {
            smtp: smtp_cfg(),
            oidc: None,
            ..test_config()
        }
    }

    #[tokio::test]
    async fn admin_invite_emails_a_link_instead_of_creating_the_user() {
        let (app, state, sender) = test_router_with_email(email_cfg()).await;
        let cookie = admin_cookie(&app).await;

        let res = req(
            app,
            "POST",
            "/admin/users/invite",
            {
                let mut h = login_headers();
                h.insert(COOKIE, cookie.parse().unwrap());
                h
            },
            Some(Body::from("email=newcomer@example.com&role=reader")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), 8192).await.unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("Invitation email sent"), "page: {body}");
        assert!(
            !body.contains("Temporary password"),
            "no temp password when SMTP is on: {body}"
        );

        // Exactly one email, addressed correctly, carrying a link.
        assert_eq!(sender.count(), 1);
        let mail = sender.only();
        assert_eq!(mail.to, "newcomer@example.com");
        assert!(mail.body_html.contains("/invite/"));

        // The user does NOT exist yet — only after they set a password.
        assert!(
            state
                .store
                .role_for("newcomer@example.com")
                .await
                .unwrap()
                .is_none(),
            "no account before acceptance"
        );
    }

    #[tokio::test]
    async fn invite_link_creates_the_account_on_submit() {
        let (app, state, sender) = test_router_with_email(email_cfg()).await;
        let cookie = admin_cookie(&app).await;
        req(
            app.clone(),
            "POST",
            "/admin/users/invite",
            {
                let mut h = login_headers();
                h.insert(COOKIE, cookie.parse().unwrap());
                h
            },
            Some(Body::from("email=newcomer@example.com&role=reader")),
        )
        .await;
        let token = invite_token_from(&sender.only());

        // GET the invite page: it shows the login + role.
        let res = req(
            app.clone(),
            "GET",
            &format!("/invite/{token}"),
            HeaderMap::new(),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let page = to_bytes(res.into_body(), 8192).await.unwrap();
        let page = String::from_utf8_lossy(&page);
        assert!(page.contains("newcomer@example.com"), "invite page: {page}");
        assert!(page.contains("reader"));

        // POST the chosen password (tampered email field must be ignored).
        let res = req(
            app.clone(),
            "POST",
            &format!("/invite/{token}"),
            login_headers(),
            Some(Body::from("email=attacker%40evil.fr&password=Ch0osen!pw")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let page = to_bytes(res.into_body(), 8192).await.unwrap();
        assert!(String::from_utf8_lossy(&page).contains("Welcome to MoriNet"));

        // Account exists with the INVITED email and role (not the tampered one).
        let users = state.store.list_users().await.unwrap();
        assert!(
            users
                .iter()
                .any(|u| u.email == "newcomer@example.com" && u.role == "reader"),
            "invited identity created"
        );
        assert!(!users.iter().any(|u| u.email == "attacker@evil.fr"));
        // Chosen password works.
        assert!(state
            .store
            .verify_login("newcomer@example.com", "Ch0osen!pw")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn invite_link_is_single_use() {
        let (app, state, sender) = test_router_with_email(email_cfg()).await;
        let cookie = admin_cookie(&app).await;
        req(
            app.clone(),
            "POST",
            "/admin/users/invite",
            {
                let mut h = login_headers();
                h.insert(COOKIE, cookie.parse().unwrap());
                h
            },
            Some(Body::from("email=newcomer@example.com&role=reader")),
        )
        .await;
        let token = invite_token_from(&sender.only());

        let ok = req(
            app.clone(),
            "POST",
            &format!("/invite/{token}"),
            login_headers(),
            Some(Body::from(
                "email=newcomer%40example.com&password=First!pw1",
            )),
        )
        .await;
        assert_eq!(ok.status(), StatusCode::OK);
        // Replay refused.
        let replay = req(
            app.clone(),
            "POST",
            &format!("/invite/{token}"),
            login_headers(),
            Some(Body::from(
                "email=newcomer%40example.com&password=Other!pw2",
            )),
        )
        .await;
        assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
        // First password stands.
        assert!(state
            .store
            .verify_login("newcomer@example.com", "First!pw1")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn invalid_invite_link_shows_error_page() {
        let (app, _state, _sender) = test_router_with_email(email_cfg()).await;
        let res = req(
            app,
            "GET",
            "/invite/not-a-real-token",
            HeaderMap::new(),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let page = to_bytes(res.into_body(), 8192).await.unwrap();
        assert!(String::from_utf8_lossy(&page).contains("invalid"));
    }

    #[tokio::test]
    async fn password_reset_flow_emails_link_and_updates_password() {
        let (app, state, sender) = test_router_with_email(email_cfg()).await;
        // A reader account to reset.
        state
            .store
            .create_user("reader@example.com", "Old!pw123", "reader")
            .await
            .unwrap();

        // Request the reset.
        let res = req(
            app.clone(),
            "POST",
            "/reset",
            login_headers(),
            Some(Body::from("email=reader%40example.com")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(sender.count(), 1);
        let mail = sender.only();
        assert_eq!(mail.to, "reader@example.com");
        assert!(mail.body_html.contains("/reset/"));
        let token = reset_token_from(&mail);

        // GET reset page, then submit a new password.
        let res = req(
            app.clone(),
            "GET",
            &format!("/reset/{token}"),
            HeaderMap::new(),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let res = req(
            app.clone(),
            "POST",
            &format!("/reset/{token}"),
            login_headers(),
            Some(Body::from("password=Fresh!pw456")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);

        // New password works, old one is dead.
        assert!(state
            .store
            .verify_login("reader@example.com", "Fresh!pw456")
            .await
            .unwrap()
            .is_some());
        assert!(state
            .store
            .verify_login("reader@example.com", "Old!pw123")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn reset_for_unknown_login_is_silent_and_sends_nothing() {
        let (app, _state, sender) = test_router_with_email(email_cfg()).await;
        let res = req(
            app,
            "POST",
            "/reset",
            login_headers(),
            Some(Body::from("email=ghost%40example.com")),
        )
        .await;
        // Same answer as a valid login — no enumeration.
        assert_eq!(res.status(), StatusCode::OK);
        let page = to_bytes(res.into_body(), 8192).await.unwrap();
        assert!(String::from_utf8_lossy(&page).contains("If that account exists"));
        assert_eq!(sender.count(), 0, "no email for an unknown login");
    }

    #[tokio::test]
    async fn reset_rejects_short_password() {
        let (app, state, sender) = test_router_with_email(email_cfg()).await;
        state
            .store
            .create_user("reader@example.com", "Old!pw123", "reader")
            .await
            .unwrap();
        req(
            app.clone(),
            "POST",
            "/reset",
            login_headers(),
            Some(Body::from("email=reader%40example.com")),
        )
        .await;
        let token = reset_token_from(&sender.only());
        let res = req(
            app,
            "POST",
            &format!("/reset/{token}"),
            login_headers(),
            Some(Body::from("password=short")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        // Token was NOT consumed by the rejected attempt.
        assert!(state
            .store
            .validate_reset_token(&token_hash(&token))
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn invite_accept_rejects_short_password() {
        let (app, state, sender) = test_router_with_email(email_cfg()).await;
        let cookie = admin_cookie(&app).await;
        req(
            app.clone(),
            "POST",
            "/admin/users/invite",
            {
                let mut h = login_headers();
                h.insert(COOKIE, cookie.parse().unwrap());
                h
            },
            Some(Body::from("email=newcomer@example.com&role=reader")),
        )
        .await;
        let token = invite_token_from(&sender.only());
        let res = req(
            app,
            "POST",
            &format!("/invite/{token}"),
            login_headers(),
            Some(Body::from("email=newcomer%40example.com&password=short")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        // No account created, token still live.
        assert!(state
            .store
            .validate_invitation(&token_hash(&token))
            .await
            .unwrap()
            .is_some());
    }

    // ---------- Phase 6: WebDAV ----------

    fn basic(user: &str, pass: &str) -> HeaderMap {
        let raw = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        HeaderMap::from_iter([(
            axum::http::header::AUTHORIZATION,
            format!("Basic {raw}").parse().unwrap(),
        )])
    }

    /// A vault whose stored path is `<src>/book`, with real mdbook sources.
    ///
    /// `name` must be unique per test: cargo runs them in parallel and a shared
    /// fixture path lets one test delete another's directory.
    async fn seed_dav_vault_named(state: &SharedState, name: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("morinet-dav-vault-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("book.toml"), "[book]\ntitle = \"T\"\n").unwrap();
        std::fs::write(root.join("src").join("SUMMARY.md"), "# Summary\n").unwrap();
        std::fs::write(root.join("src").join("note.md"), "# Note\n\nhello\n").unwrap();
        std::fs::create_dir_all(root.join("book")).unwrap();
        std::fs::write(root.join("book").join("index.html"), "<html>built</html>").unwrap();
        state
            .store
            .seed_vault("dav", "DAV vault", &root.join("book"))
            .await
            .unwrap();
        root
    }

    /// llm-wiki vault source (bare `[[wikilinks]]` + frontmatter, no book.toml).
    /// Stored path is the generated `<src>/.morinet-build/book` layout (D2).
    async fn seed_wiki_vault_named(state: &SharedState, slug: &str) -> std::path::PathBuf {
        let src = std::env::temp_dir().join(format!("morinet-dav-wiki-{slug}"));
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir_all(src.join("concepts")).unwrap();
        std::fs::write(
            src.join("index.md"),
            "---\ntitle: Home\n---\n\n# Home\n\nSee [[z]].\n",
        )
        .unwrap();
        std::fs::write(
            src.join("concepts/z.md"),
            "---\ntitle: Z\ntype: concept\n---\n\nZ page.\n",
        )
        .unwrap();
        let build = src.join(".morinet-build");
        std::fs::create_dir_all(build.join("book")).unwrap();
        std::fs::write(build.join("book").join("index.html"), "<html>wiki</html>").unwrap();
        state
            .store
            .seed_vault(slug, "Wiki vault", &build.join("book"))
            .await
            .unwrap();
        src
    }

    async fn dav_request(
        app: Router,
        method: &str,
        uri: &str,
        auth: HeaderMap,
        body: Option<&str>,
    ) -> Response {
        let b = Body::from(body.unwrap_or("").to_string());
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("Depth", "1");
        for (k, v) in auth.iter() {
            builder = builder.header(k, v);
        }
        app.oneshot(builder.body(b).unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn webdav_requires_authentication() {
        let (app, state) = test_router().await;
        seed_dav_vault_named(&state, "webdav-requires-authentication").await;
        let res = dav_request(app, "PROPFIND", "/webdav/dav", HeaderMap::new(), None).await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        let challenge = res
            .headers()
            .get(axum::http::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            challenge.starts_with("Basic realm="),
            "challenge: {challenge}"
        );
    }

    #[tokio::test]
    async fn webdav_rejects_bad_credentials() {
        let (app, state) = test_router().await;
        seed_dav_vault_named(&state, "webdav-rejects-bad-credentials").await;
        let res = dav_request(
            app,
            "PROPFIND",
            "/webdav/dav",
            basic("admin@example.com", "wrong"),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn propfind_lists_the_vault_source_depth1() {
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "propfind-lists-the-vault-source-depth1").await;
        let res = dav_request(
            app,
            "PROPFIND",
            "/webdav/dav",
            basic("admin@example.com", "test-pass-9f3a"),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::MULTI_STATUS);
        let body = to_bytes(res.into_body(), 16384).await.unwrap();
        let xml = String::from_utf8_lossy(&body);
        assert!(xml.contains("<D:multistatus"), "xml body: {xml}");
        assert!(xml.contains("src/"), "src dir listed: {xml}");
        assert!(xml.contains("book.toml"), "book.toml listed: {xml}");
        // The compiled book/ must NOT be the exposed surface.
        assert!(
            !xml.contains("/book/index.html"),
            "built files not served: {xml}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn propfind_depth0_returns_only_the_collection() {
        let (app, state) = test_router().await;
        seed_dav_vault_named(&state, "propfind-depth0-returns-only-the-collection").await;
        // No Depth header at all => depth 0 (RFC 4918 default).
        let mut b = Request::builder().method("PROPFIND").uri("/webdav/dav");
        for (k, v) in basic("admin@example.com", "test-pass-9f3a").iter() {
            b = b.header(k, v);
        }
        let res = app.oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::MULTI_STATUS);
        let body = to_bytes(res.into_body(), 16384).await.unwrap();
        let xml = String::from_utf8_lossy(&body);
        assert!(!xml.contains("book.toml"), "depth 0 hides children: {xml}");
        assert!(
            xml.contains("<D:collection/>"),
            "the collection itself is returned"
        );
    }

    #[tokio::test]
    async fn webdav_get_returns_raw_markdown() {
        let (app, state) = test_router().await;
        seed_dav_vault_named(&state, "webdav-get-returns-raw-markdown").await;
        let res = dav_request(
            app,
            "GET",
            "/webdav/dav/src/note.md",
            basic("admin@example.com", "test-pass-9f3a"),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let ct = res
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(ct.contains("markdown"), "content-type: {ct}");
        let body = to_bytes(res.into_body(), 8192).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("hello"));
    }

    #[tokio::test]
    async fn get_returns_strong_etag() {
        // CONF-01: GET on a WebDAV file carries ETag: "<sha256-hex>" of the
        // raw source bytes (never mtime, never weak).
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "get-returns-strong-etag").await;
        let res = dav_request(
            app,
            "GET",
            "/webdav/dav/src/note.md",
            basic("admin@example.com", "test-pass-9f3a"),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let etag = res
            .headers()
            .get(axum::http::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        // ^"[0-9a-f]{64}"$
        let hex_body = etag
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or_default();
        assert_eq!(hex_body.len(), 64, "quoted 64-hex sha256 expected: {etag}");
        assert!(
            hex_body
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "lowercase hex only: {etag}"
        );
        let content = std::fs::read(root.join("src/note.md")).unwrap();
        assert_eq!(
            etag,
            webdav::etag_of(&content),
            "ETag must hash the raw source bytes"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn propfind_includes_getetag_for_files_only() {
        // CONF-01: PROPFIND Depth:1 exposes <D:getetag> per file, none on
        // collections.
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "propfind-getetag-files-only").await;
        let res = dav_request(
            app,
            "PROPFIND",
            "/webdav/dav",
            basic("admin@example.com", "test-pass-9f3a"),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::MULTI_STATUS);
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let xml = String::from_utf8_lossy(&body).to_string();
        let mut saw_file = false;
        let mut saw_dir = false;
        for chunk in xml.split("<D:response>") {
            if chunk.contains("book.toml") {
                saw_file = true;
                assert!(
                    chunk.contains("<D:getetag>"),
                    "file entry needs getetag: {chunk}"
                );
                let content = std::fs::read(root.join("book.toml")).unwrap();
                assert!(
                    chunk.contains(&format!(
                        "<D:getetag>{}</D:getetag>",
                        webdav::etag_of(&content)
                    )),
                    "getetag must equal sha256 of the file bytes: {chunk}"
                );
            }
            if chunk.contains("<D:collection/>") {
                saw_dir = true;
                assert!(
                    !chunk.contains("<D:getetag>"),
                    "collection must not carry getetag: {chunk}"
                );
            }
        }
        assert!(
            saw_file && saw_dir,
            "expected file + collection entries: {xml}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn write_source_atomic_roundtrip() {
        // ROADMAP criterion 7 (C3/C5): the shared "write source file" helper
        // writes via a sibling temp file + atomic rename, returns the quoted
        // ETag of the bytes written, and leaves no temp files behind.
        let dir =
            std::env::temp_dir().join(format!("morinet-atomic-{}-roundtrip", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("note.md");
        let bytes = b"# Note\n\natomic\n";
        let etag = webdav::write_source_atomic(&target, bytes).await.unwrap();
        assert_eq!(
            etag,
            webdav::etag_of(bytes),
            "returns hash of written bytes"
        );
        assert_eq!(std::fs::read(&target).unwrap(), bytes);
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        // Overwrite path: rename onto an existing file also works.
        let bytes2 = b"# Note\n\nrewritten\n";
        let etag2 = webdav::write_source_atomic(&target, bytes2).await.unwrap();
        assert_eq!(etag2, webdav::etag_of(bytes2));
        assert_eq!(std::fs::read(&target).unwrap(), bytes2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn webdav_rejects_path_traversal() {
        let (app, state) = test_router().await;
        seed_dav_vault_named(&state, "webdav-rejects-path-traversal").await;
        for uri in [
            "/webdav/dav/../../etc/passwd",
            "/webdav/dav/src/../../../etc/passwd",
        ] {
            let res = dav_request(
                app.clone(),
                "GET",
                uri,
                basic("admin@example.com", "test-pass-9f3a"),
                None,
            )
            .await;
            assert!(
                res.status() == StatusCode::BAD_REQUEST || res.status() == StatusCode::NOT_FOUND,
                "traversal {uri} must not succeed, got {}",
                res.status()
            );
        }
    }

    #[tokio::test]
    async fn reader_without_acl_is_denied_on_webdav() {
        let (app, state) = test_router().await;
        seed_dav_vault_named(&state, "reader-without-acl-is-denied-on-webdav").await;
        state
            .store
            .create_user("reader@example.com", "Read!pw123", "reader")
            .await
            .unwrap();
        let res = dav_request(
            app,
            "PROPFIND",
            "/webdav/dav",
            basic("reader@example.com", "Read!pw123"),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "no ACL, no access");
    }

    #[tokio::test]
    async fn reader_put_is_forbidden_even_with_acl() {
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "reader-put-is-forbidden-even-with-acl").await;
        state
            .store
            .create_user("reader@example.com", "Read!pw123", "reader")
            .await
            .unwrap();
        state
            .store
            .grant_acl("reader@example.com", "dav")
            .await
            .unwrap();
        let res = dav_request(
            app,
            "PUT",
            "/webdav/dav/src/evil.md",
            basic("reader@example.com", "Read!pw123"),
            Some("pwned"),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "readers never write");
        assert!(!root.join("src/evil.md").exists(), "no file written");
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn admin_put_writes_the_source_file() {
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "admin-put-writes-the-source-file").await;
        let res = dav_request(
            app,
            "PUT",
            "/webdav/dav/src/new-note.md",
            basic("admin@example.com", "test-pass-9f3a"),
            Some("# Fresh note\n\nwritten over webdav\n"),
        )
        .await;
        assert_eq!(res.status(), StatusCode::CREATED);
        let written = std::fs::read_to_string(root.join("src/new-note.md")).expect("file written");
        assert!(
            written.contains("written over webdav"),
            "content: {written}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// PUT with extra precondition headers (Phase 15 conditional writes).
    async fn dav_put(app: Router, uri: &str, body: &str, extra: &[(&str, &str)]) -> Response {
        let auth = basic("admin@example.com", "test-pass-9f3a");
        let mut builder = Request::builder().method("PUT").uri(uri);
        for (k, v) in auth.iter() {
            builder = builder.header(k, v.clone());
        }
        for (k, v) in extra {
            builder = builder.header(*k, *v);
        }
        app.oneshot(builder.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn put_if_match_mismatch_412_names_current_etag() {
        // CONF-02: stale If-Match → 412, nothing written, no rebuild, no
        // vault_changes row; the body names the current ETag.
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "if-match-mismatch").await;
        let bytes = std::fs::read(root.join("src/note.md")).unwrap();
        let cur = webdav::etag_of(&bytes);
        let before = state
            .store
            .vault_changes_for_path("dav", "src/note.md", 100)
            .await
            .unwrap()
            .len();
        let res = dav_put(
            app,
            "/webdav/dav/src/note.md",
            "clobbered\n",
            &[("if-match", "\"deadbeef\"")],
        )
        .await;
        assert_eq!(res.status(), StatusCode::PRECONDITION_FAILED);
        let body = body_text(res).await;
        assert!(
            body.contains(&cur),
            "412 body must name the current ETag {cur}: {body}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/note.md")).unwrap(),
            "# Note\n\nhello\n",
            "412 must write nothing"
        );
        // Fire-and-forget audit: give any spawned row a chance, then assert none came.
        for _ in 0..5 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let after = state
            .store
            .vault_changes_for_path("dav", "src/note.md", 100)
            .await
            .unwrap()
            .len();
        assert_eq!(after, before, "412 must log no vault_changes row");
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn put_if_match_star_absent_file_412() {
        // RFC 9110 §13.1: `If-Match: *` requires an existing representation.
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "if-match-star-absent").await;
        let res = dav_put(
            app,
            "/webdav/dav/src/ghost.md",
            "never\n",
            &[("if-match", "*")],
        )
        .await;
        assert_eq!(res.status(), StatusCode::PRECONDITION_FAILED);
        assert!(
            !root.join("src/ghost.md").exists(),
            "412 must create no file"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn put_if_match_match_update_returns_200_with_new_etag() {
        // CONF-03: a conditional PUT that passes returns the NEW ETag header.
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "if-match-match").await;
        let cur = webdav::etag_of(&std::fs::read(root.join("src/note.md")).unwrap());
        let new_body = "# Note\n\nupdated\n";
        let res = dav_put(
            app,
            "/webdav/dav/src/note.md",
            new_body,
            &[("if-match", cur.as_str())],
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK, "conditional update → 200");
        let etag = res
            .headers()
            .get("etag")
            .expect("success carries ETag")
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(etag, webdav::etag_of(new_body.as_bytes()));
        assert_eq!(
            std::fs::read_to_string(root.join("src/note.md")).unwrap(),
            new_body
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn put_if_none_match_star_exists_412() {
        // CONF-03: `If-None-Match: *` is create-only — 412 when the file exists.
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "if-none-star-exists").await;
        let res = dav_put(
            app,
            "/webdav/dav/src/note.md",
            "clobbered\n",
            &[("if-none-match", "*")],
        )
        .await;
        assert_eq!(res.status(), StatusCode::PRECONDITION_FAILED);
        assert_eq!(
            std::fs::read_to_string(root.join("src/note.md")).unwrap(),
            "# Note\n\nhello\n",
            "412 must write nothing"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn put_if_none_match_star_absent_creates_201() {
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "if-none-star-absent").await;
        let body = "# Fresh\n\ncreated once\n";
        let res = dav_put(
            app,
            "/webdav/dav/src/fresh-create.md",
            body,
            &[("if-none-match", "*")],
        )
        .await;
        assert_eq!(res.status(), StatusCode::CREATED);
        assert_eq!(
            res.headers()
                .get("etag")
                .expect("success carries ETag")
                .to_str()
                .unwrap(),
            webdav::etag_of(body.as_bytes())
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/fresh-create.md")).unwrap(),
            body
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn put_malformed_if_match_weak_etag_400() {
        // PITFALLS C2: fail closed — a weak validator is Malformed, never
        // silently treated as Absent.
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "malformed-if-match").await;
        let res = dav_put(
            app,
            "/webdav/dav/src/note.md",
            "clobbered\n",
            &[("if-match", "W/\"x\"")],
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            std::fs::read_to_string(root.join("src/note.md")).unwrap(),
            "# Note\n\nhello\n",
            "400 must write nothing"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn put_unconditional_update_still_201_no_etag_required() {
        // CONF-05 regression: no precondition headers → byte-for-byte the
        // pre-phase behavior (201), and the audit row now names the actor.
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "uncond-201").await;
        let res = dav_put(
            app.clone(),
            "/webdav/dav/src/conf05-uncond.md",
            "first\n",
            &[],
        )
        .await;
        assert_eq!(res.status(), StatusCode::CREATED);
        let res = dav_put(app, "/webdav/dav/src/conf05-uncond.md", "second\n", &[]).await;
        assert_eq!(res.status(), StatusCode::CREATED);
        assert_eq!(
            std::fs::read_to_string(root.join("src/conf05-uncond.md")).unwrap(),
            "second\n"
        );
        // D-06: the modified row carries actor + forced via the 15-02 columns.
        // Generous poll: the parallel full suite is slow to schedule the spawn;
        // poll for the modified row itself (added/modified may share a ts).
        let mut row = None;
        for _ in 0..150 {
            let rows = state
                .store
                .vault_changes_for_path("dav", "src/conf05-uncond.md", 5)
                .await
                .unwrap();
            if let Some(r) = rows.into_iter().find(|r| r.1 == "modified") {
                row = Some(r);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let row = row.expect("modified row recorded");
        let (kind, actor, forced) = (row.1.clone(), row.2.clone(), row.4);
        assert_eq!(kind, "modified");
        assert_eq!(actor, "admin@example.com", "D-06 actor = Basic-auth user");
        assert_eq!(forced, 0, "webdav PUT is never forced");
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn webdav_put_on_llm_wiki_vault_reconverts_the_tree() {
        // REQ-OBSFMT-006 at the ROUTE level (pitfall #14): PUT a note on the
        // SOURCE; the generated tree must reflect it — converted page with meta
        // block + SUMMARY regenerated, not just a file on disk.
        let (app, state) = test_router().await;
        let src = seed_wiki_vault_named(&state, "wikidav").await;
        let res = dav_request(
            app,
            "PUT",
            "/webdav/wikidav/concepts/new.md",
            basic("admin@example.com", "test-pass-9f3a"),
            Some("---\ntitle: New Page\ntype: concept\n---\n\nFresh.\n"),
        )
        .await;
        assert_eq!(res.status(), StatusCode::CREATED);
        let gen_src = src.join(".morinet-build").join("src");
        let page = std::fs::read_to_string(gen_src.join("concepts/new.md"))
            .expect("new note converted into the build tree");
        assert!(page.contains("<div class=\"note-meta\">"), "got: {page}");
        let summary = std::fs::read_to_string(gen_src.join("SUMMARY.md")).unwrap();
        assert!(
            summary.contains("[New Page](concepts/new.md)"),
            "SUMMARY regenerated: {summary}"
        );
        std::fs::remove_dir_all(&src).ok();
    }

    #[tokio::test]
    async fn admin_vaults_warn_when_format_matches_neither() {
        // PRD-6: the exact warning string, visible on the admin vaults page.
        let (app, state) = test_router().await;
        let plain = std::env::temp_dir().join("morinet-plain-vault-badge");
        let _ = std::fs::remove_dir_all(&plain);
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("page.html"), "<html></html>").unwrap();
        state
            .store
            .seed_vault("plain", "Plain vault", &plain)
            .await
            .unwrap();
        let cookie = admin_cookie(&app).await;
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        let res = req(app, "GET", "/admin/vaults", headers, None).await;
        let body = to_bytes(res.into_body(), 64 * 1024).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        // The warning sits on the Plain vault row (a bare static dir: neither
        // llm-wiki nor mdBook → D2/PRD-6 flags it).
        let plain_row = text
            .lines()
            .find(|l| l.contains("Plain vault"))
            .expect("plain vault row present");
        assert!(
            plain_row.contains("LLM-Wiki not detected"),
            "expected warning on the plain row, got: {plain_row}"
        );
        assert!(
            plain_row.contains("this vault might not work as expected"),
            "exact PRD-6 wording, got: {plain_row}"
        );
        // The demo fixture is the SAME kind (bare compiled HTML, no sources) →
        // also honestly flagged; a vault WITH real sources must not be.
        assert!(text.contains("LLM-Wiki not detected"));
        std::fs::remove_dir_all(&plain).ok();
    }

    #[tokio::test]
    async fn admin_put_percent_encoded_traversal_is_refused() {
        // Found by a real curl pass: `PUT ..%2fescaped.md` returned 201 and
        // created a literal file named "..%2fescaped.md" in the vault root.
        // The path is now percent-decoded before the traversal check.
        let (app, state) = test_router().await;
        let root =
            seed_dav_vault_named(&state, "admin-put-percent-encoded-traversal-is-refused").await;
        for uri in [
            "/webdav/dav/..%2fescaped.md",
            "/webdav/dav/%2e%2e%2fescaped2.md",
            "/webdav/dav/src/..%2f..%2fescaped3.md",
        ] {
            let res = dav_request(
                app.clone(),
                "PUT",
                uri,
                basic("admin@example.com", "test-pass-9f3a"),
                Some("pwned"),
            )
            .await;
            assert_ne!(
                res.status(),
                StatusCode::CREATED,
                "encoded traversal {uri} refused"
            );
        }
        // Nothing landed anywhere.
        assert!(!root.join("escaped.md").exists());
        assert!(!root.join("escaped2.md").exists());
        assert!(!root.parent().unwrap().join("escaped3.md").exists());
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn admin_put_traversal_is_refused() {
        let (app, state) = test_router().await;
        let root = seed_dav_vault_named(&state, "admin-put-traversal-is-refused").await;
        let res = dav_request(
            app,
            "PUT",
            "/webdav/dav/../escaped.md",
            basic("admin@example.com", "test-pass-9f3a"),
            Some("nope"),
        )
        .await;
        assert_ne!(res.status(), StatusCode::CREATED, "traversal write refused");
        assert!(!root.parent().unwrap().join("escaped.md").exists());
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- Phase 7: directory picker (REQ-UX-001..007) ----------

    /// Build a router whose data_dir is a throwaway tree with subdirs.
    ///
    /// `name` must be unique per test: cargo runs tests in parallel and a
    /// shared fixture path lets one test delete another's directory.
    async fn browse_router_named(name: &str) -> (Router, SharedState, std::path::PathBuf) {
        let root =
            std::env::temp_dir().join(format!("morinet-browse-http-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("vaults/notes/src")).unwrap();
        std::fs::create_dir_all(root.join("repos")).unwrap();
        std::fs::write(root.join("vaults/notes/book.toml"), "[book]").unwrap();

        let mut cfg = test_config();
        cfg.data_dir = root.clone();
        let store = fixture_store().await;
        let state: SharedState = Arc::new(AppState {
            codec: SessionCodec::new(cfg.cookie_secret.clone()),
            cfg,
            store,
            email: Arc::new(InMemorySender::new()),
            vault_locks: std::sync::Mutex::new(std::collections::HashMap::new()),
            api_rate: std::sync::Mutex::new(std::collections::HashMap::new()),
        });
        (
            build_router_with_email(state.cfg.clone(), state.store.clone(), state.email.clone()),
            state,
            root,
        )
    }

    async fn get_json(app: Router, uri: &str, headers: HeaderMap) -> (StatusCode, String) {
        let res = req(app, "GET", uri, headers, None).await;
        let status = res.status();
        let body = to_bytes(res.into_body(), 32768).await.unwrap();
        (status, String::from_utf8_lossy(&body).to_string())
    }

    #[tokio::test]
    async fn browse_requires_admin() {
        let (app, _state, root) = browse_router_named("auth").await;
        // Anonymous -> admin gate rejects.
        let (status, _) = get_json(app.clone(), "/admin/browse", HeaderMap::new()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // A reader is authenticated but not an admin.
        let cookie = reader_cookie(&app, &_state).await;
        let mut h = HeaderMap::new();
        h.insert(COOKIE, cookie.parse().unwrap());
        let (status, _) = get_json(app, "/admin/browse", h).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "readers never browse the fs");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn browse_lists_the_data_root_for_an_admin() {
        let (app, state, root) = browse_router_named("root").await;
        let cookie = admin_cookie(&app).await;
        let mut h = HeaderMap::new();
        h.insert(COOKIE, cookie.parse().unwrap());
        let (status, body) = get_json(app, "/admin/browse", h).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
        assert_eq!(v["current"], "/");
        assert!(v["parent"].is_null(), "root has no parent");
        let names: Vec<&str> = v["dirs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"vaults"), "vaults listed: {body}");
        assert!(names.contains(&"repos"), "repos listed: {body}");
        let _ = state;
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn browse_descends_and_reports_the_parent() {
        let (app, _state, root) = browse_router_named("descend").await;
        let cookie = admin_cookie(&app).await;
        let mut h = HeaderMap::new();
        h.insert(COOKIE, cookie.parse().unwrap());

        let (status, body) =
            get_json(app.clone(), "/admin/browse?path=/vaults/notes", h.clone()).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
        assert_eq!(v["current"], "/vaults/notes");
        assert_eq!(v["parent"], "/vaults");
        let dirs = v["dirs"].as_array().unwrap();
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0]["name"], "src");
        assert_eq!(dirs[0]["path"], "/vaults/notes/src");

        // A directory holding book.toml is flagged as a vault.
        let (_, body) = get_json(app.clone(), "/admin/browse?path=/vaults", h.clone()).await;
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let notes = v["dirs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["name"] == "notes")
            .unwrap();
        assert_eq!(notes["is_vault"], true, "book.toml detected: {body}");

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn browse_refuses_to_escape_the_data_root() {
        let (app, _state, root) = browse_router_named("escape").await;
        let cookie = admin_cookie(&app).await;
        let mut h = HeaderMap::new();
        h.insert(COOKIE, cookie.parse().unwrap());
        for attack in [
            "/../../etc",
            "/vaults/../../../etc",
            "/%2e%2e%2f%2e%2e%2fetc",
            "/..",
        ] {
            let (status, _) = get_json(
                app.clone(),
                &format!("/admin/browse?path={attack}"),
                h.clone(),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "escape {attack} refused");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn browse_reports_a_missing_directory() {
        let (app, _state, root) = browse_router_named("missing").await;
        let cookie = admin_cookie(&app).await;
        let mut h = HeaderMap::new();
        h.insert(COOKIE, cookie.parse().unwrap());
        let (status, body) = get_json(app, "/admin/browse?path=/nope", h).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("no such directory"), "message: {body}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn browse_survives_percent_encoded_query_values() {
        // Regression: a raw request target containing '%' made the server close
        // the connection instead of answering. A legitimate client sending
        // %20 (a folder named "my notes") hit the same path.
        let (app, _state, root) = browse_router_named("pct-query").await;
        // The dir must exist BEFORE the first request so it is listed.
        std::fs::create_dir_all(root.join("my notes/sub")).unwrap();
        let cookie = admin_cookie(&app).await;
        let mut h = HeaderMap::new();
        h.insert(COOKIE, cookie.parse().unwrap());

        let cases = [
            "/admin/browse?path=%2e%2e%2fetc",
            "/admin/browse?path=..%2f..%2fetc",
            "/admin/browse?path=/my%20notes",
            "/admin/browse?path=%2f..%2fetc",
        ];
        for uri in cases {
            let res = req(app.clone(), "GET", uri, h.clone(), None).await;
            assert!(
                res.status().is_success() || res.status().is_client_error(),
                "{uri} must get an HTTP answer, got {}",
                res.status()
            );
        }

        // The escaped folder is reachable, and `current` comes back ENCODED —
        // it is meant to be pasted straight back into ?path=, so it has to be
        // URL-safe. The filesystem lookup used the decoded form.
        let (status, body) = get_json(app, "/admin/browse?path=/my%20notes", h).await;
        assert_eq!(status, StatusCode::OK, "%20 decoded: {body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["current"], "/my%20notes", "current is URL-safe");
        // It really walked INTO the decoded folder: the child shows up and its
        // path is encoded so it can be clicked straight back.
        let dirs = v["dirs"].as_array().unwrap();
        assert_eq!(dirs.len(), 1, "descended into the decoded folder: {body}");
        assert_eq!(dirs[0]["name"], "sub");
        assert_eq!(dirs[0]["path"], "/my%20notes/sub");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn browse_percent_encodes_its_output_paths() {
        // A directory whose name needs escaping must come back encoded.
        let (app, _state, root) = browse_router_named("encoding").await;
        std::fs::create_dir_all(root.join("my notes")).unwrap();
        let cookie = admin_cookie(&app).await;
        let mut h = HeaderMap::new();
        h.insert(COOKIE, cookie.parse().unwrap());
        let (status, body) = get_json(app, "/admin/browse", h).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("my notes"), "name intact: {body}");
        assert!(body.contains("%20"), "path is percent-encoded: {body}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn admin_can_delete_a_vault() {
        let (app, state) = test_router().await;
        let cookie = admin_cookie(&app).await;
        let headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);

        let res = req(
            app,
            "POST",
            "/admin/vaults/demo/delete",
            headers,
            Some(Body::empty()),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let vaults = state.store.list_all_vaults().await.unwrap();
        assert!(vaults.is_empty(), "demo vault deleted");
    }

    // ---------- Phase 10 / PLAN 10-02: MCP endpoint on /mcp ----------

    async fn mcp_jsonrpc(app: &Router, bearer: Option<&str>, body: &str) -> (StatusCode, String) {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        headers.insert(
            axum::http::header::ACCEPT,
            "application/json, text/event-stream".parse().unwrap(),
        );
        // rmcp validates Host (DNS-rebinding protection) — real clients send it.
        headers.insert(axum::http::header::HOST, "localhost".parse().unwrap());
        headers.insert("MCP-Protocol-Version", "2025-06-18".parse().unwrap());
        if let Some(b) = bearer {
            headers.insert(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {b}").parse().unwrap(),
            );
        }
        let res = req(
            app.clone(),
            "POST",
            "/mcp",
            headers,
            Some(Body::from(body.to_string())),
        )
        .await;
        let status = res.status();
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        (status, String::from_utf8_lossy(&body).to_string())
    }

    const TOOLS_LIST: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;

    #[tokio::test]
    async fn mcp_endpoint_requires_a_bearer_token() {
        let (app, _state) = test_router().await;
        let (status, _) = mcp_jsonrpc(&app, None, TOOLS_LIST).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "no Bearer → 401");
    }

    #[tokio::test]
    async fn mcp_rejects_an_unknown_or_revoked_token() {
        let (app, state) = test_router().await;
        let (status, _) = mcp_jsonrpc(&app, Some("mn_forged"), TOOLS_LIST).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "forged token → 401");

        let uid = state
            .store
            .verify_login("admin@example.com", "test-pass-9f3a")
            .await
            .unwrap()
            .unwrap()
            .id;
        let (id, plain) = state.store.create_api_token(uid, "doomed").await.unwrap();
        let (status, _) = mcp_jsonrpc(&app, Some(&plain), TOOLS_LIST).await;
        assert_eq!(status, StatusCode::OK, "live token works");
        state.store.revoke_api_token(uid, id).await.unwrap();
        let (status, _) = mcp_jsonrpc(&app, Some(&plain), TOOLS_LIST).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "revoked token → 401");
    }

    #[tokio::test]
    async fn mcp_tools_call_is_bound_to_the_bearer_user() {
        // The per-request factory must bind the tool to the token's user:
        // a reader with no grants gets an empty vault list, never the demo.
        let (app, state) = test_router().await;
        state
            .store
            .create_user("plain@mcp.test", "test-pass-9f3a", "reader")
            .await
            .unwrap();
        let uid = state
            .store
            .verify_login("plain@mcp.test", "test-pass-9f3a")
            .await
            .unwrap()
            .unwrap()
            .id;
        let (_, plain) = state.store.create_api_token(uid, "reader").await.unwrap();
        let (status, body) = mcp_jsonrpc(
            &app,
            Some(&plain),
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_vaults","arguments":{}}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(
            body.contains("[]"),
            "reader with no grants sees no vaults: {body}"
        );
        assert!(!body.contains("demo"), "no leak of the demo vault: {body}");
    }

    #[tokio::test]
    async fn mcp_tools_list_exposes_the_four_tools() {
        let (app, state) = test_router().await;
        let uid = state
            .store
            .verify_login("admin@example.com", "test-pass-9f3a")
            .await
            .unwrap()
            .unwrap()
            .id;
        let (_, plain) = state.store.create_api_token(uid, "e2e").await.unwrap();
        let (status, body) = mcp_jsonrpc(&app, Some(&plain), TOOLS_LIST).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        for tool in ["list_vaults", "list_notes", "read_note", "search_notes"] {
            assert!(body.contains(tool), "tools/list must expose {tool}: {body}");
        }
    }

    // ---------- Phase 10 / PLAN 10-01: API tokens on /account ----------

    #[tokio::test]
    async fn api_token_creation_shows_the_plaintext_once() {
        let (app, state) = test_router().await;
        let cookie = admin_cookie(&app).await;
        let mut headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let res = req(
            app.clone(),
            "POST",
            "/account/tokens",
            headers.clone(),
            Some(Body::from("name=ci")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        let pos = text
            .find("mn_")
            .expect("plaintext token shown once after creation");
        let plain: String = text[pos..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        assert!(state
            .store
            .user_for_api_token(&plain)
            .await
            .unwrap()
            .is_some());

        // The listing shows the NAME but never replays the plaintext.
        let res = req(app.clone(), "GET", "/account", headers, None).await;
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains(">ci<") || text.contains(">ci</td>") || text.contains("ci</td>"),
            "token name listed: {text}"
        );
        assert!(!text.contains(&plain), "plaintext never replayed");
    }

    #[tokio::test]
    async fn api_token_routes_require_a_session() {
        let (app, _state) = test_router().await;
        let res = req(
            app.clone(),
            "POST",
            "/account/tokens",
            HeaderMap::new(),
            Some(Body::from("name=x")),
        )
        .await;
        // Same convention as every protected POST: anonymous → /login.
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers().get("location").unwrap(), "/login");
    }

    #[tokio::test]
    async fn api_token_can_be_revoked_from_the_account_page() {
        let (app, state) = test_router().await;
        let cookie = admin_cookie(&app).await;
        let uid = state
            .store
            .verify_login("admin@example.com", "test-pass-9f3a")
            .await
            .unwrap()
            .expect("admin logs in")
            .id;
        let (id, plain) = state.store.create_api_token(uid, "doomed").await.unwrap();

        let mut headers: HeaderMap = HeaderMap::from_iter([(COOKIE, cookie.parse().unwrap())]);
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let res = req(
            app.clone(),
            "POST",
            "/account/tokens/revoke",
            headers,
            Some(Body::from(format!("id={id}"))),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert!(
            state
                .store
                .user_for_api_token(&plain)
                .await
                .unwrap()
                .is_none(),
            "revoked from the UI stops resolving"
        );
    }

    // ---------- Phase 10.1: Share pages (10.1-02 Task 3) ----------

    #[tokio::test]
    async fn share_page_owner_lists_and_adds() {
        let (app, state) = test_router().await;
        // pal owns `mine` — the owner manages its share list.
        seed_owner_and_shared_share(&state, "reader").await;
        state
            .store
            .create_user("friend@example.com", "pw", "reader")
            .await
            .unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(
            app.clone(),
            "POST",
            "/vault/mine/share",
            form_headers(&cookie),
            Some(Body::from("email=friend%40example.com&role=reader")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let res = req(
            app.clone(),
            "POST",
            "/vault/mine/share",
            form_headers(&cookie),
            Some(Body::from("email=nobody%40example.com&role=writer")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let res = req(app, "GET", "/vault/mine/share", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(body.contains("friend@example.com"), "sharee listed: {body}");
        assert!(
            body.contains("nobody@example.com"),
            "unknown listed: {body}"
        );
        assert!(body.contains("Revoke"), "revoke button: {body}");
        assert!(
            body.contains("name=\"email\"") && body.contains("name=\"role\""),
            "add form fields: {body}"
        );
        // The pending hint shows ONLY for the unregistered address.
        assert_eq!(
            body.matches("pending").count(),
            1,
            "pending hint only for the unknown email: {body}"
        );
    }

    // Issue #5: Share / Statistics / Edit pages rendered through the bare
    // `app_page` shell, which drops the global header (brand + account menu).
    // Every authenticated page must keep the nav.
    #[tokio::test]
    async fn vault_subpages_keep_global_header() {
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        // owner: share/stats/edit on own vault; sharee: stats on shared vault
        for path in [
            "/vault/mine/share",
            "/vault/mine/stats",
            "/vault/mine/edit",
            "/vault/demo/stats",
        ] {
            let res = req(app.clone(), "GET", path, cookie_hdr(&cookie), None).await;
            assert_eq!(res.status(), StatusCode::OK, "{path}");
            let body = body_text(res).await;
            assert!(body.contains("mori-nav"), "global header on {path}: {body}");
        }
    }

    // Issue #9: every served vault page must carry the vault chrome (zoom +
    // Close vault), including native mdBook vaults that were not built by the
    // converter. Pages that already ship the chrome must not get it twice.
    #[tokio::test]
    async fn served_vault_pages_get_vault_chrome() {
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(
            app.clone(),
            "GET",
            "/vault/mine/",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains("morinet-zoom") && body.contains("</body>"),
            "chrome injected before </body>: {body}"
        );
        // A page that already references the chrome (converted tree) is untouched.
        let accessible = state
            .store
            .accessible_vaults("pal@example.com")
            .await
            .unwrap();
        let book = std::path::PathBuf::from(
            accessible
                .iter()
                .find(|a| a.vault.slug == "mine")
                .unwrap()
                .vault
                .book_path
                .clone(),
        );
        std::fs::write(
            book.join("index.html"),
            "<html><head><link href=\"theme/zoom.css\"></head><body>page</body></html>",
        )
        .unwrap();
        let res = req(app, "GET", "/vault/mine/", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert_eq!(
            body.matches("morinet-zoom").count(),
            0,
            "no double chrome: {body}"
        );
    }

    // Issue #8: the Settings section needs an explicit way back to the app.
    #[tokio::test]
    async fn admin_pages_offer_exit_button() {
        let (app, _) = test_router().await;
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/admin/users", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains("Exit Settings") && body.contains("href=\"/\""),
            "exit button back to main menu: {body}"
        );
    }

    #[tokio::test]
    async fn share_page_sharee_forbidden_when_reshare_off() {
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/demo/share", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn share_page_sharee_allowed_when_reshare_on() {
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        state.store.set_allow_reshare("demo", true).await.unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(
            app.clone(),
            "GET",
            "/vault/demo/share",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        // The re-sharee can add their own sub-share.
        let res = req(
            app.clone(),
            "POST",
            "/vault/demo/share",
            form_headers(&cookie),
            Some(Body::from("email=sub%40example.com&role=reader")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let res = req(app, "GET", "/vault/demo/share", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(body.contains("sub@example.com"), "sub-share listed: {body}");
    }

    #[tokio::test]
    async fn share_revoke_removes_row() {
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        req(
            app.clone(),
            "POST",
            "/vault/mine/share",
            form_headers(&cookie),
            Some(Body::from("email=bob%40example.com&role=reader")),
        )
        .await;
        let res = req(
            app.clone(),
            "POST",
            "/vault/mine/share/revoke",
            form_headers(&cookie),
            Some(Body::from("email=bob%40example.com")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let res = req(app, "GET", "/vault/mine/share", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(
            !body.contains("bob@example.com"),
            "revoked row is gone: {body}"
        );
    }

    #[tokio::test]
    async fn share_hide_removes_from_own_view_only() {
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(
            app.clone(),
            "POST",
            "/vault/demo/share/hide",
            form_headers(&cookie),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        // Gone from the sharee's index...
        let res = req(app.clone(), "GET", "/", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(
            !body.contains("/vault/demo/"),
            "hidden vault gone from sharee view: {body}"
        );
        // ...but the owner's share list still shows the row.
        let admin = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/share", cookie_hdr(&admin), None).await;
        let body = body_text(res).await;
        assert!(
            body.contains("pal@example.com"),
            "owner still sees the (hidden) share: {body}"
        );
    }

    #[tokio::test]
    async fn share_page_escapes_email() {
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        req(
            app.clone(),
            "POST",
            "/vault/mine/share",
            form_headers(&cookie),
            Some(Body::from("email=evi%3Cb%3E%40x.com&role=reader")),
        )
        .await;
        let res = req(app, "GET", "/vault/mine/share", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(body.contains("&lt;b&gt;"), "email is escaped: {body}");
        assert!(!body.contains("evi<b>"), "no raw markup from email: {body}");
    }

    // ---------- Phase 10.1: Stats page (10.1-02 Task 4) ----------

    #[tokio::test]
    async fn stats_owner_sees_full_panel() {
        let (app, state) = test_router().await;
        // admin is the effective owner of the fixture `demo` vault.
        state
            .store
            .log_access("admin@example.com", "demo", "web", "notes.html")
            .await
            .unwrap();
        state
            .store
            .log_access("admin@example.com", "demo", "web", "notes.html")
            .await
            .unwrap();
        state
            .store
            .log_access("admin@example.com", "demo", "mcp", "vault_list")
            .await
            .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(body.contains("Pages"), "page count label: {body}");
        assert!(body.contains("Last refresh"), "last refresh label: {body}");
        assert!(body.contains("Top pages"), "top pages table: {body}");
        assert!(body.contains("notes.html"), "top page row: {body}");
        assert!(body.contains(">web<"), "per-day web row: {body}");
        assert!(body.contains(">mcp<"), "per-day mcp row: {body}");
    }

    #[tokio::test]
    async fn stats_sharee_sees_only_own_count() {
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        for _ in 0..2 {
            state
                .store
                .log_access("pal@example.com", "demo", "web", "index.html")
                .await
                .unwrap();
        }
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains("You have accessed this vault 2 time(s)"),
            "own count line: {body}"
        );
        // Negative assertion: nothing from the owner panel leaks (T-10.1-07).
        assert!(!body.contains("Top pages"), "no owner panel: {body}");
        assert!(!body.contains("Last refresh"), "no owner panel: {body}");
    }

    #[tokio::test]
    async fn stats_group_member_sees_only_own_count() {
        let (app, state) = test_router().await;
        state
            .store
            .create_user("grp@example.com", "pw", "reader")
            .await
            .unwrap();
        let gid = state.store.create_group("team").await.unwrap();
        state
            .store
            .add_group_member(gid, "grp@example.com")
            .await
            .unwrap();
        state
            .store
            .set_vault_group_role("demo", gid, "read")
            .await
            .unwrap();
        state
            .store
            .log_access("grp@example.com", "demo", "web", "index.html")
            .await
            .unwrap();
        let cookie = login_as(&app, "grp@example.com", "pw").await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains("You have accessed this vault 1 time(s)"),
            "own count line: {body}"
        );
        assert!(!body.contains("Top pages"), "no owner panel: {body}");
    }

    #[tokio::test]
    async fn stats_unrelated_user_forbidden() {
        let (app, state) = test_router().await;
        state
            .store
            .create_user("stranger@example.com", "pw", "reader")
            .await
            .unwrap();
        let cookie = login_as(&app, "stranger@example.com", "pw").await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    // ---------- Phase 13: Wiki changes section (13-02 Task 1) ----------

    #[tokio::test]
    async fn stats_shows_wiki_changes_section() {
        let (app, state) = test_router().await;
        // Event A (older): added + removed. Event B (newer): modified.
        state
            .store
            .log_vault_change("demo", "ev-a", "added", "alpha.md", "", false)
            .await
            .unwrap();
        state
            .store
            .log_vault_change("demo", "ev-a", "removed", "gone.md", "", false)
            .await
            .unwrap();
        state
            .store
            .log_vault_change("demo", "ev-b", "modified", "beta.md", "", false)
            .await
            .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(body.contains("Wiki changes"), "section heading: {body}");
        for p in ["alpha.md", "gone.md", "beta.md"] {
            assert!(body.contains(p), "change path {p}: {body}");
        }
        // D-08: prettified display labels, rows only inside the section table.
        assert!(body.contains(">Added<"), "Added label: {body}");
        assert!(body.contains(">Modified<"), "Modified label: {body}");
        assert!(body.contains(">Removed<"), "Removed label: {body}");
        // Per-event headers show their counts.
        assert!(body.contains("2 change(s)"), "event A count: {body}");
        assert!(body.contains("1 change(s)"), "event B count: {body}");
        // Newest event first: event B's row precedes event A's rows.
        let pos_b = body.find("beta.md").expect("beta.md present");
        let pos_a = body.find("alpha.md").expect("alpha.md present");
        assert!(pos_b < pos_a, "newest event first: {body}");
    }

    #[tokio::test]
    async fn stats_wiki_changes_empty_state() {
        let (app, _state) = test_router().await;
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains("No changes recorded yet."),
            "D-06 empty state: {body}"
        );
    }

    #[tokio::test]
    async fn stats_wiki_changes_escapes_paths() {
        let (app, state) = test_router().await;
        state
            .store
            .log_vault_change(
                "demo",
                "ev-x",
                "added",
                "<script>alert(1)</script>",
                "",
                false,
            )
            .await
            .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(body.contains("&lt;script&gt;"), "escaped path: {body}");
        assert!(
            !body.contains("<script>alert"),
            "raw script payload leaked: {body}"
        );
    }

    #[tokio::test]
    async fn stats_sharee_branch_unchanged() {
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        // Even with changes recorded, a sharee must not see the section (D-07).
        state
            .store
            .log_vault_change("demo", "ev-a", "added", "secret.md", "", false)
            .await
            .unwrap();
        state
            .store
            .log_access("pal@example.com", "demo", "web", "index.html")
            .await
            .unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains("You have accessed this vault 1 time(s)"),
            "own count line: {body}"
        );
        assert!(
            !body.contains("Wiki changes"),
            "no section for sharee: {body}"
        );
        assert!(!body.contains("secret.md"), "no change leak: {body}");
    }

    // ---------- Phase 19: date-range chips + top words (19-04 Task 1) ----------

    #[test]
    fn stats_days_whitelist() {
        // D-06: strict three-value whitelist, 90 fallback (T-19-12 — the
        // ?days param can never reach SQL as anything but one of three ints).
        assert_eq!(stats_days(None), 90);
        assert_eq!(stats_days(Some("7")), 7);
        assert_eq!(stats_days(Some("30")), 30);
        assert_eq!(stats_days(Some("90")), 90);
        assert_eq!(stats_days(Some("999")), 90);
        assert_eq!(stats_days(Some("0")), 90);
        assert_eq!(stats_days(Some("7; DROP TABLE access_log")), 90);
    }

    #[test]
    fn top_words_lowercases_and_filters_short_tokens() {
        // D-04 locked wording: lowercase, whitespace-split, len >= 3,
        // no stopword list, no punctuation stripping.
        let qs = vec!["Foo BAR foo".to_string(), "ab baz".to_string()];
        let words = top_words(&qs, 10);
        assert_eq!(
            words,
            vec![
                ("foo".to_string(), 2),
                ("bar".to_string(), 1),
                ("baz".to_string(), 1),
            ]
        );
        assert!(!words.iter().any(|(w, _)| w == "ab"), "\"ab\" is too short");
    }

    #[test]
    fn top_words_orders_by_count_then_alpha() {
        let qs = vec![
            "beta alpha".to_string(),
            "alpha".to_string(),
            "gamma gamma beta".to_string(),
        ];
        // All tied at 2 → alphabetical.
        let words = top_words(&qs, 10);
        assert_eq!(
            words,
            vec![
                ("alpha".to_string(), 2),
                ("beta".to_string(), 2),
                ("gamma".to_string(), 2),
            ]
        );
    }

    #[test]
    fn top_words_caps_at_top() {
        let qs = vec!["aaa bbb ccc".to_string()];
        let words = top_words(&qs, 2);
        assert_eq!(words.len(), 2);
        assert_eq!(words[0], ("aaa".to_string(), 1));
        assert_eq!(words[1], ("bbb".to_string(), 1));
    }

    #[test]
    fn top_words_empty_input() {
        assert!(top_words(&[], 10).is_empty());
    }

    // ---------- Phase 19: MCP activity + search keywords sections (19-04 Task 2) ----------

    #[tokio::test]
    async fn stats_shows_mcp_activity_section() {
        let (app, state) = test_router().await;
        state
            .store
            .log_mcp_activity(
                "admin@example.com",
                "demo",
                "read_note",
                "{\"path\":\"notes.md\"}",
                "ok",
                12,
                3456,
                "first 200 chars…",
            )
            .await
            .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(body.contains("MCP activity"), "section heading: {body}");
        assert!(body.contains("read_note"), "tool name: {body}");
        assert!(
            body.contains("admin@example.com"),
            "actor email column: {body}"
        );
        assert!(body.contains("first 200 chars"), "excerpt: {body}");
        assert!(body.contains("Request"), "left column header: {body}");
        assert!(body.contains("Outcome"), "right column header: {body}");
    }

    #[tokio::test]
    async fn stats_mcp_activity_escapes_untrusted() {
        let (app, state) = test_router().await;
        // T-19-10: args/excerpts originate from note content / tool input.
        state
            .store
            .log_mcp_activity(
                "admin@example.com",
                "demo",
                "read_note",
                "{\"path\":\"<img src=x onerror=alert(1)>\"}",
                "ok",
                1,
                2,
                "<img src=x onerror=alert(1)>",
            )
            .await
            .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(body.contains("&lt;img"), "escaped payload: {body}");
        assert!(!body.contains("<img"), "raw payload leaked: {body}");
    }

    #[tokio::test]
    async fn stats_top_queries_and_words_section() {
        let (app, state) = test_router().await;
        // D-04: both sources aggregate — 'mcp' and 'api' rows count together.
        for _ in 0..2 {
            state
                .store
                .log_search_query("admin@example.com", "demo", "rust macros", "mcp")
                .await
                .unwrap();
        }
        state
            .store
            .log_search_query("admin@example.com", "demo", "rust", "api")
            .await
            .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(body.contains("Search keywords"), "section heading: {body}");
        assert!(
            body.contains("rust macros</td><td>2<"),
            "top query row with count: {body}"
        );
        assert!(body.contains("Top words"), "top words sub-heading: {body}");
        assert!(
            body.contains("rust (3)"),
            "word count across queries: {body}"
        );
    }

    #[tokio::test]
    async fn stats_sharee_no_detailed_sections() {
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        // D-05 / T-19-11: detailed rows exist, the sharee must see none of them.
        state
            .store
            .log_mcp_activity(
                "pal@example.com",
                "demo",
                "read_note",
                "{\"path\":\"secret.md\"}",
                "ok",
                5,
                10,
                "secret excerpt",
            )
            .await
            .unwrap();
        state
            .store
            .log_search_query("pal@example.com", "demo", "secret query", "mcp")
            .await
            .unwrap();
        state
            .store
            .log_access("pal@example.com", "demo", "web", "index.html")
            .await
            .unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains("You have accessed this vault 1 time(s)"),
            "own count line: {body}"
        );
        assert!(
            !body.contains("MCP activity"),
            "no section for sharee: {body}"
        );
        assert!(
            !body.contains("Search keywords"),
            "no section for sharee: {body}"
        );
        assert!(!body.contains("secret excerpt"), "no excerpt leak: {body}");
        assert!(!body.contains("secret query"), "no query leak: {body}");
    }

    #[tokio::test]
    async fn stats_days_chip_filters_rows() {
        let (app, state) = test_router().await;
        state
            .store
            .log_access("admin@example.com", "demo", "web", "old-note.html")
            .await
            .unwrap();
        // Backdate the row 30 days: outside the 7-day window, inside 90.
        sqlx::query(
            "UPDATE access_log SET ts = datetime('now', '-30 days') WHERE path = 'old-note.html'",
        )
        .execute(&state.store.pool)
        .await
        .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(
            app.clone(),
            "GET",
            "/vault/demo/stats?days=7",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            !body.contains("old-note.html"),
            "30-day-old row outside the 7-day window: {body}"
        );
        for d in [7, 30, 90] {
            assert!(
                body.contains(&format!("days={d}")),
                "chip link days={d}: {body}"
            );
        }
        assert!(
            body.contains(r#"aria-current="true""#),
            "active chip marked: {body}"
        );
        let res = req(
            app,
            "GET",
            "/vault/demo/stats?days=90",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains("old-note.html"),
            "row present inside the 90-day window: {body}"
        );
    }

    #[tokio::test]
    async fn web_access_is_logged_best_effort() {
        let (app, state) = test_router().await;
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        // The fire-and-forget spawn lands shortly after the response.
        let mut logged = false;
        for _ in 0..40 {
            let top = state.store.stats_top_pages("demo", 90).await.unwrap();
            if top.iter().any(|(p, _)| p == "index.html") {
                logged = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(logged, "web access row appears in access_log");
    }

    #[test]
    fn human_size_formats() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(1024 * 1024), "1.0 MB");
        assert_eq!(human_size(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn dir_size_bytes_sums_recursively() {
        let dir = std::env::temp_dir().join(format!(
            "morinet-dirsize-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), "abc").unwrap();
        std::fs::write(dir.join("sub/b.txt"), "defgh").unwrap();
        assert_eq!(dir_size_bytes(&dir), 8);
        assert_eq!(dir_size_bytes(&dir.join("missing")), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---------- Phase 10.1: WebDAV share ACL at route level (Task 4) ----------

    /// `<src>/book` mdbook layout under a per-test slug (pitfall #23: each
    /// test owns its slug AND its directory, parallel tests never collide).
    async fn seed_dav_share_fixture(state: &SharedState, slug: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("morinet-dav-vault-{}-{slug}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("book.toml"), "[book]\ntitle = \"T\"\n").unwrap();
        std::fs::write(root.join("src").join("SUMMARY.md"), "# Summary\n").unwrap();
        std::fs::write(root.join("src").join("note.md"), "# Note\n\nhello\n").unwrap();
        std::fs::create_dir_all(root.join("book")).unwrap();
        std::fs::write(root.join("book").join("index.html"), "<html>built</html>").unwrap();
        state
            .store
            .seed_vault(slug, "DAV share vault", &root.join("book"))
            .await
            .unwrap();
        root
    }

    #[tokio::test]
    async fn webdav_writer_sharee_can_put_reader_cannot() {
        let (app, state) = test_router().await;
        let root = seed_dav_share_fixture(&state, "davshare").await;
        // Writer sharee: PUT succeeds.
        state
            .store
            .create_user("w@example.com", "Write!pw123", "reader")
            .await
            .unwrap();
        state
            .store
            .share_vault("davshare", "w@example.com", "writer")
            .await
            .unwrap();
        let res = dav_request(
            app.clone(),
            "PUT",
            "/webdav/davshare/src/w.md",
            basic("w@example.com", "Write!pw123"),
            Some("# writer sharee\n"),
        )
        .await;
        assert!(
            res.status().is_success(),
            "writer sharee PUT ok, got {}",
            res.status()
        );
        assert!(root.join("src/w.md").exists(), "file written");
        // Reader sharee: 403.
        state
            .store
            .create_user("r@example.com", "Read!pw123", "reader")
            .await
            .unwrap();
        state
            .store
            .share_vault("davshare", "r@example.com", "reader")
            .await
            .unwrap();
        let res = dav_request(
            app.clone(),
            "PUT",
            "/webdav/davshare/src/r.md",
            basic("r@example.com", "Read!pw123"),
            Some("# reader\n"),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "readers never write");
        assert!(!root.join("src/r.md").exists(), "no file written");
        // Hidden sharee: no access at all (404 via dav_resolve, or 401).
        state
            .store
            .create_user("h@example.com", "Hide!pw123", "reader")
            .await
            .unwrap();
        state
            .store
            .share_vault("davshare", "h@example.com", "writer")
            .await
            .unwrap();
        state
            .store
            .hide_share("davshare", "h@example.com")
            .await
            .unwrap();
        // Hidden sharee: no access at all. The existing `access_for` gate
        // answers 403 before dav_resolve's 404 can fire (same convention as
        // `reader_without_acl_is_denied_on_webdav`); any of 401/403/404 proves
        // the write was refused.
        let res = dav_request(
            app,
            "PUT",
            "/webdav/davshare/src/h.md",
            basic("h@example.com", "Hide!pw123"),
            Some("# hidden\n"),
        )
        .await;
        assert!(
            res.status() == StatusCode::NOT_FOUND
                || res.status() == StatusCode::UNAUTHORIZED
                || res.status() == StatusCode::FORBIDDEN,
            "hidden sharee has no access, got {}",
            res.status()
        );
        assert!(!root.join("src/h.md").exists(), "no file written");
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- Phase 12 (12-01): locked-account demo guard (REQ-DEMO-001/002) ----------

    /// The EXACT refusal/popup string from REQUIREMENTS (D-03/D-04).
    const LOCK_MSG: &str = "demo account can't add or suppress vaults";

    /// Router whose config locks `demo@example.com` (D-01/D-02 fixture).
    async fn locked_router() -> (Router, SharedState) {
        let mut cfg = test_config();
        cfg.locked_accounts = vec!["demo@example.com".to_string()];
        let (app, state, _sender) = test_router_with_email(cfg).await;
        (app, state)
    }

    /// Locked user `demo@example.com` (creds `test-pass-9f3a`) owning personal
    /// vault `slug`. Each test passes its own slug (pitfalls #16/#23).
    async fn seed_locked_fixture(state: &SharedState, slug: &str) {
        state
            .store
            .create_user("demo@example.com", "test-pass-9f3a", "reader")
            .await
            .unwrap();
        let book = std::env::temp_dir().join(format!(
            "morinet-vault-{}-locked-{}-{}",
            std::process::id(),
            slug,
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&book).unwrap();
        std::fs::write(
            book.join("index.html"),
            "<html><body>locked page</body></html>",
        )
        .unwrap();
        state
            .store
            .create_personal_vault("demo@example.com", slug, "Locked Book", &book)
            .await
            .unwrap();
    }

    /// T-12-01: a scripted POST (no JS) to /vaults/create is refused with the
    /// error page carrying the exact string — proves the server gate.
    #[tokio::test]
    async fn locked_account_create_refused() {
        let (app, state) = locked_router().await;
        state
            .store
            .create_user("demo@example.com", "test-pass-9f3a", "reader")
            .await
            .unwrap();
        let cookie = login_as(&app, "demo@example.com", "test-pass-9f3a").await;
        let res = req(
            app,
            "POST",
            "/vaults/create",
            form_headers(&cookie),
            Some(Body::from(
                "name=lockedx&url=https%3A%2F%2Fgithub.com%2Fo%2Fr",
            )),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body = body_text(res).await;
        assert!(
            body.contains(LOCK_MSG),
            "error page carries the exact refusal string: {body}"
        );
        let vaults = state
            .store
            .accessible_vaults("demo@example.com")
            .await
            .unwrap();
        assert!(vaults.is_empty(), "refused load created nothing");
    }

    #[tokio::test]
    async fn locked_account_delete_refused() {
        let (app, state) = locked_router().await;
        seed_locked_fixture(&state, "lockdel").await;
        let cookie = login_as(&app, "demo@example.com", "test-pass-9f3a").await;
        let res = req(
            app,
            "POST",
            "/vaults/lockdel/delete",
            form_headers(&cookie),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body = body_text(res).await;
        assert!(body.contains(LOCK_MSG), "refusal string: {body}");
        let vaults = state
            .store
            .accessible_vaults("demo@example.com")
            .await
            .unwrap();
        assert!(
            vaults.iter().any(|a| a.vault.slug == "lockdel"),
            "vault survives the refused delete"
        );
    }

    #[tokio::test]
    async fn locked_account_edit_submit_refused() {
        let (app, state) = locked_router().await;
        seed_locked_fixture(&state, "lockedit").await;
        let cookie = login_as(&app, "demo@example.com", "test-pass-9f3a").await;
        let res = req(
            app,
            "POST",
            "/vault/lockedit/edit",
            form_headers(&cookie),
            Some(Body::from("name=Renamed&url=")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body = body_text(res).await;
        assert!(body.contains(LOCK_MSG), "refusal string: {body}");
        let vaults = state
            .store
            .accessible_vaults("demo@example.com")
            .await
            .unwrap();
        assert_eq!(vaults[0].vault.name, "Locked Book", "name unchanged");
    }

    #[tokio::test]
    async fn locked_account_share_add_refused() {
        let (app, state) = locked_router().await;
        seed_locked_fixture(&state, "lockshare").await;
        let cookie = login_as(&app, "demo@example.com", "test-pass-9f3a").await;
        let res = req(
            app,
            "POST",
            "/vault/lockshare/share",
            form_headers(&cookie),
            Some(Body::from("email=friend%40example.com&role=reader")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body = body_text(res).await;
        assert!(body.contains(LOCK_MSG), "refusal string: {body}");
        let shares = state.store.list_shares("lockshare").await.unwrap();
        assert!(shares.is_empty(), "no share row created");
    }

    #[tokio::test]
    async fn locked_account_share_revoke_refused() {
        let (app, state) = locked_router().await;
        seed_locked_fixture(&state, "lockrevoke").await;
        state
            .store
            .share_vault("lockrevoke", "friend@example.com", "reader")
            .await
            .unwrap();
        let cookie = login_as(&app, "demo@example.com", "test-pass-9f3a").await;
        let res = req(
            app,
            "POST",
            "/vault/lockrevoke/share/revoke",
            form_headers(&cookie),
            Some(Body::from("email=friend%40example.com")),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body = body_text(res).await;
        assert!(body.contains(LOCK_MSG), "refusal string: {body}");
        let shares = state.store.list_shares("lockrevoke").await.unwrap();
        assert_eq!(shares.len(), 1, "share survives the refused revoke");
    }

    /// D-02: Refresh is NOT part of the locked scope. The seeded vault has no
    /// upstream, so the handler answers its own "no upstream" error page —
    /// reaching that code at all proves the lock gate let the request through.
    #[tokio::test]
    async fn locked_account_refresh_still_allowed() {
        let (app, state) = locked_router().await;
        seed_locked_fixture(&state, "lockrefresh").await;
        let cookie = login_as(&app, "demo@example.com", "test-pass-9f3a").await;
        let res = req(
            app,
            "POST",
            "/vaults/lockrefresh/refresh",
            form_headers(&cookie),
            None,
        )
        .await;
        let body = body_text(res).await;
        assert!(
            !body.contains(LOCK_MSG),
            "refresh must not hit the lock gate: {body}"
        );
    }

    /// D-02: admins are never locked, even if their email is in the list.
    #[tokio::test]
    async fn locked_admin_email_not_locked() {
        let mut cfg = test_config();
        cfg.locked_accounts = vec!["admin@example.com".to_string()];
        let (app, state, _sender) = test_router_with_email(cfg).await;
        seed_edit_fixture(&state).await;
        let cookie = login_cookie(&app).await;
        let res = req(
            app,
            "POST",
            "/vault/mine/edit",
            form_headers(&cookie),
            Some(Body::from("name=Renamed+By+Admin&url=")),
        )
        .await;
        assert_eq!(
            res.status(),
            StatusCode::SEE_OTHER,
            "admin mutation succeeds despite the lock list"
        );
    }

    /// D-04/D-05: the locked user's home page carries the popup script with
    /// the exact string and the two form selectors.
    #[tokio::test]
    async fn home_page_shows_locked_popup_script() {
        let (app, state) = locked_router().await;
        seed_locked_fixture(&state, "lockhome").await;
        let cookie = login_as(&app, "demo@example.com", "test-pass-9f3a").await;
        let res = req(app, "GET", "/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains(LOCK_MSG),
            "locked home page carries the alert string: {body}"
        );
        assert!(
            body.contains(r#"form[action="/vaults/create"]"#),
            "script targets the Load-vault form"
        );
        assert!(
            body.contains(r#"form[action$="/delete"]"#),
            "script targets the Delete forms"
        );
        assert!(
            body.contains(r#"form[action="/vaults/upload"]"#),
            "script targets the Local vault upload form"
        );
    }

    /// Plan 14-01 Task 2 (D-06), updated by 15-05 (D-08): the home page
    /// carries the local-folder load controls — "Load local" button beside
    /// "Load vault", hidden directory picker, picked-file-count span. The
    /// Phase 14 multipart form (name input + "Upload vault" button) is gone.
    #[tokio::test]
    async fn index_has_local_upload_form() {
        let (app, _) = test_router().await;
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains(r#"id="load-local-btn""#),
            "Load local button present: {body}"
        );
        assert!(
            body.contains(r#"id="local-files""#),
            "hidden folder-picker input present"
        );
        assert!(body.contains("webkitdirectory"), "directory picker present");
        assert!(body.contains("up-count"), "picked-file-count span present");
    }

    /// Plan 15-05 Task 2 (D-08): the home page carries the "Load local"
    /// button + hidden directory picker, and the old Phase 14 upload form
    /// (name input + "Upload vault" submit) is gone.
    #[tokio::test]
    async fn home_page_has_load_local_button() {
        let (app, _) = test_router().await;
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(body.contains("Load local"), "Load local button present");
        assert!(
            body.contains(r#"id="local-files""#),
            "hidden folder-picker input present"
        );
        assert!(
            body.contains("webkitdirectory"),
            "directory picker attribute present"
        );
        assert!(
            !body.contains(r#"id="up-name""#),
            "old name input must be gone (D-08): {body}"
        );
        assert!(
            !body.contains(">Upload vault<"),
            "old Upload vault submit must be gone (D-08): {body}"
        );
    }

    /// Plan 15-05 Task 2 (D-03/D-07): the home page embeds the two-phase
    /// fetch upload script — conflict list rendering + force re-submit.
    #[tokio::test]
    async fn home_page_embeds_two_phase_upload_js() {
        let (app, _) = test_router().await;
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        for marker in [
            "Upload anyway",
            "force",
            "webkitRelativePath",
            "/vaults/upload",
        ] {
            assert!(
                body.contains(marker),
                "two-phase upload JS marker {marker:?} present: {body}"
            );
        }
    }

    /// D-05: non-locked users see no new script — the page is unregressed.
    #[tokio::test]
    async fn home_page_clean_for_unlocked_user() {
        let (app, _state) = test_router().await;
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            !body.contains(LOCK_MSG),
            "unlocked home page must not contain the alert string"
        );
    }

    // ---- Plan 12-03: serve-time display options (D-08..D-10) ----

    /// A realistic built-mdBook page: inline theme script carrying the two
    /// exact literals (D-10) and toc.js chapter-item markup (D-09), modeled
    /// on `data/repos/b3wiki/.morinet-build/book/index.html`.
    const MDBOOK_PAGE: &str = r#"<!DOCTYPE html>
<html class="light no-js" dir="ltr" lang="en">
<head><script>
(function testFunction() {
    var default_light_theme = "light";
    var default_dark_theme = "navy";
    var preferredTheme;
})();
</script></head>
<body>
<nav role="sidebar"><ul class="chapter"><li class="chapter-item expanded"><a href="intro.html"><strong aria-hidden="true">1.</strong>Intro</a></li></ul></nav>
</body></html>
"#;

    #[test]
    fn ui_language_meta_inserted_right_after_head_opening_tag() {
        let out = inject_vault_ui_language(MDBOOK_PAGE.as_bytes().to_vec(), "fr");
        let html = String::from_utf8(out).unwrap();
        assert!(
            html.contains("<head><meta name=\"morinet-ui-language\" content=\"fr\"><script>"),
            "meta inserted immediately after <head>: {html}"
        );
        // The book's own lang attribute is never touched.
        assert!(html.contains("<html class=\"light no-js\" dir=\"ltr\" lang=\"en\">"));
    }

    #[test]
    fn ui_language_head_with_attributes() {
        let page = "<html><head lang=\"en\"><title>t</title></head><body></body></html>";
        let out = inject_vault_ui_language(page.as_bytes().to_vec(), "de");
        let html = String::from_utf8(out).unwrap();
        assert!(
            html.contains(
                "<head lang=\"en\"><meta name=\"morinet-ui-language\" content=\"de\"><title>"
            ),
            "meta inserted after the full <head...> opening tag: {html}"
        );
    }

    #[test]
    fn ui_language_unknown_lang_falls_back_to_en() {
        for lang in ["it", "", "FR", "en-US"] {
            let out = inject_vault_ui_language(MDBOOK_PAGE.as_bytes().to_vec(), lang);
            let html = String::from_utf8(out).unwrap();
            assert!(
                html.contains("<meta name=\"morinet-ui-language\" content=\"en\">"),
                "lang {lang:?} whitelisted to en: {html}"
            );
        }
    }

    #[test]
    fn ui_language_non_utf8_bytes_unchanged() {
        let bytes = vec![0xFF, 0xFE, 0x00, b'<', b'h', b'e', b'a', b'd', b'>'];
        let out = inject_vault_ui_language(bytes.clone(), "fr");
        assert_eq!(out, bytes, "non-UTF-8 payload returned byte-identical");
    }

    #[test]
    fn ui_language_no_head_tag_unchanged() {
        // Non-HTML payload (e.g. a CSS/JS/text file served through the html
        // path defensively) and HTML without <head> both pass through.
        for payload in [
            "body { color: red; }".as_bytes().to_vec(),
            "<html><body>no head</body></html>".as_bytes().to_vec(),
        ] {
            let out = inject_vault_ui_language(payload.clone(), "es");
            assert_eq!(out, payload, "no <head> tag: byte-identical");
        }
    }

    #[test]
    fn ui_language_header_is_not_head() {
        // `<header>` (and other `<head*` literals) must not match: no real
        // <head> tag means the payload passes through byte-identical.
        for payload in [
            "<html><header><h1>t</h1></header><body></body></html>"
                .as_bytes()
                .to_vec(),
            "<html><headache></headache><body></body></html>"
                .as_bytes()
                .to_vec(),
            "<html><head".as_bytes().to_vec(), // bare `<head` at EOF
        ] {
            let out = inject_vault_ui_language(payload.clone(), "fr");
            assert_eq!(out, payload, "no real <head> tag: byte-identical");
        }
    }

    #[test]
    fn ui_language_header_before_real_head_inserts_at_real_head() {
        let page =
            "<html><header><h1>t</h1></header><head><title>t</title></head><body></body></html>";
        let out = inject_vault_ui_language(page.as_bytes().to_vec(), "fr");
        let html = String::from_utf8(out).unwrap();
        assert!(
            html.contains("<head><meta name=\"morinet-ui-language\" content=\"fr\"><title>"),
            "meta inserted at the real <head>, not the <header>: {html}"
        );
        assert!(
            html.contains("<header><h1>t</h1></header><head>"),
            "<header> left untouched: {html}"
        );
    }

    #[test]
    fn display_options_theme_rewrite_applied() {
        let mut html = MDBOOK_PAGE.to_string();
        apply_vault_display_options(&mut html, false, "coal");
        assert!(
            html.contains(r#"default_light_theme = "coal";"#)
                && html.contains(r#"default_dark_theme = "coal";"#),
            "both literals rewritten to coal: {html}"
        );
        assert!(
            !html.contains(r#"default_light_theme = "light";"#)
                && !html.contains(r#"default_dark_theme = "navy";"#),
            "original literals gone: {html}"
        );
        // Nothing else touched: the chapter markup is intact.
        assert!(html.contains(r#"<strong aria-hidden="true">1.</strong>Intro"#));
        assert!(!html.contains(PAGE_NUMBERS_OVERRIDE));
    }

    #[test]
    fn display_options_theme_rewrite_inert_when_absent() {
        let page = "<html><body>plain page, no mdBook script</body></html>";
        let mut html = page.to_string();
        apply_vault_display_options(&mut html, false, "rust");
        assert_eq!(html, page, "page without literals is byte-identical");
    }

    /// Review fix (LOW, defense-in-depth): even if a bad value ever reached the
    /// column (direct DB write, future bug), the serve-time rewrite must only
    /// ever substitute a whitelist token — never attacker bytes.
    #[test]
    fn display_options_non_whitelist_theme_is_ignored() {
        let mut html = MDBOOK_PAGE.to_string();
        apply_vault_display_options(&mut html, false, r#"coal"; alert(1); //"#);
        assert!(
            html.contains(r#"default_light_theme = "light";"#)
                && html.contains(r#"default_dark_theme = "navy";"#),
            "non-whitelist theme must leave both literals untouched: {html}"
        );
        assert!(!html.contains("alert(1)"), "no attacker bytes injected");
    }

    #[test]
    fn display_options_page_numbers_style_injected_before_body_end() {
        let mut html = MDBOOK_PAGE.to_string();
        apply_vault_display_options(&mut html, true, "");
        let expected = format!("{PAGE_NUMBERS_OVERRIDE}</body>");
        assert!(
            html.contains(&expected),
            "override style immediately before </body>: {html}"
        );
        assert!(
            !html.contains(r#"default_light_theme = "coal";"#),
            "theme untouched when unset"
        );
    }

    #[test]
    fn display_options_off_is_inert() {
        let mut html = MDBOOK_PAGE.to_string();
        apply_vault_display_options(&mut html, false, "");
        assert_eq!(html, MDBOOK_PAGE, "both options off: byte-identical");
    }

    #[test]
    fn display_options_runs_on_chrome_early_return_page() {
        // Converted vault: the page already wires zoom.css + morinet.js, so
        // the chrome pass early-returns — the option pass must still run.
        let page = MDBOOK_PAGE.replace(
            "</head>",
            "<link rel=\"stylesheet\" href=\"theme/zoom.css\"><script src=\"theme/morinet.js\"></script></head>",
        );
        let out = inject_vault_chrome(page.into_bytes(), true, "coal", None);
        let body = String::from_utf8(out).unwrap();
        assert!(
            body.contains(r#"default_light_theme = "coal";"#)
                && body.contains(r#"default_dark_theme = "coal";"#),
            "theme rewrite applied despite chrome early-return: {body}"
        );
        assert!(
            body.contains(PAGE_NUMBERS_OVERRIDE),
            "page-numbers override applied despite chrome early-return"
        );
        assert!(
            !body.contains("morinet-zoom"),
            "chrome not injected twice: {body}"
        );
    }

    /// Seed a vault whose book dir holds `page` as its index.html. Slug must
    /// be unique per test (pitfalls #16/#23: parallel tests, shared tmpdir).
    async fn seed_options_vault(state: &SharedState, slug: &str, page: &str) {
        let dir = std::env::temp_dir().join(format!("morinet-opt-{slug}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), page).unwrap();
        state
            .store
            .seed_vault(slug, "Options vault", &dir)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn serve_page_numbers_off_hides_by_default() {
        let (app, state) = test_router().await;
        seed_options_vault(&state, "optoff", MDBOOK_PAGE).await;
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/optoff/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        // D-09/D-12 "off" state: no override — the global zoom.css hide rule
        // remains the only rule touching chapter numbers.
        assert!(
            !body.contains(PAGE_NUMBERS_OVERRIDE),
            "default vault must not get the override: {body}"
        );
    }

    #[tokio::test]
    async fn serve_page_numbers_on_injects_override() {
        let (app, state) = test_router().await;
        seed_options_vault(&state, "opton", MDBOOK_PAGE).await;
        state
            .store
            .set_keep_page_numbers("opton", true)
            .await
            .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/opton/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        let chrome = body
            .find("morinet-zoom")
            .expect("vault chrome present (both passes coexist)");
        let override_pos = body
            .find(PAGE_NUMBERS_OVERRIDE)
            .expect("override style injected");
        let body_end = body.rfind("</body>").unwrap();
        assert!(
            chrome < override_pos && override_pos < body_end,
            "override appears after chrome injection and before </body>"
        );
    }

    #[tokio::test]
    async fn serve_theme_rewrite_applied() {
        let (app, state) = test_router().await;
        seed_options_vault(&state, "opttheme", MDBOOK_PAGE).await;
        state.store.set_theme("opttheme", "rust").await.unwrap();
        let cookie = login_cookie(&app).await;
        // Directory→index branch and direct file branch both apply the pass.
        for uri in ["/vault/opttheme/", "/vault/opttheme/index.html"] {
            let res = req(app.clone(), "GET", uri, cookie_hdr(&cookie), None).await;
            assert_eq!(res.status(), StatusCode::OK, "{uri}");
            let body = body_text(res).await;
            assert!(
                body.contains(r#"default_light_theme = "rust";"#)
                    && body.contains(r#"default_dark_theme = "rust";"#),
                "theme rewritten in {uri}: {body}"
            );
            assert!(
                !body.contains(r#"default_light_theme = "light";"#)
                    && !body.contains(r#"default_dark_theme = "navy";"#),
                "original literals gone in {uri}"
            );
        }
    }

    #[tokio::test]
    async fn serve_theme_unset_leaves_page_untouched() {
        let (app, state) = test_router().await;
        seed_options_vault(&state, "optunset", MDBOOK_PAGE).await;
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/optunset/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains(r#"default_light_theme = "light";"#)
                && body.contains(r#"default_dark_theme = "navy";"#),
            "theme unset: both original literals intact: {body}"
        );
    }

    #[tokio::test]
    async fn serve_converted_vault_page_still_gets_options() {
        let (app, state) = test_router().await;
        // Simulates the converted-vault early-return path: the page already
        // wires morinet.js, so chrome injection skips it — the option pass
        // must still rewrite the theme literals.
        let page = MDBOOK_PAGE.replace(
            "</head>",
            "<script src=\"theme/morinet.js\"></script></head>",
        );
        seed_options_vault(&state, "optconv", &page).await;
        state.store.set_theme("optconv", "coal").await.unwrap();
        state
            .store
            .set_keep_page_numbers("optconv", true)
            .await
            .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/optconv/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains(r#"default_light_theme = "coal";"#)
                && body.contains(r#"default_dark_theme = "coal";"#),
            "converted page still gets the theme rewrite: {body}"
        );
        assert!(
            body.contains(PAGE_NUMBERS_OVERRIDE),
            "converted page still gets the page-numbers override"
        );
        assert!(
            !body.contains("morinet-zoom"),
            "chrome not double-injected on converted page"
        );
    }

    // ── Phase 14 task 1: local vault upload (D-01..D-05) ──────────────────

    /// Build a multipart/form-data body: (field name, optional filename, data).
    fn multipart_body(boundary: &str, parts: &[(&str, Option<&str>, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        for (name, file_name, data) in parts {
            buf.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            match file_name {
                Some(f) => buf.extend_from_slice(
                    format!(
                        "Content-Disposition: form-data; name=\"{name}\"; filename=\"{f}\"\r\n\r\n"
                    )
                    .as_bytes(),
                ),
                None => buf.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
                ),
            }
            buf.extend_from_slice(data);
            buf.extend_from_slice(b"\r\n");
        }
        buf.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        buf
    }

    fn multipart_headers(cookie: &str, boundary: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(COOKIE, cookie.parse().unwrap());
        h.insert(
            axum::http::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}")
                .parse()
                .unwrap(),
        );
        h
    }

    /// The shared `data_dir` is reused across parallel tests — always clean the
    /// test's own slug dir, never the whole uploads root.
    fn uploads_dir_for(state: &SharedState, slug: &str) -> PathBuf {
        state.cfg.data_dir.join("uploads").join(slug)
    }

    #[test]
    fn sanitize_upload_name_rules() {
        use SanitizedName::*;
        assert!(
            matches!(sanitize_upload_name("MyWiki/index.md"), Write(p) if p == *"index.md"),
            "top-level dir stripped"
        );
        assert!(
            matches!(sanitize_upload_name("MyWiki/a.markdown"), Write(p) if p == *"a.markdown"),
            ".markdown accepted"
        );
        for bad in [
            "../../etc/passwd.md",
            "/etc/x.md",
            "C:\\evil\\x.md",
            "a\\..\\..\\b.md",
            "a//b.md",
            "..",
            "",
        ] {
            assert!(
                matches!(sanitize_upload_name(bad), Rejected),
                "{bad:?} must be rejected"
            );
        }
        for skip in ["MyWiki/.DS_Store", "MyWiki/.git/config", "MyWiki/img.png"] {
            assert!(
                matches!(sanitize_upload_name(skip), Ignored),
                "{skip:?} must be ignored"
            );
        }
    }

    #[tokio::test]
    async fn upload_registers_personal_vault() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"My Local"),
                ("files", Some("MyWiki/index.md"), b"# hi\n"),
                ("files", Some("MyWiki/notes/a.md"), b"# a\n"),
                ("files", Some("MyWiki/.DS_Store"), b"junk"),
                ("files", Some("MyWiki/img.png"), b"pngjunk"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            res.headers().get("location").unwrap().to_str().unwrap(),
            "/vault/my-local/"
        );
        let vaults = state
            .store
            .accessible_vaults("admin@example.com")
            .await
            .unwrap();
        assert!(
            vaults
                .iter()
                .any(|v| v.vault.slug == "my-local" && v.personal),
            "uploaded vault is listed as personal"
        );
        // D-04: no vault_source — Refresh keeps its "no upstream" answer.
        assert!(state
            .store
            .vault_source("my-local")
            .await
            .unwrap()
            .is_none());
        let dir = uploads_dir_for(&state, "my-local");
        assert!(dir.join("index.md").is_file());
        assert!(dir.join("notes/a.md").is_file());
        // D-03: junk silently skipped, never written.
        assert!(!dir.join(".DS_Store").exists());
        assert!(!dir.join("img.png").exists());
        // The built book is servable (mdbook is in PATH, same as refresh e2e).
        let res = req(app, "GET", "/vault/my-local/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn upload_rejects_traversal_path() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        for bad in ["../../evil.md", "/etc/passwd.md"] {
            let body = multipart_body(
                "bnd",
                &[("name", None, b"Trav Test"), ("files", Some(bad), b"x")],
            );
            let res = req(
                app.clone(),
                "POST",
                "/vaults/upload",
                multipart_headers(&cookie, "bnd"),
                Some(Body::from(body)),
            )
            .await;
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "{bad} must be refused"
            );
            let text = body_text(res).await;
            assert!(
                text.contains("invalid file path"),
                "error names the invalid path: {text}"
            );
        }
        // T-14-01: nothing stored, no row created.
        assert!(!uploads_dir_for(&state, "trav-test").exists());
        assert!(state.store.vault_name("trav-test").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn upload_rejects_oversized_file() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        let big = vec![b'x'; 6 * 1024 * 1024];
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Big Book"),
                ("files", Some("MyWiki/index.md"), &big),
            ],
        );
        let res = req(
            app,
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let text = body_text(res).await;
        assert!(
            text.contains("too large"),
            "error names the size cap: {text}"
        );
        // D-02: abort stores nothing.
        assert!(!uploads_dir_for(&state, "big-book").exists());
    }

    #[tokio::test]
    async fn upload_requires_markdown() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Pic Book"),
                ("files", Some("MyWiki/img.png"), b"pngjunk"),
            ],
        );
        let res = req(
            app,
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let text = body_text(res).await;
        assert!(
            text.contains("no markdown files found"),
            "D-03 rule: {text}"
        );
        assert!(!uploads_dir_for(&state, "pic-book").exists());
    }

    #[tokio::test]
    async fn upload_locked_account_refused() {
        let (app, state) = locked_router().await;
        state
            .store
            .create_user("demo@example.com", "test-pass-9f3a", "reader")
            .await
            .unwrap();
        let cookie = login_as(&app, "demo@example.com", "test-pass-9f3a").await;
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Lock Up"),
                ("files", Some("MyWiki/index.md"), b"# hi\n"),
            ],
        );
        let res = req(
            app,
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let text = body_text(res).await;
        assert!(
            text.contains(LOCK_MSG),
            "error page carries the exact refusal string: {text}"
        );
        let vaults = state
            .store
            .accessible_vaults("demo@example.com")
            .await
            .unwrap();
        assert!(vaults.is_empty(), "refused upload created nothing");
        assert!(!uploads_dir_for(&state, "lock-up").exists());
    }

    #[tokio::test]
    async fn upload_quota_enforced_before_disk() {
        let (app, state) = test_router().await;
        state
            .store
            .create_user("quota@x.fr", "pw", "reader")
            .await
            .unwrap();
        let g = state.store.create_group("quota-grp").await.unwrap();
        state.store.set_group_limit(g, Some(1)).await.unwrap();
        state.store.add_group_member(g, "quota@x.fr").await.unwrap();
        // Fill the slot with one personal vault (dummy book dir, no build).
        let book = std::env::temp_dir().join("morinet-quota-book-upload");
        std::fs::create_dir_all(&book).unwrap();
        state
            .store
            .create_personal_vault("quota@x.fr", "first-slot", "First Slot", &book)
            .await
            .unwrap();
        let cookie = login_as(&app, "quota@x.fr", "pw").await;
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Second Book"),
                ("files", Some("MyWiki/index.md"), b"# hi\n"),
            ],
        );
        let res = req(
            app,
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let text = body_text(res).await;
        assert!(text.contains("limit reached"), "quota refusal: {text}");
        // D-05: the quota gate ran BEFORE any disk write.
        assert!(!uploads_dir_for(&state, "second-book").exists());
    }

    #[tokio::test]
    async fn upload_body_limit_scoped() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        // 3 MB md file: over axum's 2 MB default, under the 5 MB per-file cap —
        // the route-scoped 256 MB limit must let it through (D-02).
        let mid = vec![b'x'; 3 * 1024 * 1024];
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Mid Book"),
                ("files", Some("MyWiki/index.md"), &mid),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(
            res.status(),
            StatusCode::SEE_OTHER,
            "3 MB upload beats the 2 MB default on /vaults/upload"
        );
        // Every other route keeps the 2 MB default: >2 MB form POST → 413.
        let big_form = format!("name=Huge&url={}", "a".repeat(3 * 1024 * 1024));
        let res = req(
            app.clone(),
            "POST",
            "/vaults/create",
            form_headers(&cookie),
            Some(Body::from(big_form)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let _ = std::fs::remove_dir_all(uploads_dir_for(&state, "mid-book"));
    }

    #[tokio::test]
    async fn upload_unique_slug_conflict() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Dup Book"),
                ("files", Some("MyWiki/index.md"), b"# hi\n"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body.clone())),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        // Phase 15 (D-01): a same-slug re-upload by the OWNER of an uploaded
        // vault is now the UPDATE path, not the "rename the vault" refusal.
        // Identical bytes hash-match on every file, so the conflict gate
        // passes and the update lands as a redirect.
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        // The vault's tree is intact and still serves.
        let res = req(app, "GET", "/vault/dup-book/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(uploads_dir_for(&state, "dup-book")
            .join("index.md")
            .is_file());
        let _ = std::fs::remove_dir_all(uploads_dir_for(&state, "dup-book"));
    }

    // ── Phase 15 plan 15-04: upload update path + conflict gate (CONF-04) ──

    /// Staging dirs belonging to `slug` (staging dirs are named
    /// `<slug>-<uuid>` so each test can prove ITS OWN leftovers are gone even
    /// though the shared data_dir runs tests in parallel).
    fn staging_leftovers(state: &SharedState, slug: &str) -> Vec<PathBuf> {
        let root = state.cfg.data_dir.join("uploads").join(".staging");
        let prefix = format!("{slug}-");
        match std::fs::read_dir(&root) {
            Ok(rd) => rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .starts_with(&prefix)
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Poll for the fire-and-forget audit rows — the spawn may land after the
    /// redirect (15-03 flake lesson).
    async fn poll_vault_changes(
        state: &SharedState,
        slug: &str,
        path: &str,
    ) -> Vec<(String, String, String, String, i64)> {
        for _ in 0..100 {
            let rows = state
                .store
                .vault_changes_for_path(slug, path, 50)
                .await
                .unwrap();
            if !rows.is_empty() {
                // Let sibling rows of the same event land before returning.
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                return state
                    .store
                    .vault_changes_for_path(slug, path, 50)
                    .await
                    .unwrap();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        state
            .store
            .vault_changes_for_path(slug, path, 50)
            .await
            .unwrap()
    }

    /// Upload a vault once (admin) so update-path tests can re-upload it.
    async fn seed_upload(app: &Router, cookie: &str, name: &str, files: &[(&str, &[u8])]) {
        let mut parts: Vec<(&str, Option<&str>, &[u8])> = vec![("name", None, name.as_bytes())];
        for (fname, data) in files {
            parts.push(("files", Some(fname), data));
        }
        let body = multipart_body("bnd", &parts);
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER, "seed upload must pass");
    }

    #[tokio::test]
    async fn upload_update_conflict_returns_409_json() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        seed_upload(&app, &cookie, "Conf Book", &[("MyConf/a.md", b"v1\n")]).await;
        let dir = uploads_dir_for(&state, "conf-book");
        // Simulate a server-side change after the uploader's copy went stale.
        std::fs::write(dir.join("a.md"), b"server version\n").unwrap();
        // Re-upload the stale tree: a.md differs on both sides -> conflict.
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Conf Book"),
                ("files", Some("MyConf/a.md"), b"v2\n"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::CONFLICT);
        let text = body_text(res).await;
        assert!(
            text.contains(r#""status":"conflict""#),
            "conflict JSON: {text}"
        );
        assert!(
            text.contains(r#""path":"a.md""#),
            "conflict names a.md: {text}"
        );
        let want = webdav::etag_of(b"server version\n");
        let hex = want.trim_matches('"');
        assert!(
            text.contains(r#""server_etag""#) && text.contains(hex),
            "conflict carries the server ETag: {text}"
        );
        // No partial write: the live file is still the server version.
        assert_eq!(
            std::fs::read(dir.join("a.md")).unwrap(),
            b"server version\n",
            "409 must write nothing"
        );
        // Staging is cleaned on the 409 path.
        assert!(staging_leftovers(&state, "conf-book").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn upload_update_force_overwrites_and_records() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        seed_upload(&app, &cookie, "Force Book", &[("MyF/a.md", b"v1\n")]).await;
        let dir = uploads_dir_for(&state, "force-book");
        std::fs::write(dir.join("a.md"), b"server version\n").unwrap();
        // Same tree + force=1 (+ a local-only file): overwrite + add land.
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Force Book"),
                ("files", Some("MyF/a.md"), b"v2\n"),
                ("files", Some("MyF/b.md"), b"new file\n"),
                ("force", None, b"1"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER, "force must not 409");
        assert_eq!(
            res.headers().get("location").unwrap().to_str().unwrap(),
            "/vault/force-book/"
        );
        assert_eq!(std::fs::read(dir.join("a.md")).unwrap(), b"v2\n");
        assert_eq!(std::fs::read(dir.join("b.md")).unwrap(), b"new file\n");
        // D-05/D-06 audit: a.md modified + forced + real actor; b.md added;
        // every row of the operation shares ONE event_id.
        let rows_a = poll_vault_changes(&state, "force-book", "a.md").await;
        let row_a = rows_a
            .iter()
            .find(|r| r.1 == "modified")
            .expect("modified row for a.md");
        assert_eq!(row_a.2, "admin@example.com", "actor = uploader");
        assert_eq!(row_a.4, 1, "forced = 1");
        let rows_b = state
            .store
            .vault_changes_for_path("force-book", "b.md", 50)
            .await
            .unwrap();
        let row_b = rows_b.iter().find(|r| r.1 == "added").expect("added row");
        assert_eq!(row_b.4, 1);
        assert_eq!(row_a.3, row_b.3, "one event_id per update operation (D-05)");
        assert!(staging_leftovers(&state, "force-book").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn upload_update_adds_local_only_keeps_server_only() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        seed_upload(&app, &cookie, "Merge Book", &[("MyM/a.md", b"keep me\n")]).await;
        let dir = uploads_dir_for(&state, "merge-book");
        // Re-upload with ONLY b.md (force): b.md is added, a.md untouched —
        // D-02: force never deletes server-only files.
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Merge Book"),
                ("files", Some("MyM/b.md"), b"b\n"),
                ("force", None, b"1"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            std::fs::read(dir.join("a.md")).unwrap(),
            b"keep me\n",
            "server-only file must survive the update"
        );
        assert_eq!(std::fs::read(dir.join("b.md")).unwrap(), b"b\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn upload_update_refused_for_other_users_vault() {
        let (app, state) = test_router().await;
        let admin_cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        seed_upload(
            &app,
            &admin_cookie,
            "Rival Book",
            &[("MyR/a.md", b"mine\n")],
        )
        .await;
        let dir = uploads_dir_for(&state, "rival-book");
        state
            .store
            .create_user("other@x.fr", "test-pass-9f3a", "reader")
            .await
            .unwrap();
        let cookie = login_as(&app, "other@x.fr", "test-pass-9f3a").await;
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Rival Book"),
                ("files", Some("MyR/a.md"), b"stolen\n"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let text = body_text(res).await;
        assert!(
            text.contains("already taken"),
            "existing refusal kept: {text}"
        );
        // No writes: the owner's file is untouched.
        assert_eq!(std::fs::read(dir.join("a.md")).unwrap(), b"mine\n");
        assert!(staging_leftovers(&state, "rival-book").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// REV-15-01 regression: a NON-ADMIN owner must reach the update path on
    /// their own uploaded vault (the old gate used `list_vaults_for`, whose
    /// non-admin branch reads only the never-populated legacy `vault_acl`).
    #[tokio::test]
    async fn upload_update_allowed_for_nonadmin_owner() {
        let (app, state) = test_router().await;
        state
            .store
            .create_user("owner@x.fr", "test-pass-9f3a", "reader")
            .await
            .unwrap();
        let cookie = login_as(&app, "owner@x.fr", "test-pass-9f3a").await;
        seed_upload(&app, &cookie, "Owner Book", &[("MyO/a.md", b"v1\n")]).await;
        let dir = uploads_dir_for(&state, "owner-book");
        // Server-side change after the uploader's copy went stale: a plain
        // re-upload must hit the CONFLICT gate (update path), never the
        // "already taken" creation refusal.
        std::fs::write(dir.join("a.md"), b"server version\n").unwrap();
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Owner Book"),
                ("files", Some("MyO/a.md"), b"v2\n"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        let status = res.status();
        let text = body_text(res).await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "non-admin owner must reach the update path, not: {text}"
        );
        assert!(
            text.contains(r#""status":"conflict""#),
            "conflict JSON for the owner: {text}"
        );
        // Same owner, identical content: clean update lands (303).
        std::fs::write(dir.join("a.md"), b"v2\n").unwrap();
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Owner Book"),
                ("files", Some("MyO/a.md"), b"v2\n"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            res.headers().get("location").unwrap().to_str().unwrap(),
            "/vault/owner-book/"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// REV-15-01 regression (b): fixing the owner gate must NOT open the update
    /// path to a different non-admin — same slug, no ownership: refusal kept.
    #[tokio::test]
    async fn upload_update_refused_for_other_nonadmin_same_slug() {
        let (app, state) = test_router().await;
        state
            .store
            .create_user("owner2@x.fr", "test-pass-9f3a", "reader")
            .await
            .unwrap();
        state
            .store
            .create_user("intruder@x.fr", "test-pass-9f3a", "reader")
            .await
            .unwrap();
        let owner_cookie = login_as(&app, "owner2@x.fr", "test-pass-9f3a").await;
        seed_upload(&app, &owner_cookie, "Mine Book", &[("MyN/a.md", b"mine\n")]).await;
        let dir = uploads_dir_for(&state, "mine-book");
        let intruder_cookie = login_as(&app, "intruder@x.fr", "test-pass-9f3a").await;
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Mine Book"),
                ("files", Some("MyN/a.md"), b"stolen\n"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&intruder_cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let text = body_text(res).await;
        assert!(
            text.contains("already taken"),
            "non-owner refusal kept: {text}"
        );
        assert_eq!(std::fs::read(dir.join("a.md")).unwrap(), b"mine\n");
        assert!(staging_leftovers(&state, "mine-book").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// REV-15-02 regression: the conflict scan must happen UNDER the per-vault
    /// lock. Race simulation (deterministic, no timing gamble): the test holds
    /// the same `vault_lock` the WebDAV PUT handler uses, spawns the update,
    /// then mutates the live file while the update is blocked on the lock —
    /// exactly the window a concurrent PUT lands in. Pre-fix the scan ran
    /// before the lock (identical staged/live content -> no conflict detected)
    /// and the apply silently overwrote the mutation; post-fix the scan runs
    /// under the lock, sees the mutation, and 409s without writing.
    #[tokio::test]
    async fn upload_update_conflict_scan_holds_vault_lock() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        seed_upload(&app, &cookie, "Race Book", &[("MyRace/a.md", b"same\n")]).await;
        let dir = uploads_dir_for(&state, "race-book");
        // Staged tree IDENTICAL to live: the initial scan sees no conflict.
        let staging = state.cfg.data_dir.join("uploads/.staging/race-book-race");
        tokio::fs::create_dir_all(&staging).await.unwrap();
        tokio::fs::write(staging.join("a.md"), b"same\n")
            .await
            .unwrap();

        // Block the update on the per-vault lock BEFORE it can scan+apply.
        // (15-03 pattern: bind the Arc to a local first, then lock.)
        let lock = vault_lock(&state, &dir);
        let guard = lock.lock().await;
        let st = state.clone();
        let (dir_c, staging_c) = (dir.clone(), staging.clone());
        let handle = tokio::spawn(async move {
            finish_upload_update(
                &st,
                "admin@example.com",
                "race-book",
                "Race Book",
                &dir_c,
                &staging_c,
                false,
            )
            .await
        });
        // Let the update reach its lock wait, then land the "WebDAV PUT".
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        std::fs::write(dir.join("a.md"), b"webdav put\n").unwrap();
        drop(guard);

        let res = handle.await.unwrap();
        assert_eq!(
            res.status(),
            StatusCode::CONFLICT,
            "a PUT landing between scan and apply must 409, not be overwritten"
        );
        assert_eq!(
            std::fs::read(dir.join("a.md")).unwrap(),
            b"webdav put\n",
            "no silent overwrite of the concurrent PUT"
        );
        assert!(staging_leftovers(&state, "race-book").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn upload_update_refused_for_git_vault() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        // A git-sourced vault keeps Refresh semantics — no re-upload onto it
        // (D-04), even for the admin who can see it.
        let book = std::env::temp_dir().join("morinet-git-book-upload");
        std::fs::create_dir_all(&book).unwrap();
        state
            .store
            .seed_vault("git-book", "Git Book", &book)
            .await
            .unwrap();
        state
            .store
            .set_vault_source("git-book", "https://example.com/repo.git")
            .await
            .unwrap();
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Git Book"),
                ("files", Some("MyWiki/index.md"), b"# hi\n"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let text = body_text(res).await;
        assert!(text.contains("already taken"), "D-04 refusal kept: {text}");
        assert!(!uploads_dir_for(&state, "git-book").exists());
    }

    #[tokio::test]
    async fn upload_plain_new_vault_regression() {
        // CONF-05: a plain new-vault upload (no force field) behaves exactly
        // as before — register + redirect (mirrors upload_registers_personal_vault).
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Fresh Book"),
                ("files", Some("MyWiki/index.md"), b"# hi\n"),
                ("files", Some("MyWiki/notes/a.md"), b"# a\n"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            res.headers().get("location").unwrap().to_str().unwrap(),
            "/vault/fresh-book/"
        );
        let vaults = state
            .store
            .accessible_vaults("admin@example.com")
            .await
            .unwrap();
        assert!(
            vaults
                .iter()
                .any(|v| v.vault.slug == "fresh-book" && v.personal),
            "uploaded vault is listed as personal"
        );
        assert!(state
            .store
            .vault_source("fresh-book")
            .await
            .unwrap()
            .is_none());
        let dir = uploads_dir_for(&state, "fresh-book");
        assert!(dir.join("index.md").is_file());
        assert!(dir.join("notes/a.md").is_file());
        let res = req(app, "GET", "/vault/fresh-book/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn upload_update_rejects_traversal_path() {
        // Threat model: traversal is refused on the UPDATE path too, before
        // any live write (staging sanitization mirrors the live path).
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        seed_upload(&app, &cookie, "Trav Upd", &[("MyT/a.md", b"ok\n")]).await;
        let dir = uploads_dir_for(&state, "trav-upd");
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Trav Upd"),
                ("files", Some("../../evil.md"), b"x"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let text = body_text(res).await;
        assert!(text.contains("invalid file path"), "error names it: {text}");
        assert_eq!(std::fs::read(dir.join("a.md")).unwrap(), b"ok\n");
        assert!(!dir.join("evil.md").exists());
        assert!(staging_leftovers(&state, "trav-upd").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn delete_my_vault_removes_uploads_dir() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Del Up"),
                ("files", Some("MyWiki/index.md"), b"# hi\n"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert!(uploads_dir_for(&state, "del-up").is_dir());
        let res = req(
            app,
            "POST",
            "/vaults/del-up/delete",
            form_headers(&cookie),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert!(!uploads_dir_for(&state, "del-up").exists());
    }

    #[tokio::test]
    async fn admin_delete_vault_removes_uploads_dir() {
        let (app, state) = test_router().await;
        state
            .store
            .create_user("up@x.fr", "pw", "reader")
            .await
            .unwrap();
        let up_cookie = login_as(&app, "up@x.fr", "pw").await;
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Adm Del"),
                ("files", Some("MyWiki/index.md"), b"# hi\n"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&up_cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert!(uploads_dir_for(&state, "adm-del").is_dir());
        let admin_cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        let res = req(
            app,
            "POST",
            "/admin/vaults/adm-del/delete",
            cookie_hdr(&admin_cookie),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert!(!uploads_dir_for(&state, "adm-del").exists());
    }

    #[tokio::test]
    async fn upload_recovers_orphan_dir() {
        // HIGH-1/LOW-1 regression: an orphan `uploads/<slug>` dir left by a
        // crashed upload (NO vault row owns the slug) must not block the name
        // forever — the upload recovers the dir and registers normally.
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        let orphan = uploads_dir_for(&state, "orphan-book");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("stale.md"), b"stale orphan junk").unwrap();
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Orphan Book"),
                ("files", Some("MyWiki/index.md"), b"# hi\n"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        // The recovered vault serves and the orphan content is gone.
        let res = req(app, "GET", "/vault/orphan-book/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(orphan.join("index.md").is_file());
        assert!(
            !orphan.join("stale.md").exists(),
            "orphan content must be wiped on recovery"
        );
        let _ = std::fs::remove_dir_all(orphan);
    }

    #[tokio::test]
    async fn admin_delete_dotdot_slug_does_not_wipe_data() {
        // MEDIUM-1 regression: matchit matches `/admin/vaults/../delete` with
        // slug = ".." (no normalization), and store.delete_vault is a no-op
        // that still returns Ok — the uploads cleanup must NEVER feed such a
        // slug to remove_dir_all (it would unlink the whole data_dir).
        let (app, state) = test_router().await;
        let admin_cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        let uploads_root = state.cfg.data_dir.join("uploads");
        std::fs::create_dir_all(&uploads_root).unwrap();
        let res = req(
            app,
            "POST",
            "/admin/vaults/../delete",
            cookie_hdr(&admin_cookie),
            None,
        )
        .await;
        // The status code is not the point — the filesystem is.
        let _ = res;
        assert!(
            state.cfg.data_dir.exists(),
            "data_dir must survive a `..` slug delete"
        );
        assert!(
            uploads_root.exists(),
            "uploads root must survive a `..` slug delete"
        );
    }

    // ─── Phase 17 (D-08, SSO-06): password-login regression baseline ──────
    // These tests lock the CURRENT password-login behavior — the exact
    // cookie string, redirect, and 401 path of `login_submit`, plus
    // bootstrap-admin availability — BEFORE any OIDC code exists, so every
    // later wave can prove it did not disturb login. Green at introduction
    // by design (baseline lock, not RED-first).
    mod sso_password_regression {
        use super::*;

        #[tokio::test]
        async fn sso_reg_password_login_mints_exact_session_cookie() {
            let (app, state) = test_router().await;
            let res = req(
                app,
                "POST",
                "/login",
                login_headers(),
                Some(Body::from(
                    "email=admin%40example.com&password=test-pass-9f3a",
                )),
            )
            .await;
            assert_eq!(res.status(), StatusCode::SEE_OTHER);
            assert_eq!(
                res.headers()
                    .get(axum::http::header::LOCATION)
                    .expect("Location on success"),
                "/"
            );
            let set_cookie = res
                .headers()
                .get(SET_COOKIE)
                .expect("SET_COOKIE on successful login")
                .to_str()
                .unwrap()
                .to_string();
            assert!(
                set_cookie.starts_with("morinet_session="),
                "cookie must be named morinet_session: {set_cookie}"
            );
            assert!(
                set_cookie.contains("HttpOnly; Path=/; SameSite=Lax"),
                "cookie attributes must match login_submit verbatim: {set_cookie}"
            );
            let token = set_cookie["morinet_session=".len()..]
                .split(';')
                .next()
                .unwrap();
            let claims = state
                .codec
                .verify(token, unix_now())
                .expect("minted token must verify via the session codec");
            assert_eq!(claims.email, "admin@example.com");
        }

        #[tokio::test]
        async fn sso_reg_password_login_wrong_password_401() {
            let (app, _state) = test_router().await;
            let res = req(
                app,
                "POST",
                "/login",
                login_headers(),
                Some(Body::from(
                    "email=admin%40example.com&password=wrong-password",
                )),
            )
            .await;
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
            assert!(
                res.headers().get(SET_COOKIE).is_none(),
                "failed login must never mint a cookie"
            );
            let body = to_bytes(res.into_body(), 65536).await.unwrap();
            let body = String::from_utf8_lossy(&body);
            assert!(
                body.contains("Forgot your password?"),
                "401 re-renders LOGIN_HTML: {body}"
            );
        }

        #[tokio::test]
        async fn sso_reg_bootstrap_admin_always_available() {
            // SSO-06 / D-07: on an instance with NO admin (IdP outage,
            // accidental demotion), the fallback `admin`/`admin` account is
            // created at boot and can sign in with a password.
            let cfg = test_config();
            let store = Store::connect_memory().await.expect("memory store");
            store.ensure_fallback_admin().await.unwrap();
            let email: Arc<dyn EmailSender> = Arc::new(InMemorySender::new());
            let state: SharedState = Arc::new(AppState {
                codec: SessionCodec::new(cfg.cookie_secret.clone()),
                cfg,
                store,
                email,
                vault_locks: std::sync::Mutex::new(std::collections::HashMap::new()),
                api_rate: std::sync::Mutex::new(std::collections::HashMap::new()),
            });
            let app = build_router_with_email(
                state.cfg.clone(),
                state.store.clone(),
                state.email.clone(),
            );
            let res = req(
                app,
                "POST",
                "/login",
                login_headers(),
                Some(Body::from("email=admin&password=admin")),
            )
            .await;
            assert_eq!(res.status(), StatusCode::SEE_OTHER);
            assert!(
                res.headers().get(SET_COOKIE).is_some(),
                "bootstrap admin login must mint a session cookie"
            );
        }

        #[tokio::test]
        async fn sso_reg_password_login_works_for_reader() {
            // Coexistence groundwork: ordinary reader accounts keep signing in
            // with passwords exactly like the admin does.
            let (app, state) = test_router().await;
            state
                .store
                .create_user("reader@example.com", "reader-pass-1a2b", "reader")
                .await
                .unwrap();
            let res = req(
                app,
                "POST",
                "/login",
                login_headers(),
                Some(Body::from(
                    "email=reader%40example.com&password=reader-pass-1a2b",
                )),
            )
            .await;
            assert_eq!(res.status(), StatusCode::SEE_OTHER);
            let set_cookie = res
                .headers()
                .get(SET_COOKIE)
                .expect("SET_COOKIE on successful reader login")
                .to_str()
                .unwrap()
                .to_string();
            let token = set_cookie["morinet_session=".len()..]
                .split(';')
                .next()
                .unwrap();
            let claims = state
                .codec
                .verify(token, unix_now())
                .expect("reader token verifies");
            assert_eq!(claims.email, "reader@example.com");
        }
    }

    // ---- Phase 18 (plan 18-03): OKF scan hook + badge (OKF-01, OKF-02) ----

    fn okf_hook_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("morinet-okf-{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn okf_page(dir: &std::path::Path, rel: &str, content: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, content).unwrap();
    }

    fn okf_stats(version: Option<&str>, concepts: usize, total: usize) -> crate::okf::OkfStats {
        crate::okf::OkfStats {
            version: version.map(|v| v.to_string()),
            concepts,
            total,
            has_index: true,
            has_log: false,
            scanned_at: 1762400000,
            non_conformant: Vec::new(),
            misses_overflow: 0,
        }
    }

    #[tokio::test]
    async fn okf_scan_helper_writes_stats() {
        let (_app, state) = test_router().await;
        let src = okf_hook_dir("hook");
        okf_page(&src, "concept.md", "---\ntype: concept\n---\n# c\n");
        let book = src.join("book");
        std::fs::create_dir_all(&book).unwrap();
        state
            .store
            .seed_vault("okfhook", "OKF hook", &book)
            .await
            .unwrap();
        record_okf_scan(&state.store, "okfhook", &book)
            .await
            .unwrap();
        let json = state
            .store
            .vault_okf("okfhook")
            .await
            .unwrap()
            .expect("scan wrote stats");
        let stats: crate::okf::OkfStats = serde_json::from_str(&json).unwrap();
        assert_eq!(stats.version.as_deref(), Some("0.1"));
        assert_eq!(stats.concepts, 1);
        let _ = std::fs::remove_dir_all(&src);
    }

    #[tokio::test]
    async fn okf_scan_helper_skips_missing_source_dir() {
        let (_app, state) = test_router().await;
        let src = okf_hook_dir("missing");
        let book = src.join("book");
        std::fs::create_dir_all(&book).unwrap();
        state
            .store
            .seed_vault("okfmiss", "OKF miss", &book)
            .await
            .unwrap();
        // `gone/book` resolves to source dir `gone` which does NOT exist —
        // source_dir_of never checks existence, the is_dir guard must skip.
        let missing = src.join("gone").join("book");
        record_okf_scan(&state.store, "okfmiss", &missing)
            .await
            .unwrap();
        assert!(state.store.vault_okf("okfmiss").await.unwrap().is_none());
        let _ = std::fs::remove_dir_all(&src);
    }

    #[tokio::test]
    async fn okf_scan_helper_fires_on_upload_register() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"OKF Local"),
                ("files", Some("OKFWiki/index.md"), b"# hi\n"),
                (
                    "files",
                    Some("OKFWiki/a.md"),
                    b"---\ntype: concept\n---\n# a\n",
                ),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let json = state
            .store
            .vault_okf("okf-local")
            .await
            .unwrap()
            .expect("register path fired the OKF scan");
        let stats: crate::okf::OkfStats = serde_json::from_str(&json).unwrap();
        assert!(stats.total >= 1, "scan saw the uploaded pages");
        let dir = uploads_dir_for(&state, "okf-local");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn okf_scan_helper_overwrites_on_rerun() {
        let (_app, state) = test_router().await;
        let src = okf_hook_dir("rerun");
        okf_page(&src, "a.md", "---\ntype: concept\n---\n# a\n");
        let book = src.join("book");
        std::fs::create_dir_all(&book).unwrap();
        state
            .store
            .seed_vault("okfrerun", "OKF rerun", &book)
            .await
            .unwrap();
        record_okf_scan(&state.store, "okfrerun", &book)
            .await
            .unwrap();
        // A v0.2 marker key (D-03) on a new concept page flips the version.
        okf_page(
            &src,
            "b.md",
            "---\ntype: concept\nstatus: draft\n---\n# b\n",
        );
        record_okf_scan(&state.store, "okfrerun", &book)
            .await
            .unwrap();
        let json = state.store.vault_okf("okfrerun").await.unwrap().unwrap();
        let stats: crate::okf::OkfStats = serde_json::from_str(&json).unwrap();
        assert_eq!(stats.version.as_deref(), Some("0.2"));
        assert_eq!(stats.concepts, 2);
        let _ = std::fs::remove_dir_all(&src);
    }

    // ---- Phase 22 (plan 22-04): dead-links scan hook (OPS-02, D-09) ----

    /// Fresh temp source dir for the dead-links hook tests (never the real
    /// data/repos or data/ trees — synthetic fixtures only).
    fn dl_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("morinet-deadlinks-hook-{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[tokio::test]
    async fn record_dead_links_scan_writes() {
        let (_app, state) = test_router().await;
        let src = dl_dir("writes");
        okf_page(&src, "index.md", "# Home\n\nSee [[dead-link]].\n");
        let book = src.join("book");
        std::fs::create_dir_all(&book).unwrap();
        state
            .store
            .seed_vault("dlwrites", "DL writes", &book)
            .await
            .unwrap();
        record_dead_links_scan(&state.store, "dlwrites", &book)
            .await
            .unwrap();
        let json = state
            .store
            .vault_dead_links("dlwrites")
            .await
            .unwrap()
            .expect("scan wrote a report");
        let report: crate::dead_links::DeadLinkReport = serde_json::from_str(&json).unwrap();
        assert!(report.total >= 1, "scan saw the dead link: {report:?}");
        assert!(
            report
                .links
                .iter()
                .any(|l| l.target == "dead-link" && l.kind == "missing"),
            "expected a 'missing' entry for dead-link: {report:?}"
        );
        let _ = std::fs::remove_dir_all(&src);
    }

    #[tokio::test]
    async fn record_dead_links_scan_skips_missing_source_dir() {
        let (_app, state) = test_router().await;
        let src = dl_dir("missing");
        let book = src.join("book");
        std::fs::create_dir_all(&book).unwrap();
        state
            .store
            .seed_vault("dlmiss", "DL miss", &book)
            .await
            .unwrap();
        // `gone/book` resolves to source dir `gone` which does NOT exist —
        // source_dir_of never checks existence, the is_dir guard must skip.
        let missing = src.join("gone").join("book");
        record_dead_links_scan(&state.store, "dlmiss", &missing)
            .await
            .unwrap();
        assert!(state
            .store
            .vault_dead_links("dlmiss")
            .await
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(&src);
    }

    #[tokio::test]
    async fn record_dead_links_scan_overwrites_on_rerun() {
        let (_app, state) = test_router().await;
        let src = dl_dir("rerun");
        okf_page(&src, "a.md", "# A\n\n[[stale-dead]]\n");
        let book = src.join("book");
        std::fs::create_dir_all(&book).unwrap();
        state
            .store
            .seed_vault("dlrerun", "DL rerun", &book)
            .await
            .unwrap();
        record_dead_links_scan(&state.store, "dlrerun", &book)
            .await
            .unwrap();
        // Fix the page: the second scan must REPLACE the blob, not accumulate.
        okf_page(&src, "a.md", "# A\n\nfixed, no dead links.\n");
        record_dead_links_scan(&state.store, "dlrerun", &book)
            .await
            .unwrap();
        let json = state
            .store
            .vault_dead_links("dlrerun")
            .await
            .unwrap()
            .unwrap();
        let report: crate::dead_links::DeadLinkReport = serde_json::from_str(&json).unwrap();
        assert_eq!(report.total, 0, "stale report accumulated: {report:?}");
        assert!(report.links.is_empty());
        let _ = std::fs::remove_dir_all(&src);
    }

    #[tokio::test]
    async fn refresh_records_dead_links_e2e() {
        // Criterion 3: a refresh over a vault WITH dead links still SUCCEEDS
        // (303) and leaves a report behind with both kinds present.
        let (app, state) = test_router().await;
        state
            .store
            .create_user("dl@x.fr", "pw", "reader")
            .await
            .unwrap();
        let g = state.store.create_group("free").await.unwrap();
        state.store.set_group_limit(g, Some(2)).await.unwrap();
        state.store.add_group_member(g, "dl@x.fr").await.unwrap();
        let url = wiki_repo("22-04-dl-e2e");
        let headers = load_git_vault(&app, "dl@x.fr", "DL E2E", &url).await;
        // Upstream gains a page with a missing link AND a malformed anchor
        // (the B3Wiki `[[comparisons/...|alias]]` case, synthetic).
        wiki_repo_commit(
            "22-04-dl-e2e",
            "broken.md",
            "# Broken\n\nSee [[missing-page]] and [[comparisons/...|alias]].\n",
        );
        let res = req(app.clone(), "POST", "/vaults/dl-e2e/refresh", headers, None).await;
        assert_eq!(
            res.status(),
            StatusCode::SEE_OTHER,
            "refresh must succeed (303) despite dead links"
        );
        let json = state
            .store
            .vault_dead_links("dl-e2e")
            .await
            .unwrap()
            .expect("refresh recorded a dead-links report");
        let report: crate::dead_links::DeadLinkReport = serde_json::from_str(&json).unwrap();
        assert!(report.total >= 2, "expected >= 2 dead links: {report:?}");
        let kinds: Vec<&str> = report.links.iter().map(|l| l.kind.as_str()).collect();
        assert!(kinds.contains(&"missing"), "kinds: {kinds:?}");
        assert!(
            kinds.contains(&"malformed"),
            "the [[comparisons/...|alias]] case must be malformed: {report:?}"
        );
    }

    #[tokio::test]
    async fn auto_refresh_records_dead_links() {
        // The auto path produces reports through the shared refresh core.
        let store = fixture_store().await;
        let data_dir = temp_data_dir("dl-tick");
        let url = wiki_repo("22-04-dl-tick");
        let repo_dir = data_dir.join("repos").join("dltick");
        std::fs::create_dir_all(repo_dir.parent().unwrap()).unwrap();
        let out = std::process::Command::new("git")
            .args(["clone", "-q", url.as_str(), repo_dir.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(out.status.success(), "fixture clone failed: {out:?}");
        store
            .seed_vault("dltick", "DL Tick", &data_dir.join("dummy"))
            .await
            .unwrap();
        store.set_vault_source("dltick", &url).await.unwrap();
        store
            .set_auto_refresh_secs("dltick", Some(60))
            .await
            .unwrap();
        wiki_repo_commit(
            "22-04-dl-tick",
            "broken.md",
            "# Broken\n\nSee [[missing-page]].\n",
        );
        let n = auto_refresh_tick(&store, &data_dir).await;
        assert_eq!(n, 1, "one due vault refreshed");
        let json = store
            .vault_dead_links("dltick")
            .await
            .unwrap()
            .expect("auto refresh recorded a dead-links report");
        let report: crate::dead_links::DeadLinkReport = serde_json::from_str(&json).unwrap();
        assert!(report.total >= 1, "expected the dead link: {report:?}");
        assert!(
            report
                .links
                .iter()
                .any(|l| l.target == "missing-page" && l.kind == "missing"),
            "{report:?}"
        );
    }

    // ---------- Phase 22 (plan 22-05): report surfaces (D-08, D-10, D-11) ----------

    /// Hand-built D-10 report JSON for the stats-section + banner tests
    /// (synthetic fixtures only — never the real data/ trees).
    fn dl_report_json(total: usize, links: &[(&str, &str, &str)]) -> String {
        let report = crate::dead_links::DeadLinkReport {
            scanned_at: 1762400000, // pinned: 2025-11-06 (epoch_secs_to_utc_date)
            total,
            links: links
                .iter()
                .map(|(t, p, k)| crate::dead_links::DeadLink {
                    target: (*t).to_string(),
                    page: (*p).to_string(),
                    kind: (*k).to_string(),
                })
                .collect(),
        };
        serde_json::to_string(&report).unwrap()
    }

    #[tokio::test]
    async fn stats_shows_dead_links_section() {
        let (app, state) = test_router().await;
        let json = dl_report_json(1, &[("nope", "index.md", "missing")]);
        state
            .store
            .set_vault_dead_links("demo", &json)
            .await
            .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains(r#"<h2 id="dead-links">Dead links</h2>"#),
            "anchored heading: {body}"
        );
        assert!(body.contains("nope"), "target: {body}");
        assert!(body.contains("missing"), "kind: {body}");
        assert!(body.contains("1 dead link(s) found"), "true total: {body}");
        assert!(body.contains("2025-11-06"), "scan date: {body}");
    }

    #[tokio::test]
    async fn stats_dead_links_section_escapes_target() {
        // T-22-23 stored-XSS gate: attacker-controlled vault content in the
        // report must never reach the page as raw HTML.
        let (app, state) = test_router().await;
        let json = dl_report_json(1, &[("<script>alert(1)</script>", "index.md", "missing")]);
        state
            .store
            .set_vault_dead_links("demo", &json)
            .await
            .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(body.contains("&lt;script&gt;"), "escaped target: {body}");
        assert!(
            !body.contains("<script>alert(1)</script>"),
            "raw payload leaked: {body}"
        );
    }

    #[tokio::test]
    async fn stats_dead_links_clean_state() {
        let (app, state) = test_router().await;
        let json = dl_report_json(0, &[]);
        state
            .store
            .set_vault_dead_links("demo", &json)
            .await
            .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains("No dead links found (scanned 2025-11-06)."),
            "clean state: {body}"
        );
    }

    #[tokio::test]
    async fn stats_dead_links_absent_when_never_scanned() {
        // T-22-24: NULL blob (never scanned) → the section is omitted
        // entirely, and the page still renders.
        let (app, _state) = test_router().await;
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            !body.contains("Dead links"),
            "no heading when never scanned: {body}"
        );
        assert!(body.contains("Statistics"), "page still renders: {body}");
    }

    #[tokio::test]
    async fn stats_dead_links_unparseable_renders_nothing() {
        // T-22-24: corrupt blob → defensive serde (the okf_line T-18-03
        // pattern) — section omitted, never a panic, never a 500.
        let (app, state) = test_router().await;
        state
            .store
            .set_vault_dead_links("demo", "{not json at all")
            .await
            .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            !body.contains("Dead links"),
            "corrupt blob renders nothing: {body}"
        );
    }

    #[tokio::test]
    async fn stats_dead_links_overflow_note() {
        // total keeps the TRUE count beyond the cap; the section shows
        // "+{n} more not shown" when total > links.len().
        let (app, state) = test_router().await;
        let links: Vec<(String, String, String)> = (0..200)
            .map(|i| {
                (
                    format!("dead-{i}"),
                    "index.md".to_string(),
                    "missing".to_string(),
                )
            })
            .collect();
        let refs: Vec<(&str, &str, &str)> = links
            .iter()
            .map(|(t, p, k)| (t.as_str(), p.as_str(), k.as_str()))
            .collect();
        let json = dl_report_json(250, &refs);
        state
            .store
            .set_vault_dead_links("demo", &json)
            .await
            .unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains("250 dead link(s) found"),
            "true total: {body}"
        );
        assert!(
            body.contains("+50 more not shown."),
            "overflow note: {body}"
        );
    }

    #[tokio::test]
    async fn sharee_stats_hide_dead_links() {
        // T-22-27: the sharee early-return precedes the owner panel —
        // structurally, a sharee can never reach the Dead links section.
        let (app, state) = test_router().await;
        seed_owner_and_shared_share(&state, "reader").await;
        let json = dl_report_json(3, &[("secret-target", "index.md", "missing")]);
        state
            .store
            .set_vault_dead_links("demo", &json)
            .await
            .unwrap();
        state
            .store
            .log_access("pal@example.com", "demo", "web", "index.html")
            .await
            .unwrap();
        let cookie = login_as(&app, "pal@example.com", "pw").await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            !body.contains("Dead links"),
            "no section for sharee: {body}"
        );
        assert!(
            !body.contains("secret-target"),
            "no target leak to sharee: {body}"
        );
    }

    /// Seed a personal vault (the owner-gated banner audience) whose book
    /// dir holds `page` as index.html, with an optional dead-links report.
    async fn seed_banner_vault(
        state: &SharedState,
        slug: &str,
        owner: &str,
        page: &str,
        report: Option<&str>,
    ) {
        state
            .store
            .create_user(owner, "pw", "reader")
            .await
            .unwrap();
        let dir = std::env::temp_dir().join(format!("morinet-dlb-{slug}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), page).unwrap();
        state
            .store
            .create_personal_vault(owner, slug, "DL Banner", &dir)
            .await
            .unwrap();
        if let Some(json) = report {
            state.store.set_vault_dead_links(slug, json).await.unwrap();
        }
    }

    #[test]
    fn vault_chrome_banner_inserted_after_body() {
        let banner = dead_links_banner_html("demo", 3);
        let page = MDBOOK_PAGE.to_string();
        let with = inject_vault_chrome(page.clone().into_bytes(), false, "", Some(&banner));
        let without = inject_vault_chrome(page.into_bytes(), false, "", None);
        let with_s = String::from_utf8(with).unwrap();
        let without_s = String::from_utf8(without).unwrap();
        assert!(
            with_s.contains(r#"<div id="morinet-dead-links""#),
            "banner div: {with_s}"
        );
        assert!(
            with_s.contains(r#"href="/vault/demo/stats#dead-links""#),
            "anchor link: {with_s}"
        );
        assert!(with_s.contains("3 dead link(s)"), "total: {with_s}");
        // Inserted immediately after the <body> opening tag.
        let body_tag_end = with_s.find("<body>").unwrap() + "<body>".len();
        assert!(
            with_s[body_tag_end..].starts_with(r#"<div id="morinet-dead-links""#),
            "banner sits right after <body>: {with_s}"
        );
        // None → byte-identical to the no-banner baseline.
        assert_eq!(
            with_s.replace(&banner, ""),
            without_s,
            "the banner is the only delta"
        );
    }

    #[test]
    fn vault_chrome_banner_survives_early_return() {
        // Converted vault: the page already wires zoom.css + morinet.js, so
        // the chrome pass skips — the banner pass is INDEPENDENT and must
        // still run (mirrors display_options_runs_on_chrome_early_return_page).
        let page = MDBOOK_PAGE.replace(
            "</head>",
            "<link rel=\"stylesheet\" href=\"theme/zoom.css\"><script src=\"theme/morinet.js\"></script></head>",
        );
        let banner = dead_links_banner_html("demo", 1);
        let out = inject_vault_chrome(page.into_bytes(), false, "", Some(&banner));
        let body = String::from_utf8(out).unwrap();
        assert!(
            body.contains("morinet-dead-links"),
            "banner present despite chrome early-return: {body}"
        );
        assert!(
            !body.contains("morinet-zoom"),
            "chrome not injected twice: {body}"
        );
    }

    #[test]
    fn vault_chrome_banner_skipped_without_body_tag() {
        // T-22-25: no <body> tag → skip the banner defensively, never panic.
        let page = "<html><head><title>x</title></head></html>".to_string();
        let banner = dead_links_banner_html("demo", 2);
        let out = inject_vault_chrome(page.into_bytes(), false, "", Some(&banner));
        let body = String::from_utf8(out).unwrap();
        assert!(
            !body.contains("morinet-dead-links"),
            "no banner without <body>: {body}"
        );
    }

    #[test]
    fn legacy_chrome_injected_only_on_converted_html() {
        // Distinctive first-line comment of assets/legacy-chrome-i18n.js
        // (LEGACY_CHROME_I18N_JS) — literal sentinel, not the const, so the
        // test pins the shim file's actual content.
        const SHIM_SENTINEL: &str =
            "Localize MoriNet controls in books containing an older generated morinet.js.";

        // Converted vault: the page already references theme/morinet.js, so
        // PASS 1 skips the chrome but inlines the legacy i18n shim just
        // before </body>; the original script tag is never modified.
        let converted = MDBOOK_PAGE.replace(
            "</head>",
            "<script src=\"theme/morinet.js\"></script></head>",
        );
        let out = inject_vault_chrome(converted.into_bytes(), false, "light", None);
        let body = String::from_utf8(out).unwrap();
        assert!(
            body.contains(SHIM_SENTINEL),
            "legacy i18n shim inlined on converted page: {body}"
        );
        assert!(
            body.contains("<script src=\"theme/morinet.js\"></script>"),
            "original morinet.js script tag preserved: {body}"
        );
        let shim_pos = body.find(SHIM_SENTINEL).unwrap();
        let body_pos = body.rfind("</body>").unwrap();
        assert!(shim_pos < body_pos, "shim injected before </body>: {body}");

        // Native vault: no theme/ references at all → the chrome
        // (zoom.css + morinet.js) is inlined, but NO legacy shim.
        let native = "<html><head><title>native</title></head><body><p>hi</p></body></html>";
        let out = inject_vault_chrome(native.as_bytes().to_vec(), false, "light", None);
        let body = String::from_utf8(out).unwrap();
        assert!(
            !body.contains(SHIM_SENTINEL),
            "no legacy shim on native page: {body}"
        );
        assert!(
            body.contains("#km-zoom-bar"),
            "zoom.css inlined on native page: {body}"
        );
    }

    #[tokio::test]
    async fn vault_chrome_banner_owner_sees() {
        // e2e: a personal vault with a populated report (total > 0) shows
        // the banner to its owner on /vault/{slug}/.
        let (app, state) = test_router().await;
        let json = dl_report_json(
            2,
            &[
                ("gone", "index.md", "missing"),
                ("bad/...", "a.md", "malformed"),
            ],
        );
        seed_banner_vault(&state, "dlown", "own@example.com", MDBOOK_PAGE, Some(&json)).await;
        let cookie = login_as(&app, "own@example.com", "pw").await;
        let res = req(app, "GET", "/vault/dlown/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            body.contains("morinet-dead-links"),
            "owner sees the banner: {body}"
        );
        assert!(
            body.contains(r#"href="/vault/dlown/stats#dead-links""#),
            "anchor link to the report: {body}"
        );
        assert!(body.contains("2 dead link(s)"), "total in banner: {body}");
    }

    #[tokio::test]
    async fn vault_chrome_banner_reader_absent() {
        // T-22-27: personal == false → the fetch is skipped entirely and the
        // banner never renders (asserted via absence, not call counting).
        let (app, state) = test_router().await;
        let json = dl_report_json(2, &[("gone", "index.md", "missing")]);
        seed_banner_vault(
            &state,
            "dlread",
            "ownr@example.com",
            MDBOOK_PAGE,
            Some(&json),
        )
        .await;
        state
            .store
            .create_user("palr@example.com", "pw", "reader")
            .await
            .unwrap();
        state
            .store
            .share_vault("dlread", "palr@example.com", "reader")
            .await
            .unwrap();
        let cookie = login_as(&app, "palr@example.com", "pw").await;
        let res = req(app, "GET", "/vault/dlread/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            !body.contains("morinet-dead-links"),
            "sharee must not see the banner: {body}"
        );
    }

    #[tokio::test]
    async fn vault_chrome_banner_clean_vault_absent() {
        // total == 0 → the banner disappears on the next clean scan.
        let (app, state) = test_router().await;
        let json = dl_report_json(0, &[]);
        seed_banner_vault(
            &state,
            "dlclean",
            "ownc@example.com",
            MDBOOK_PAGE,
            Some(&json),
        )
        .await;
        let cookie = login_as(&app, "ownc@example.com", "pw").await;
        let res = req(app, "GET", "/vault/dlclean/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_text(res).await;
        assert!(
            !body.contains("morinet-dead-links"),
            "clean report → no banner: {body}"
        );
    }

    #[test]
    fn okf_badge_html_none_when_unscanned() {
        assert_eq!(okf_badge_html(None), "");
    }

    #[test]
    fn okf_badge_html_v02_string_exact() {
        let json = serde_json::to_string(&okf_stats(Some("0.2"), 42, 45)).unwrap();
        let html = okf_badge_html(Some(&json));
        assert!(html.contains("OKF v0.2 — 42/45 concepts"), "{html}");
        assert!(
            html.contains(r#"<summary class="menu-btn" style="white-space:nowrap">"#),
            "{html}"
        );
        assert!(html.contains("<details"), "{html}");
    }

    #[test]
    fn okf_badge_html_not_a_bundle() {
        let json = serde_json::to_string(&okf_stats(None, 0, 3)).unwrap();
        let html = okf_badge_html(Some(&json));
        assert!(html.contains("not an OKF bundle"), "{html}");
        assert!(
            html.contains(r#"<summary class="menu-btn" style="white-space:nowrap">"#),
            "{html}"
        );
    }

    #[test]
    fn okf_badge_html_unparseable_is_empty() {
        // T-18-03: hostile/corrupted okf_json renders nothing, never HTML.
        assert_eq!(okf_badge_html(Some("garbage")), "");
    }

    // Phase 21 (UI-01 / D-02, D-04): the badge is a clickable <details>.
    #[test]
    fn okf_badge_html_escapes_nonconformant_paths() {
        // T-21-01: stored-XSS gate — attacker-controlled filenames escape.
        let mut s = okf_stats(Some("0.2"), 4, 5);
        s.non_conformant = vec!["a/<script>x</script>.md".to_string()];
        let html = okf_badge_html(Some(&serde_json::to_string(&s).unwrap()));
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(!html.contains("<script>"), "{html}");
    }

    #[test]
    fn okf_badge_html_overflow_shows_plus_n_more() {
        let mut s = okf_stats(Some("0.2"), 4, 300);
        s.non_conformant = vec!["u.md".to_string(); 200];
        s.misses_overflow = 5;
        let html = okf_badge_html(Some(&serde_json::to_string(&s).unwrap()));
        assert!(html.contains("+5 more"), "{html}");
    }

    #[test]
    fn okf_badge_html_not_bundle_explains_reasons() {
        let mut s = okf_stats(None, 0, 3);
        s.has_index = false;
        let html = okf_badge_html(Some(&serde_json::to_string(&s).unwrap()));
        assert!(html.contains("missing index.md"), "{html}");
        assert!(html.contains("no concepts (0/3)"), "{html}");
        assert!(
            html.contains("<summary class=\"menu-btn\" style=\"white-space:nowrap\">"),
            "{html}"
        );
    }

    #[test]
    fn okf_badge_html_old_json_renders() {
        // D-01 backward-compat: pre-phase rows (no new keys) still render.
        let old = r#"{"version":"0.2","concepts":4,"total":4,"has_index":true,"has_log":true,"scanned_at":1763000000}"#;
        let html = okf_badge_html(Some(old));
        assert!(html.contains("OKF v0.2 — 4/4 concepts"), "{html}");
        assert!(html.contains("<details"), "{html}");
    }

    #[test]
    fn okf_badge_pill_stays_on_one_line() {
        // Phase 21 UAT ("pb de look"): in narrow rows the flex row squeezed
        // the pill, the text wrapped, and the 999px radius turned it into an
        // egg/circle. The summary must stay on one line and the details must
        // not shrink (inline styles — zero-new-CSS convention, cf. d564f0c).
        // UAT follow-up: the panel opens as a popup (menu/menu-body pattern,
        // like the account menu) instead of pushing the vault rows apart.
        let s = okf_stats(Some("0.2"), 4, 5);
        let html = okf_badge_html(Some(&serde_json::to_string(&s).unwrap()));
        assert!(
            html.contains(r#"<details class="menu" style="flex-shrink:0">"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<summary class="menu-btn" style="white-space:nowrap">"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<div class="menu-body">"#),
            "panel content must live in the popup body: {html}"
        );
        // Same for the not-a-bundle arm.
        let mut s2 = okf_stats(None, 0, 3);
        s2.has_index = false;
        let html2 = okf_badge_html(Some(&serde_json::to_string(&s2).unwrap()));
        assert!(
            html2.contains(r#"<details class="menu" style="flex-shrink:0">"#),
            "{html2}"
        );
        assert!(html2.contains(r#"<div class="menu-body">"#), "{html2}");
    }

    #[test]
    fn okf_badge_detail_lines_stack_instead_of_running_together() {
        // Phase 21 UAT: the inline <small> metadata ran together in the
        // expanded panel ("...log.md: presentscanned 2026-11-22non-...").
        // Each line must be its own block.
        let s = okf_stats(Some("0.2"), 4, 5);
        let html = okf_badge_html(Some(&serde_json::to_string(&s).unwrap()));
        assert!(html.contains(r#"<small style="display:block">"#), "{html}");
        assert!(
            !html.contains("<small>"),
            "no bare inline <small> may remain in the panel: {html}"
        );
    }

    #[test]
    fn fmt_date_formats() {
        // DEBT-1 regression: day-of-month must come from day-of-year, not
        // day-of-era (Hinnant civil_from_days). Pinned against UTC dates.
        assert_eq!(fmt_date(0), "1970-01-01");
        assert_eq!(fmt_date(1_762_400_000), "2025-11-06");
        assert_eq!(fmt_date(951_782_400), "2000-02-29");
        assert_eq!(fmt_date(1_709_164_800), "2024-02-29");
        assert_eq!(fmt_date(2_147_483_647), "2038-01-19");
    }

    #[test]
    fn epoch_secs_to_utc_date_formats() {
        assert_eq!(epoch_secs_to_utc_date(1762400000), "2025-11-06");
        assert_eq!(epoch_secs_to_utc_date(0), "1970-01-01");
    }

    #[tokio::test]
    async fn home_page_shows_okf_badge() {
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        let json = serde_json::to_string(&okf_stats(Some("0.2"), 42, 45)).unwrap();
        state.store.set_vault_okf("demo", &json).await.unwrap();
        let res = req(app, "GET", "/", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(body.contains("OKF v0.2 — 42/45 concepts"), "{body}");
    }

    #[tokio::test]
    async fn home_page_shows_okf_badge_on_shared_rows() {
        // DEBT-3: "Shared with me" rows render the badge through the same
        // vault_row path as owned rows.
        let (app, state) = test_router().await;
        state
            .store
            .create_user("bob@example.com", "pw", "reader")
            .await
            .unwrap();
        state
            .store
            .share_vault("demo", "bob@example.com", "reader")
            .await
            .unwrap();
        let json = serde_json::to_string(&okf_stats(Some("0.2"), 7, 8)).unwrap();
        state.store.set_vault_okf("demo", &json).await.unwrap();
        let cookie = login_as(&app, "bob@example.com", "pw").await;
        let res = req(app, "GET", "/", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(body.contains("Demo vault"), "shared row present: {body}");
        assert!(
            body.contains("OKF v0.2 — 7/8 concepts"),
            "shared row must show the badge: {body}"
        );
    }

    #[tokio::test]
    async fn okf_scan_helper_fires_on_upload_update() {
        // DEBT-4: the finish_upload_update arm re-scans and OVERWRITES
        // okf_json when the tree changes (force=1 apply path).
        let (app, state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        seed_upload(
            &app,
            &cookie,
            "Upd Book",
            &[("Upd/a.md", b"---\ntype: concept\n---\n# a\n")],
        )
        .await;
        let first: crate::okf::OkfStats = serde_json::from_str(
            &state
                .store
                .vault_okf("upd-book")
                .await
                .unwrap()
                .expect("register path scanned"),
        )
        .unwrap();
        assert_eq!(first.concepts, 1);
        let body = multipart_body(
            "bnd",
            &[
                ("name", None, b"Upd Book"),
                ("files", Some("Upd/a.md"), b"---\ntype: concept\n---\n# a\n"),
                ("files", Some("Upd/b.md"), b"---\ntype: concept\n---\n# b\n"),
                ("force", None, b"1"),
            ],
        );
        let res = req(
            app,
            "POST",
            "/vaults/upload",
            multipart_headers(&cookie, "bnd"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let second: crate::okf::OkfStats = serde_json::from_str(
            &state
                .store
                .vault_okf("upd-book")
                .await
                .unwrap()
                .expect("update path re-scanned"),
        )
        .unwrap();
        assert_eq!(second.concepts, 2, "update arm must overwrite stats");
        assert_eq!(second.total, 2);
    }

    #[tokio::test]
    async fn home_page_no_badge_when_never_scanned() {
        let (app, _state) = test_router().await;
        let cookie = login_as(&app, "admin@example.com", "test-pass-9f3a").await;
        let res = req(app, "GET", "/", cookie_hdr(&cookie), None).await;
        let body = body_text(res).await;
        assert!(body.contains("Demo vault"));
        assert!(
            !body.contains("OKF v0"),
            "no badge for a never-scanned vault"
        );
    }

    // ---------- Phase 18 (18-04): OKF bundle export (OKF-03, D-06) ----------

    #[tokio::test]
    async fn export_zip_requires_access() {
        let (app, state) = test_router().await;
        state
            .store
            .create_user("bob@example.com", "pw", "reader")
            .await
            .unwrap();
        let cookie = login_as(&app, "bob@example.com", "pw").await;
        let res = req(
            app,
            "GET",
            "/vault/demo/okf-export.zip",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        // Phase 16 rule (D-06): invisible vault is 404, never 403.
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let body = body_text(res).await;
        assert_eq!(body, "vault not found");
    }

    #[tokio::test]
    async fn export_zip_unknown_vault_404() {
        let (app, _state) = test_router().await;
        let cookie = login_cookie(&app).await;
        let res = req(
            app,
            "GET",
            "/vault/no-such-vault/okf-export.zip",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        // Identical collapsed shape (T-18-09): no slug enumeration.
        assert_eq!(body_text(res).await, "vault not found");
    }

    #[tokio::test]
    async fn export_zip_streams_bundle() {
        let (app, _state) = test_router().await;
        // The fixture vault's source dir (book_path is not a `book` dir, so
        // source_dir_of resolves to the dir itself).
        let src = std::env::temp_dir().join(format!("morinet-vault-{}", std::process::id()));
        std::fs::write(src.join("export-note.md"), "# Exported\n").unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(
            app,
            "GET",
            "/vault/demo/okf-export.zip",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(axum::http::header::CONTENT_TYPE).unwrap(),
            "application/zip"
        );
        assert_eq!(
            res.headers()
                .get(axum::http::header::CONTENT_DISPOSITION)
                .unwrap(),
            "attachment; filename=\"demo-okf.zip\""
        );
        let bytes = to_bytes(res.into_body(), 16 * 1024 * 1024).await.unwrap();
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
        let names: Vec<String> = (0..z.len())
            .map(|i| z.by_index(i).unwrap().name().unwrap().to_string())
            .collect();
        assert!(names.contains(&"export-note.md".to_string()), "{names:?}");
    }

    #[tokio::test]
    async fn export_waits_for_semaphore_permit() {
        // SEC N-18-01: exports queue behind EXPORT_SEMAPHORE instead of
        // buffering unbounded copies of the vault in parallel.
        let (app, _state) = test_router().await;
        let src = std::env::temp_dir().join(format!("morinet-vault-{}", std::process::id()));
        std::fs::write(src.join("export-note.md"), "# Exported\n").unwrap();
        let cookie = login_cookie(&app).await;
        // Saturate the pool BEFORE starting the export: it must queue.
        let p1 = EXPORT_SEMAPHORE.acquire().await.unwrap();
        let _p2 = EXPORT_SEMAPHORE.acquire().await.unwrap();
        let mut handle = tokio::spawn(async move {
            req(
                app,
                "GET",
                "/vault/demo/okf-export.zip",
                cookie_hdr(&cookie),
                None,
            )
            .await
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut handle)
                .await
                .is_err(),
            "export must not complete while all permits are held"
        );
        drop(p1);
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), handle)
            .await
            .expect("export proceeds once a permit frees")
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn export_zip_build_failure_is_bare_500() {
        // DEBT-2: builder failure (unreadable file → read error) answers a
        // bare 500 with no filesystem path in the body (REV-18 M-01).
        // FLAKE FIX: the 0o000 file lives in a DEDICATED vault dir (unique
        // per run, seed_locked_fixture pattern) — the shared demo fixture
        // must never contain a 0o000 file, or sibling export tests whose zip
        // build overlaps this chmod window fail spuriously with 500
        // ("Permission denied"). That was the export_* suite flake.
        use std::os::unix::fs::PermissionsExt;
        let (app, state) = test_router().await;
        let src = std::env::temp_dir().join(format!(
            "morinet-vault-{}-buildfail-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&src).unwrap();
        state
            .store
            .seed_vault("locky", "Locked export fixture", &src)
            .await
            .unwrap();
        let locked = src.join("locked.md");
        std::fs::write(&locked, "# locked\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let cookie = login_cookie(&app).await;
        let res = req(
            app,
            "GET",
            "/vault/locky/okf-export.zip",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        // Restore permissions before asserting so a failure cannot poison
        // the shared fixture dir for sibling export tests.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = body_text(res).await;
        assert!(
            !body.contains("morinet-vault") && !body.contains("locked.md"),
            "error body must not leak paths: {body}"
        );
        std::fs::remove_file(&locked).ok();
    }

    #[tokio::test]
    async fn export_link_in_stats_panel() {
        let (app, _state) = test_router().await;
        let cookie = login_cookie(&app).await;
        let res = req(app, "GET", "/vault/demo/stats", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(body_text(res).await.contains("okf-export.zip"));
    }

    #[test]
    fn branding_color_valid_accepts_hash_plus_six_hex_digits() {
        assert!(branding_color_valid("#000000"));
        assert!(branding_color_valid("#ffffff"));
        assert!(branding_color_valid("#1a2B3c"));
        assert!(branding_color_valid("#ABCDEF"));
        assert!(branding_color_valid("#123abc"));
    }

    #[test]
    fn branding_color_valid_rejects_malformed_values() {
        assert!(!branding_color_valid(""));
        assert!(!branding_color_valid("#"));
        assert!(!branding_color_valid("123456")); // missing '#'
        assert!(!branding_color_valid("#12345")); // too short
        assert!(!branding_color_valid("#1234567")); // too long
        assert!(!branding_color_valid("#12 456")); // space inside
        assert!(!branding_color_valid("#12345g")); // non-hex digit
        assert!(!branding_color_valid("#12345G")); // 'G' is not hex
        assert!(!branding_color_valid(" #123456")); // leading space
        assert!(!branding_color_valid("#123456\n")); // trailing newline
        assert!(!branding_color_valid("#１２３４５６")); // full-width digits
    }

    #[test]
    fn branding_image_type_recognizes_png_jpeg_webp_signatures() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
        assert_eq!(branding_image_type(&png), Some("image/png"));

        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        assert_eq!(branding_image_type(&jpeg), Some("image/jpeg"));

        // RIFF....WEBP: bytes 4..8 are the chunk size and are ignored.
        let webp = b"RIFF\x24\x00\x00\x00WEBPVP8 ";
        assert_eq!(branding_image_type(webp), Some("image/webp"));
    }

    #[test]
    fn branding_image_type_rejects_other_formats_truncated_and_oversize() {
        // GIF and BMP signatures are not accepted.
        assert_eq!(branding_image_type(b"GIF89a\x01\x00\x01\x00"), None);
        assert_eq!(branding_image_type(b"BM\x00\x00\x00\x00"), None);
        // SVG is text: signature sniffing must never accept it.
        assert_eq!(
            branding_image_type(b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"),
            None
        );
        // Empty input and truncated signatures.
        assert_eq!(branding_image_type(&[]), None);
        assert_eq!(branding_image_type(&[0x89, b'P', b'N', b'G']), None);
        assert_eq!(branding_image_type(&[0xFF, 0xD8]), None);
        assert_eq!(branding_image_type(b"RIFF\x00\x00\x00\x00WAVE"), None); // RIFF but not WEBP
                                                                            // Strictly over 512 KiB is rejected, even with a valid PNG signature.
        let mut big = vec![0u8; BRANDING_IMAGE_MAX_BYTES + 1];
        big[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        assert_eq!(branding_image_type(&big), None);
        // Exactly 512 KiB with a valid signature is still accepted.
        let mut exact = vec![0u8; BRANDING_IMAGE_MAX_BYTES];
        exact[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        assert_eq!(branding_image_type(&exact), Some("image/png"));
    }

    // ── Phase 22: admin branding route integration tests ──────────────────

    /// Multipart headers for `POST /admin/branding`: session cookie, multipart
    /// content type and the Origin gate header.
    fn branding_headers(cookie: &str, boundary: &str, origin: &str) -> HeaderMap {
        let mut h = multipart_headers(cookie, boundary);
        h.insert(axum::http::header::ORIGIN, origin.parse().unwrap());
        h
    }

    /// Synthetic 1x1 transparent PNG (signature + IHDR + IDAT + IEND).
    const PNG_1X1: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, // signature
        0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R', // IHDR
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, // 1x1
        0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, // RGBA + CRC
        0x00, 0x00, 0x00, 0x0B, b'I', b'D', b'A', b'T', // IDAT
        0x78, 0x9C, 0x63, 0x60, 0x00, 0x02, 0x00, 0x00, 0x05, 0x00, 0x01, 0x7A, 0x5E, 0xAB,
        0x3F, // IDAT CRC
        0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82, // IEND
    ];

    #[test]
    fn branding_image_decode_rejects_corruption() {
        // The valid reference image decodes.
        assert!(branding_image_decodes(PNG_1X1));

        // Truncated to the first 33 bytes: signature + IHDR only, no IDAT/IEND.
        assert!(!branding_image_decodes(&PNG_1X1[..33]));

        // One byte flipped inside the IDAT zlib stream (offset 41, the zlib
        // CMF byte 0x78): the zlib header check fails, so decoding must fail.
        let mut corrupted = PNG_1X1.to_vec();
        corrupted[41] ^= 0xFF;
        assert!(!branding_image_decodes(&corrupted));

        // SVG is not a decodable raster format for this gate.
        assert!(!branding_image_decodes(
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"
        ));
    }

    #[test]
    fn branding_image_decode_checks_dimensions() {
        use image::ImageEncoder as _;

        fn encode(width: u32, height: u32, color: image::ExtendedColorType, len: usize) -> Vec<u8> {
            let mut buf = std::io::Cursor::new(Vec::new());
            image::codecs::png::PngEncoder::new(&mut buf)
                .write_image(&vec![0u8; len], width, height, color)
                .expect("encode PNG");
            buf.into_inner()
        }

        // A valid encoder-produced PNG decodes.
        let ok = encode(3, 2, image::ExtendedColorType::Rgba8, 3 * 2 * 4);
        assert!(branding_image_decodes(&ok));

        // Width over the 4096 limit.
        let wide = encode(4097, 1, image::ExtendedColorType::Rgba8, 4097 * 4);
        assert!(!branding_image_decodes(&wide));

        // Height over the 4096 limit.
        let tall = encode(1, 4097, image::ExtendedColorType::Rgba8, 4097 * 4);
        assert!(!branding_image_decodes(&tall));

        // Pixel count over the 16_000_000 cap (4096 x 4000 grayscale).
        let huge = encode(4096, 4000, image::ExtendedColorType::L8, 4096 * 4000);
        assert!(!branding_image_decodes(&huge));
    }

    #[tokio::test]
    async fn branding_invalid_revision_does_not_mutate() {
        let (app, state) = test_router().await;
        let cookie = login_cookie(&app).await;
        let initial = SiteBranding {
            site_name: "Original".into(),
            logo_position: "left".into(),
            ..Default::default()
        };
        state.store.save_site_branding(&initial).await.unwrap();
        for revisions in [
            vec![b"-1".as_slice()],
            vec![b"9223372036854775808".as_slice()],
            vec![b"1".as_slice(), b"1".as_slice()],
        ] {
            let mut fields: Vec<(&str, Option<&str>, &[u8])> = vec![
                ("site_name", None, b"Changed"),
                ("logo", None, b""),
                ("logo_position", None, b"left"),
                ("background_color", None, b"#ffffff"),
                ("foreground_color", None, b"#1c1e21"),
                ("accent_color", None, b"#0b57d0"),
            ];
            fields.extend(revisions.into_iter().map(|value| ("revision", None, value)));
            let response = req(
                app.clone(),
                "POST",
                "/admin/branding",
                branding_headers(&cookie, "bnd", "http://localhost:8080"),
                Some(Body::from(multipart_body("bnd", &fields))),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let saved = state.store.get_site_branding().await.unwrap().unwrap();
            assert_eq!(saved.site_name, "Original");
            assert_eq!(saved.revision, 1);
        }
    }

    #[tokio::test]
    async fn branding_stale_form_cannot_overwrite_saved_settings() {
        let (app, state) = test_router().await;
        let cookie = login_cookie(&app).await;
        let initial_page = req(
            app.clone(),
            "GET",
            "/admin/branding",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        assert!(body_text(initial_page)
            .await
            .contains("name=\"revision\" value=\"0\""));
        let body = |name: &'static [u8], with_logo: bool| {
            let (filename, logo): (Option<&str>, &[u8]) = if with_logo {
                (Some("logo.png"), PNG_1X1)
            } else {
                (None, b"")
            };
            multipart_body(
                "bnd",
                &[
                    ("revision", None, b"0"),
                    ("site_name", None, name),
                    ("site_language", None, b"fr"),
                    ("logo", filename, logo),
                    ("logo_position", None, b"left"),
                    ("background_color", None, b"#ffffff"),
                    ("foreground_color", None, b"#1c1e21"),
                    ("accent_color", None, b"#0b57d0"),
                ],
            )
        };
        let headers = || branding_headers(&cookie, "bnd", "http://localhost:8080");
        let first = req(
            app.clone(),
            "POST",
            "/admin/branding",
            headers(),
            Some(Body::from(body(b"First", true))),
        )
        .await;
        assert_eq!(
            first.status(),
            StatusCode::SEE_OTHER,
            "first form must save"
        );
        let stale = req(
            app.clone(),
            "POST",
            "/admin/branding",
            headers(),
            Some(Body::from(body(b"Stale", false))),
        )
        .await;
        assert_eq!(
            stale.status(),
            StatusCode::CONFLICT,
            "stale form must be rejected"
        );
        let saved = state.store.get_site_branding().await.unwrap().unwrap();
        assert_eq!(saved.site_name, "First");
        assert_eq!(saved.logo_data.as_deref(), Some(PNG_1X1));
        assert_eq!(saved.logo_mime.as_deref(), Some("image/png"));
        assert_eq!(saved.revision, 1);
        let current_page = req(app, "GET", "/admin/branding", cookie_hdr(&cookie), None).await;
        assert!(body_text(current_page)
            .await
            .contains("name=\"revision\" value=\"1\""));
    }

    #[tokio::test]
    async fn branding_stylesheet_validates_values_and_disables_cache() {
        let (app, state) = test_router().await;
        let response = req(
            app.clone(),
            "GET",
            "/assets/style.css",
            HeaderMap::new(),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
        assert_eq!(body_text(response).await, STYLE_CSS);

        let mut branding = crate::store::SiteBranding {
            logo_position: "left".into(),
            background_color: Some("#ffffff".into()),
            foreground_color: Some("#1c1e21".into()),
            accent_color: Some("#0b57d0".into()),
            ..Default::default()
        };
        state.store.save_site_branding(&branding).await.unwrap();
        let response = req(
            app.clone(),
            "GET",
            "/assets/style.css",
            HeaderMap::new(),
            None,
        )
        .await;
        let css = body_text(response).await;
        assert!(css.contains(":root,body.admin{--bg:#ffffff;--text:#1c1e21;--accent:#0b57d0;"));

        branding.accent_color = Some("#123456;}body{display:none".into());
        state.store.save_site_branding(&branding).await.unwrap();
        let response = req(app, "GET", "/assets/style.css", HeaderMap::new(), None).await;
        assert_eq!(body_text(response).await, STYLE_CSS);
    }

    #[tokio::test]
    async fn branding_admin_roundtrip() {
        let (app, _state) = test_router().await;
        let cookie = login_cookie(&app).await;

        // 1) Valid multipart save: PNG logo, position right, valid colors,
        //    Origin matching the configured base_url.
        let body = multipart_body(
            "bnd",
            &[
                ("logo", Some("logo.png"), PNG_1X1),
                ("logo_position", None, b"right"),
                ("background_color", None, b"#112233"),
                ("foreground_color", None, b"#445566"),
                ("accent_color", None, b"#778899"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/admin/branding",
            branding_headers(&cookie, "bnd", "http://localhost:8080"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers().get("location").unwrap(), "/admin/branding");

        // 2) GET /admin/branding is pre-filled from the stored row.
        let res = req(
            app.clone(),
            "GET",
            "/admin/branding",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let page = body_text(res).await;
        assert!(
            page.contains(r#"<option value="right" selected>Right</option>"#),
            "position right selected: {page}"
        );
        assert!(
            page.contains(r##"name="background_color" value="#112233""##),
            "bg prefilled: {page}"
        );
        assert!(
            page.contains(r##"name="foreground_color" value="#445566""##),
            "fg prefilled: {page}"
        );
        assert!(
            page.contains(r##"name="accent_color" value="#778899""##),
            "accent prefilled: {page}"
        );

        // 3) GET /assets/site-logo is public: deduced type, nosniff, exact bytes.
        let res = req(
            app.clone(),
            "GET",
            "/assets/site-logo",
            HeaderMap::new(),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get(CONTENT_TYPE).unwrap(), "image/png");
        assert_eq!(
            res.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        assert_eq!(&bytes[..], PNG_1X1, "served logo bytes");

        // 4) GET / renders the branding styles, the footer and the logo
        //    (position right => brand-right header class).
        let res = req(app.clone(), "GET", "/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let home = body_text(res).await;
        assert!(
            home.contains("<style>:root{--bg:#112233;--text:#445566;--accent:#778899;}</style>"),
            "home style block: {home}"
        );
        assert!(
            home.contains(r#"<img src="/assets/site-logo" alt="MoriNet" class="site-logo">"#),
            "home logo img: {home}"
        );
        assert!(home.contains("mori-nav brand-right"), "brand-right: {home}");
        assert!(home.contains("site-footer"), "footer: {home}");

        // 5) Re-post WITHOUT a file (empty logo part): the stored logo is
        //    conserved while the other fields update.
        let body = multipart_body(
            "bnd",
            &[
                ("logo", None, b""),
                ("logo_position", None, b"right"),
                ("background_color", None, b"#a1b2c3"),
                ("foreground_color", None, b"#d4e5f6"),
                ("accent_color", None, b"#a7b8c9"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/admin/branding",
            branding_headers(&cookie, "bnd", "http://localhost:8080"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);

        let res = req(
            app.clone(),
            "GET",
            "/assets/site-logo",
            HeaderMap::new(),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        assert_eq!(
            &bytes[..],
            PNG_1X1,
            "empty logo upload must keep the stored logo"
        );

        let res = req(
            app.clone(),
            "GET",
            "/admin/branding",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        let page = body_text(res).await;
        assert!(
            page.contains(r##"name="background_color" value="#a1b2c3""##),
            "colors still update without a file: {page}"
        );
    }

    // ── Phase 22: site language + preset (multipart save) ──────────────────

    /// Colors of the "nuit" preset from the `branding-preset` <select>. The
    /// preset itself is client-side only (no `name` attribute): choosing it
    /// fills these three color inputs, then submits the whole form.
    const PRESET_NUIT: [&str; 3] = ["#12141a", "#e8eaed", "#8ab4f8"];

    /// POST one language with the preset colors, then verify: 303 redirect,
    /// persisted row (language + preset colors) and the translated admin
    /// subnav label plus the matching <html lang> attribute.
    async fn save_language_and_verify(
        app: &Router,
        state: &SharedState,
        cookie: &str,
        lang: &str,
        users_label: &str,
    ) {
        let [bg, fg, accent] = PRESET_NUIT;
        let body = multipart_body(
            "bnd",
            &[
                ("site_name", None, b"MoriNet"),
                ("site_language", None, lang.as_bytes()),
                ("logo", None, b""),
                ("logo_position", None, b"left"),
                ("background_color", None, bg.as_bytes()),
                ("foreground_color", None, fg.as_bytes()),
                ("accent_color", None, accent.as_bytes()),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/admin/branding",
            branding_headers(cookie, "bnd", "http://localhost:8080"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER, "save lang={lang}");
        assert_eq!(res.headers().get("location").unwrap(), "/admin/branding");

        // Persistence: the stored row carries the language and preset colors.
        let stored = state
            .store
            .get_site_branding()
            .await
            .unwrap()
            .expect("branding row persisted");
        assert_eq!(stored.site_language, lang, "persisted site_language");
        assert_eq!(stored.background_color.as_deref(), Some(bg), "preset bg");
        assert_eq!(stored.foreground_color.as_deref(), Some(fg), "preset fg");
        assert_eq!(
            stored.accent_color.as_deref(),
            Some(accent),
            "preset accent"
        );

        // Translated navigation label (subnav "users" pill) + <html lang>.
        let res = req(
            app.clone(),
            "GET",
            "/admin/branding",
            cookie_hdr(cookie),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let page = body_text(res).await;
        let nav = format!(r#"href="/admin/users">{users_label}</a>"#);
        assert!(
            page.contains(&nav),
            "translated nav label {nav} for lang={lang}"
        );
        let html_lang = format!(r#"<html lang="{lang}">"#);
        assert!(page.contains(&html_lang), "<html lang> for lang={lang}");
    }

    #[tokio::test]
    async fn branding_language_preset_all_locales_roundtrip() {
        let (app, state) = test_router().await;
        let cookie = login_cookie(&app).await;
        for (lang, users_label) in [
            ("fr", "Utilisateurs"),
            ("en", "Users"),
            ("es", "Usuarios"),
            ("de", "Benutzer"),
        ] {
            save_language_and_verify(&app, &state, &cookie, lang, users_label).await;
        }
    }

    #[tokio::test]
    async fn branding_language_invalid_refused_without_mutation() {
        let (app, state) = test_router().await;
        let cookie = login_cookie(&app).await;
        // Known-good state first: fr + nuit preset.
        save_language_and_verify(&app, &state, &cookie, "fr", "Utilisateurs").await;

        let body = multipart_body(
            "bnd",
            &[
                ("site_language", None, b"xx"),
                ("logo", None, b""),
                ("logo_position", None, b"left"),
                ("background_color", None, b"#000000"),
                ("foreground_color", None, b"#ffffff"),
                ("accent_color", None, b"#123456"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/admin/branding",
            branding_headers(&cookie, "bnd", "http://localhost:8080"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(
            res.status(),
            StatusCode::BAD_REQUEST,
            "invalid language must be refused"
        );
        assert!(
            body_text(res)
                .await
                .contains("site_language must be one of en, fr, es, de"),
            "rejection reason"
        );

        // No mutation: the stored row still holds fr + the nuit preset.
        let stored = state
            .store
            .get_site_branding()
            .await
            .unwrap()
            .expect("branding row still present");
        assert_eq!(stored.site_language, "fr", "language unchanged after 400");
        assert_eq!(stored.background_color.as_deref(), Some("#12141a"));
        assert_eq!(stored.foreground_color.as_deref(), Some("#e8eaed"));
        assert_eq!(stored.accent_color.as_deref(), Some("#8ab4f8"));
    }

    #[tokio::test]
    async fn branding_foreign_origin_no_mutation() {
        let (app, state) = test_router().await;
        let cookie = login_cookie(&app).await;

        // Same admin, valid multipart body, but a foreign Origin.
        let body = multipart_body(
            "bnd",
            &[
                ("logo", Some("logo.png"), PNG_1X1),
                ("logo_position", None, b"right"),
                ("background_color", None, b"#112233"),
                ("foreground_color", None, b"#445566"),
                ("accent_color", None, b"#778899"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/admin/branding",
            branding_headers(&cookie, "bnd", "https://evil.example"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // Base unchanged: no branding row was written.
        assert!(
            state.store.get_site_branding().await.unwrap().is_none(),
            "foreign Origin must not mutate the branding singleton"
        );
        let res = req(
            app.clone(),
            "GET",
            "/assets/site-logo",
            HeaderMap::new(),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let res = req(
            app.clone(),
            "GET",
            "/admin/branding",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        let page = body_text(res).await;
        assert!(
            page.contains(r#"<option value="left" selected>Left</option>"#),
            "defaults kept: {page}"
        );
        assert!(
            page.contains(r##"name="background_color" value="#f4f5f7""##),
            "default colors kept: {page}"
        );
    }

    #[tokio::test]
    async fn branding_invalid_inputs_do_not_mutate() {
        let (app, state) = test_router().await;
        let cookie = login_cookie(&app).await;

        // Each case is a full multipart body where exactly one field is
        // invalid; every other field is valid. All are posted with a
        // same-origin Origin so only input validation can reject them.
        type TestField<'a> = (&'a str, Option<&'a str>, &'a [u8]);
        type TestCase<'a> = (&'a str, Vec<TestField<'a>>);
        let cases: [TestCase; 4] = [
            (
                "invalid color",
                vec![
                    ("logo", Some("logo.png"), PNG_1X1),
                    ("logo_position", None, b"right"),
                    ("background_color", None, b"not-a-color"),
                    ("foreground_color", None, b"#445566"),
                    ("accent_color", None, b"#778899"),
                ],
            ),
            (
                "position center",
                vec![
                    ("logo", Some("logo.png"), PNG_1X1),
                    ("logo_position", None, b"center"),
                    ("background_color", None, b"#112233"),
                    ("foreground_color", None, b"#445566"),
                    ("accent_color", None, b"#778899"),
                ],
            ),
            (
                "svg in logo field",
                vec![
                    (
                        "logo",
                        Some("logo.svg"),
                        b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
                    ),
                    ("logo_position", None, b"right"),
                    ("background_color", None, b"#112233"),
                    ("foreground_color", None, b"#445566"),
                    ("accent_color", None, b"#778899"),
                ],
            ),
            (
                "duplicate logo_position",
                vec![
                    ("logo", Some("logo.png"), PNG_1X1),
                    ("logo_position", None, b"left"),
                    ("logo_position", None, b"right"),
                    ("background_color", None, b"#112233"),
                    ("foreground_color", None, b"#445566"),
                    ("accent_color", None, b"#778899"),
                ],
            ),
        ];

        for (label, parts) in cases {
            let body = multipart_body("bnd", &parts);
            let res = req(
                app.clone(),
                "POST",
                "/admin/branding",
                branding_headers(&cookie, "bnd", "http://localhost:8080"),
                Some(Body::from(body)),
            )
            .await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "case: {label}");
            assert!(
                state.store.get_site_branding().await.unwrap().is_none(),
                "case {label} must not mutate the branding singleton"
            );
        }
    }

    #[tokio::test]
    async fn branding_reader_cannot_change_settings() {
        let (app, state) = test_router().await;

        // A fictitious reader account, created like the other reader tests.
        state
            .store
            .create_user("reader@example.com", "pw", "reader")
            .await
            .unwrap();
        let cookie = login_as(&app, "reader@example.com", "pw").await;

        // Fully valid multipart body with a legitimate Origin: only the
        // reader role can reject it.
        let body = multipart_body(
            "bnd",
            &[
                ("logo", Some("logo.png"), PNG_1X1),
                ("logo_position", None, b"right"),
                ("background_color", None, b"#112233"),
                ("foreground_color", None, b"#445566"),
                ("accent_color", None, b"#778899"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/admin/branding",
            branding_headers(&cookie, "bnd", "http://localhost:8080"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // The branding singleton stays untouched.
        assert!(
            state.store.get_site_branding().await.unwrap().is_none(),
            "reader must not mutate the branding singleton"
        );
    }

    #[tokio::test]
    async fn branding_site_name_roundtrip() {
        let (app, state) = test_router().await;
        let cookie = login_cookie(&app).await;

        // Full admin roundtrip body (logo, position, colors) plus the
        // site_name field.
        let body = multipart_body(
            "bnd",
            &[
                ("logo", Some("logo.png"), PNG_1X1),
                ("logo_position", None, b"right"),
                ("background_color", None, b"#112233"),
                ("foreground_color", None, b"#445566"),
                ("accent_color", None, b"#778899"),
                ("site_name", None, b"Mon <site> & Co"),
            ],
        );
        let res = req(
            app.clone(),
            "POST",
            "/admin/branding",
            branding_headers(&cookie, "bnd", "http://localhost:8080"),
            Some(Body::from(body)),
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers().get("location").unwrap(), "/admin/branding");

        // The stored row carries the new site name.
        assert_eq!(
            state
                .store
                .get_site_branding()
                .await
                .unwrap()
                .unwrap()
                .site_name,
            "Mon <site> & Co"
        );

        // RED (confirmed bug): the <title> tag must render the custom site
        // name, HTML-escaped, instead of the literal "MoriNet".
        let res = req(
            app.clone(),
            "GET",
            "/admin/branding",
            cookie_hdr(&cookie),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let branding = body_text(res).await;
        assert!(
            branding.contains("<title>Mon &lt;site&gt; &amp; Co — General</title>"),
            "branding title must use the escaped custom site name: {branding}"
        );

        // GET / with the session cookie renders the site name.
        let res = req(app.clone(), "GET", "/", cookie_hdr(&cookie), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let home = body_text(res).await;
        assert!(
            home.contains("<title>Mon &lt;site&gt; &amp; Co — Vaults</title>"),
            "home title must use the escaped custom site name: {home}"
        );
        assert!(
            home.contains("Mon &lt;site&gt; &amp; Co"),
            "home site name escaped: {home}"
        );
        assert!(
            !home.contains("Mon <site>"),
            "home must not contain raw site name: {home}"
        );
    }
}
