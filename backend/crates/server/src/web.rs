//! The HTTP side: health, and the connect flow a person walks through in the browser.
//!
//! The flow is served on OpenTodo's own origin (an ingress sends `/api/slack-sync/*` of OpenTodo's host here), so the
//! page's script can ask OpenTodo for an API token with the person's session and hand it over. The price is that
//! every request here carries the person's OpenTodo cookies: only this service's two cookies are ever read, and no
//! `Cookie` header, token, code, state or pending id reaches a log line.
//!
//! Nothing finishes a connection on its own: the page shows which Slack account is about to be joined to which
//! OpenTodo account, and only the person's click mints the OpenTodo token and finishes. A finished connection puts
//! `slack` on the person's list of apps whose links OpenTodo opens (a refusal or a failure only means tasks link to the
//! web address), gives it its OpenTodo webhook when `HOOKS_URL` is set and deletes the one of the connection it
//! replaced (a failure only means the watch carries the changes until its next round makes it), then asks for its
//! first full pass, so the person sees their to-dos without a command. With `OPENTODO_ALLOW_AGENT_CHANGES` it then
//! turns on the person's switch that lets AI assistants change their tasks; a refusal or a failure is only logged.
//!
//! | `PUBLIC_URL` | Cookies | Attributes |
//! |---|---|---|
//! | `https://…` | `__Host-sss_state`, `__Host-sss_pending` | `Path=/`, `Secure`, no `Domain` |
//! | `http://…` (local runs) | `sss_state`, `sss_pending` | `Path=/api/slack-sync` |
//!
//! The `__Host-` prefix makes the browser refuse the cookie unless it was set over https for this very host with
//! `Path=/`, so a sibling subdomain cannot plant a sign-in of its own; the price is that the cookies travel with every
//! request to OpenTodo's host.
//!
//! | Route | Answer |
//! |---|---|
//! | `GET /healthz` | 200 while the process runs |
//! | `GET /readyz` | 200 while a pass or a round finished within three periods and four minutes, else 503 |
//! | `GET /metrics` | the service's series in the Prometheus text format ([`crate::metrics`]) |
//! | `GET {BASE}/connect` | the page, with its script and its style inside it |
//! | `GET {BASE}/status` | `{"slack": true, "slack_user": name}` for a live Slack half, else `{"slack": false}` |
//! | `GET {BASE}/slack/start` | a redirect to Slack's authorization, with a fresh state in a cookie |
//! | `GET {BASE}/slack/callback` | keeps the Slack half, then a redirect back to the page |
//! | `POST {BASE}/finish` | `{"token": …}`: joins the OpenTodo token to the Slack half into a connection |

use crate::fleet::Fleet;
use crate::metrics::{Metrics, Repair};
use aws_lc_rs::{constant_time, digest, rand};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::header::{
    CACHE_CONTROL,
    CONTENT_SECURITY_POLICY,
    CONTENT_TYPE,
    COOKIE,
    LOCATION,
    ORIGIN,
    REFERRER_POLICY,
    SET_COOKIE,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{AppendHeaders, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use erris::prelude::*;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock};
use store::{Connection, NewConnection, PendingSlack, Store, Upserted};
use tokio::sync::mpsc;

/// Where the ingress sends this service's part of OpenTodo's origin; the page, its cookies and Slack's redirect
/// all live under it.
pub const BASE: &str = "/api/slack-sync";

/// The cookie that ties Slack's redirect back to the browser that started the sign-in, under https and under http.
const SECURE_STATE_COOKIE: &str = "__Host-sss_state";
const STATE_COOKIE: &str = "sss_state";
/// The cookie that holds the id of the Slack half until the OpenTodo half arrives, under https and under http.
const SECURE_PENDING_COOKIE: &str = "__Host-sss_pending";
const PENDING_COOKIE: &str = "sss_pending";
/// Seconds a browser keeps each cookie: a sign-in at Slack takes minutes, the store keeps the Slack half for 15.
const STATE_MAX_AGE: u32 = 600;
const PENDING_MAX_AGE: u32 = 900;
/// Random bytes of a sign-in's state.
const STATE_BYTES: usize = 32;
/// The largest body `POST {BASE}/finish` reads: an API token and its JSON wrapping.
const MAX_FINISH_BODY: usize = 4096;
/// The Slack scopes a connection cannot work without; `users:read` only names mentions and may be refused.
const REQUIRED_SCOPES: [&str; 2] = ["todos:read", "todos:write"];
/// The scheme of the links that open a message in the Slack app, put on the person's list in OpenTodo at connecting.
const APP_LINK_SCHEME: &str = "slack";

const TEMPLATE: &str = include_str!("../static/connect.html");
pub const SCRIPT: &str = include_str!("../static/connect.js");
const STYLE: &str = include_str!("../static/connect.css");

/// The page as it is sent and the policy that goes with it.
///
/// The script and the style sit inside the page: OpenTodo's service worker, which controls this origin, answers
/// every script and stylesheet asked from a server address such as `/api/…` with an empty 404, so a file of its
/// own never loads in a browser that has opened OpenTodo. The policy names the two by their hashes: nothing else
/// runs, the page talks only to its own origin, and nothing frames it.
pub struct Page {
    pub html: String,
    pub csp: String,
}

pub static PAGE: LazyLock<Page> = LazyLock::new(|| {
    let hash = |text: &str| BASE64.encode(digest::digest(&digest::SHA256, text.as_bytes()));
    Page {
        html: TEMPLATE.replace("/*STYLE*/", STYLE).replace("/*SCRIPT*/", SCRIPT),
        csp: format!(
            "default-src 'none'; script-src 'sha256-{}'; style-src 'sha256-{}'; connect-src 'self'; base-uri 'none'; \
             form-action 'none'; frame-ancestors 'none'",
            hash(SCRIPT),
            hash(STYLE),
        ),
    }
});

/// The origin people open, read from `PUBLIC_URL`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Public {
    /// `scheme://host[:port]`, without a trailing slash: what a browser sends as `Origin`.
    pub origin: String,
    /// `https`: the cookies then carry `Secure`.
    pub secure: bool,
}

impl Public {
    /// `url` is an `http` or `https` origin without a path, query or user; one trailing slash is tolerated.
    pub fn parse(url: &str) -> erris::Result<Self> {
        let origin = url.strip_suffix('/').unwrap_or(url);
        let host = origin.strip_prefix("https://").or_else(|| origin.strip_prefix("http://"));
        let Some(host) = host else {
            return Err(erris::report!("PUBLIC_URL {url:?} is not an http or https address"));
        };
        if host.is_empty() || host.contains(['/', '?', '#', '@']) {
            return Err(erris::report!(
                "PUBLIC_URL {url:?} is not an origin: no path, query or user may follow the host"
            ));
        }
        Ok(Self { origin: origin.to_owned(), secure: origin.starts_with("https://") })
    }

    /// The name of the sign-in's state cookie; only this name is read.
    pub fn state_cookie(&self) -> &'static str {
        if self.secure { SECURE_STATE_COOKIE } else { STATE_COOKIE }
    }

    /// The name of the pending Slack half's cookie; only this name is read.
    pub fn pending_cookie(&self) -> &'static str {
        if self.secure { SECURE_PENDING_COOKIE } else { PENDING_COOKIE }
    }
}

/// What the connect flow needs. Cheap to clone.
#[derive(Clone)]
pub struct Web {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    app: Arc<slack::App>,
    public: Public,
    /// The address this service reaches OpenTodo at, to ask whose a token is.
    opentodo_url: String,
    /// Slack's Web API, to name the person a pending sign-in belongs to.
    slack_api_url: String,
    /// Where a finished connection asks for its first full pass, by the person's Slack user id.
    connected: mpsc::UnboundedSender<String>,
    /// `HOOKS_URL`: a finished connection gets its OpenTodo webhook pointed here.
    hooks_url: Option<String>,
    /// `OPENTODO_ALLOW_AGENT_CHANGES`: a finished connection lets AI assistants change the person's tasks.
    allow_agent_changes: bool,
    /// Holds the person while their webhook is kept, as the watch does, and counts what that did.
    fleet: Arc<Fleet>,
}

impl Web {
    /// `connected` hears the Slack user id of every connection finished, for its first full pass; with `hooks_url`
    /// a finished connection gets its OpenTodo webhook, holding the person in `fleet` meanwhile and counted in its
    /// metrics; with `allow_agent_changes` it turns on the person's switch that lets AI assistants change their tasks.
    #[expect(clippy::too_many_arguments, reason = "each is one setting of the connect flow, read once at start")]
    pub fn new(
        store: Store,
        app: Arc<slack::App>,
        public: Public,
        opentodo_url: String,
        slack_api_url: String,
        connected: mpsc::UnboundedSender<String>,
        hooks_url: Option<String>,
        allow_agent_changes: bool,
        fleet: Arc<Fleet>,
    ) -> Self {
        let inner =
            Inner { store, app, public, opentodo_url, slack_api_url, connected, hooks_url, allow_agent_changes, fleet };
        Self { inner: Arc::new(inner) }
    }

    /// Where Slack sends the browser back; the exchange must name the same address.
    fn redirect_uri(&self) -> String {
        format!("{}{BASE}/slack/callback", self.inner.public.origin)
    }
}

/// What `/readyz` reads: Unix seconds of the last finished sync pass or round (`0` before the first), and how old it
/// may be; and the series `/metrics` serves.
#[derive(Clone)]
pub struct Health {
    pub last_round: Arc<AtomicI64>,
    pub stale_after: i64,
    pub metrics: Arc<Metrics>,
}

/// Every route of the service, each answer hardened.
pub fn router(web: Web, health: Health) -> Router {
    harden(pages().merge(flow(web)).merge(health_routes(health)))
}

/// The page: fixed text, no state.
pub fn pages() -> Router {
    Router::new().route(&format!("{BASE}/connect"), get(page))
}

fn flow(web: Web) -> Router {
    Router::new()
        .route(&format!("{BASE}/status"), get(status))
        .route(&format!("{BASE}/slack/start"), get(start))
        .route(&format!("{BASE}/slack/callback"), get(callback))
        .route(&format!("{BASE}/finish"), post(finish).layer(DefaultBodyLimit::max(MAX_FINISH_BODY)))
        .with_state(web)
}

/// `/healthz`, `/readyz` and `/metrics`: outside [`BASE`], so the ingress in front of OpenTodo exposes none of them.
pub fn health_routes(health: Health) -> Router {
    Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/readyz", get(ready))
        .route("/metrics", get(metrics))
        .with_state(health)
}

/// Every answer, errors and 404s included, is never cached, never sniffed and sends no referrer: the flow's answers
/// are one person's, and the page's address must not leak to the links it holds.
pub fn harden(router: Router) -> Router {
    router.layer(axum::middleware::map_response(secure_headers))
}

async fn secure_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

/// 200 while sync passes keep finishing; 503 before the first one and once none has for three periods and four minutes.
async fn ready(State(health): State<Health>) -> StatusCode {
    let age = Timestamp::now().as_second().saturating_sub(health.last_round.load(Ordering::Relaxed));
    if age <= health.stale_after { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE }
}

/// Every series in the Prometheus text format; 500 when they cannot be encoded.
async fn metrics(State(health): State<Health>) -> Response {
    let encoded = health.metrics.encode();
    match encoded {
        Ok(text) => ([(CONTENT_TYPE, crate::metrics::CONTENT_TYPE)], text).into_response(),
        Err(report) => {
            tracing::warn!(error = ?report, "the metrics could not be encoded");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn page() -> Response {
    let headers = [(CONTENT_TYPE, "text/html; charset=utf-8"), (CONTENT_SECURITY_POLICY, PAGE.csp.as_str())];
    (headers, PAGE.html.as_str()).into_response()
}

#[derive(Serialize)]
struct Status {
    slack: bool,
    /// Whom the Slack half belongs to: the name Slack shows, else the Slack user id.
    #[serde(skip_serializing_if = "Option::is_none")]
    slack_user: Option<String>,
}

/// Whether the browser holds a live Slack half, and whose, so the person sees which Slack account they are about
/// to connect before they confirm. An unknown or expired half clears its cookie.
async fn status(State(web): State<Web>, headers: HeaderMap) -> Response {
    let public = &web.inner.public;
    let Some(pending_id) = cookie(&headers, public.pending_cookie()).filter(|value| !value.is_empty()) else {
        return Json(Status { slack: false, slack_user: None }).into_response();
    };
    let peeked = web.inner.store.peek_pending(pending_id).await;
    let pending = match peeked {
        Ok(Some(pending)) => pending,
        Ok(None) => {
            let cleared = [(SET_COOKIE, clear_cookie(public.pending_cookie(), public.secure))];
            return (cleared, Json(Status { slack: false, slack_user: None })).into_response();
        }
        Err(report) => {
            tracing::warn!(error = ?report, "reading a Slack sign-in failed");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "internal");
        }
    };
    let named = slack_name(&web.inner.slack_api_url, &pending).await;
    let name = match named {
        Ok(Some(name)) => name,
        Ok(None) => pending.slack_user_id,
        Err(report) => {
            tracing::debug!(slack_user = %pending.slack_user_id, error = ?report, "a Slack sign-in could not be named");
            pending.slack_user_id
        }
    };
    Json(Status { slack: true, slack_user: Some(name) }).into_response()
}

/// The name Slack shows for the person of a pending sign-in, asked with their own token; `None` when Slack knows
/// no such user.
async fn slack_name(slack_api_url: &str, pending: &PendingSlack) -> erris::Result<Option<String>> {
    slack::Client::new(slack_api_url, &pending.slack_token)?.user_name(&pending.slack_user_id).await
}

async fn start(State(web): State<Web>) -> Response {
    let drawn = new_state();
    let state = match drawn {
        Ok(state) => state,
        Err(report) => {
            tracing::warn!(error = ?report, "drawing the state of a Slack sign-in failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "The sign-in could not start; try again.").into_response();
        }
    };
    let location = web.inner.app.authorize_url(&web.redirect_uri(), &state);
    let public = &web.inner.public;
    found(location, vec![set_cookie(public.state_cookie(), &state, STATE_MAX_AGE, public.secure)])
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

async fn callback(State(web): State<Web>, headers: HeaderMap, Query(query): Query<CallbackQuery>) -> Response {
    if query.error.is_some() {
        return back_to_page("denied", Vec::new());
    }
    // Before anything else: a redirect this browser did not start is someone else's sign-in being planted here.
    let public = &web.inner.public;
    if !states_match(cookie(&headers, public.state_cookie()), query.state.as_deref()) {
        return (StatusCode::BAD_REQUEST, "This Slack sign-in did not start in this browser, or it has expired.")
            .into_response();
    }
    let Some(code) = query.code.as_deref().filter(|code| !code.is_empty()) else {
        tracing::warn!("Slack sent the browser back with neither a code nor an error");
        return back_to_page("failed", Vec::new());
    };
    let exchanged = web.inner.app.exchange(code, &web.redirect_uri()).await;
    let grant = match exchanged {
        Ok(grant) => grant,
        Err(report) => {
            tracing::warn!(error = ?report, "a Slack sign-in could not be exchanged for a token");
            return back_to_page("failed", Vec::new());
        }
    };
    let granted = REQUIRED_SCOPES.iter().all(|scope| grant.scopes.iter().any(|given| given == scope));
    if !granted {
        tracing::info!(slack_user = %grant.user_id, scopes = ?grant.scopes, "a Slack sign-in lacks the to-do scopes");
        return back_to_page("scopes", Vec::new());
    }
    let pending =
        PendingSlack { slack_user_id: grant.user_id, slack_team_id: grant.team_id, slack_token: grant.user_token };
    let saved = web.inner.store.save_pending(&pending).await;
    match saved {
        Ok(id) => {
            tracing::info!(slack_user = %pending.slack_user_id, "the Slack half of a connection waits for OpenTodo");
            back_to_page(
                "ok",
                vec![
                    set_cookie(public.pending_cookie(), &id, PENDING_MAX_AGE, public.secure),
                    clear_cookie(public.state_cookie(), public.secure),
                ],
            )
        }
        Err(report) => {
            tracing::warn!(slack_user = %pending.slack_user_id, error = ?report, "keeping a Slack sign-in failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "The Slack sign-in could not be kept; try again.").into_response()
        }
    }
}

#[derive(Deserialize)]
struct FinishBody {
    token: String,
}

#[derive(Serialize)]
struct Finished {
    ok: bool,
    name: String,
}

#[derive(Serialize)]
struct Refusal {
    error: &'static str,
}

async fn finish(State(web): State<Web>, headers: HeaderMap, body: Bytes) -> Response {
    // The page's script sends from OpenTodo's origin; any other origin is a page making the browser connect someone
    // else's token.
    if !origin_allowed(&headers, &web.inner.public) {
        return refuse(StatusCode::FORBIDDEN, "bad_origin");
    }
    if !is_json(&headers) {
        return refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, "not_json");
    }
    let Some(Json(FinishBody { token })) = Json::<FinishBody>::from_bytes(&body).ok() else {
        return refuse(StatusCode::BAD_REQUEST, "bad_body");
    };
    let public = &web.inner.public;
    let Some(pending_id) = cookie(&headers, public.pending_cookie()).filter(|value| !value.is_empty()) else {
        return refuse(StatusCode::CONFLICT, "no_slack");
    };
    // Asked before the Slack half is taken: a wrong token must not spend it.
    let asked = whose_token(&web.inner.opentodo_url, &token).await;
    let (account, opentodo) = match asked {
        Ok(asked) => asked,
        Err(report) => {
            if opentodo::dead_token(&report) {
                tracing::info!("OpenTodo refused a token handed over to finish a connection");
                return refuse(StatusCode::BAD_REQUEST, "bad_token");
            }
            tracing::warn!(error = ?report, "OpenTodo could not be asked whose token was handed over");
            return refuse(StatusCode::BAD_GATEWAY, "opentodo_unavailable");
        }
    };
    let taken = web.inner.store.take_pending(pending_id).await;
    let pending = match taken {
        Ok(Some(pending)) => pending,
        Ok(None) => return refuse_clearing(StatusCode::CONFLICT, "slack_expired", public),
        Err(report) => {
            tracing::warn!(opentodo_user = %account.id, error = ?report, "taking a Slack sign-in failed");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "internal");
        }
    };
    let new = NewConnection {
        slack_user_id: pending.slack_user_id,
        slack_team_id: pending.slack_team_id,
        slack_token: pending.slack_token,
        opentodo_user_id: account.id.clone(),
        opentodo_token: token,
    };
    let kept = web.inner.store.upsert_connection(&new).await;
    match kept {
        Ok(Upserted { connection, replaced_webhooks }) => {
            tracing::info!(
                slack_user = %connection.slack_user_id,
                opentodo_user = %connection.opentodo_user_id,
                "connected",
            );
            allow_app_links(&web.inner.store, &opentodo, &connection).await;
            // A dry run makes, repairs and removes no webhook and turns on no switch; the start-up line says so.
            let dry_run = web.inner.fleet.dry_run();
            if !dry_run {
                let (store, fleet) = (&web.inner.store, &web.inner.fleet);
                let hooks_url = web.inner.hooks_url.as_deref();
                keep_hook(store, &opentodo, &connection, &replaced_webhooks, hooks_url, fleet).await;
            }
            let asked = web.inner.connected.send(connection.slack_user_id.clone());
            if asked.is_err() {
                tracing::warn!(slack_user = %connection.slack_user_id, "no first pass: the passes are not listening");
            }
            // After the first pass is asked for: nothing waits on it but this answer.
            if web.inner.allow_agent_changes && !dry_run {
                crate::agents::allow(&web.inner.store, &opentodo, &connection).await;
            }
            let name = if account.name.trim().is_empty() { account.email } else { account.name };
            let cleared = [(SET_COOKIE, clear_cookie(public.pending_cookie(), public.secure))];
            (StatusCode::OK, cleared, Json(Finished { ok: true, name })).into_response()
        }
        Err(report) => {
            tracing::warn!(
                slack_user = %new.slack_user_id,
                opentodo_user = %new.opentodo_user_id,
                error = ?report,
                "keeping a connection failed",
            );
            // The Slack half is spent: the person starts again from Slack.
            refuse_clearing(StatusCode::INTERNAL_SERVER_ERROR, "internal", public)
        }
    }
}

/// The account `token` belongs to, and a client of OpenTodo under it.
async fn whose_token(opentodo_url: &str, token: &str) -> erris::Result<(opentodo::Account, opentodo::Client)> {
    let client = opentodo::Client::new(opentodo_url, token)?;
    let account = client.me().await?;
    Ok((account, client))
}

/// Puts `slack` on the person's list of apps whose links OpenTodo opens, so their tasks link into the Slack app, and
/// remembers whether it is there. Nothing here fails the connection: without it, tasks link to the web address.
async fn allow_app_links(store: &Store, opentodo: &opentodo::Client, connection: &Connection) {
    let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
    let device = format!("slack-sync:{opentodo_user}");
    let allowed = opentodo.allow_app_link(APP_LINK_SCHEME, &device, Timestamp::now().as_millisecond()).await;
    let stored = match allowed {
        Ok(true) => store.set_app_links(connection.id, true).await,
        Ok(false) => {
            tracing::info!(%slack_user, %opentodo_user, "OpenTodo will not open Slack links; tasks link to the web");
            return;
        }
        Err(report) => Err(report),
    };
    if let Err(report) = stored {
        tracing::warn!(
            %slack_user,
            %opentodo_user,
            error = ?report,
            "Slack links could not be allowed in OpenTodo; tasks link to the web",
        );
    }
}

/// Deletes the webhooks of the connections this one replaced (`replaced`), with the new token, and gives the new one
/// its webhook as `hooks_url` asks, counting both in the metrics of `fleet`. A webhook OpenTodo no longer has counts as
/// deleted. Nothing here fails the connection: an old webhook that stays only answers 401 until OpenTodo switches it
/// off, and the watch carries the changes while the new one is missing, its next round trying again.
///
/// The person is held only while the new webhook is kept, so a watch round cannot make a second one meanwhile; the
/// connection was just made, so no pass of it holds them for long.
async fn keep_hook(
    store: &Store,
    opentodo: &opentodo::Client,
    connection: &Connection,
    replaced: &[String],
    hooks_url: Option<&str>,
    fleet: &Fleet,
) {
    let metrics = fleet.metrics();
    let (slack_user, opentodo_user) = (&connection.slack_user_id, &connection.opentodo_user_id);
    for old in replaced {
        let deleted = opentodo.delete_webhook(old).await;
        match deleted {
            Ok(_) => metrics.webhook_repaired(Repair::Removed),
            Err(report) => {
                metrics.webhook_repaired(Repair::Failed);
                tracing::warn!(%slack_user, %opentodo_user, webhook = %old, error = ?report, "the old webhook stays");
            }
        }
    }
    let person = fleet.person(connection.id).await;
    let kept = crate::hooks::ensure(store, opentodo, connection, hooks_url, metrics).await;
    drop(person);
    if let Err(report) = kept {
        tracing::warn!(%slack_user, %opentodo_user, hooks_url, error = ?report, "the webhook could not be made");
    }
}

/// A redirect to the page with `?slack=<outcome>`, setting `cookies`.
fn back_to_page(outcome: &str, cookies: Vec<String>) -> Response {
    found(format!("{BASE}/connect?slack={outcome}"), cookies)
}

/// A 302 to `location`, setting each of `cookies`.
fn found(location: String, cookies: Vec<String>) -> Response {
    let headers = std::iter::once((LOCATION, location)).chain(cookies.into_iter().map(|cookie| (SET_COOKIE, cookie)));
    (StatusCode::FOUND, AppendHeaders(headers)).into_response()
}

fn refuse(status: StatusCode, error: &'static str) -> Response {
    (status, Json(Refusal { error })).into_response()
}

/// [`refuse`], and the browser forgets the Slack half, which is gone or unusable.
fn refuse_clearing(status: StatusCode, error: &'static str, public: &Public) -> Response {
    let cleared = [(SET_COOKIE, clear_cookie(public.pending_cookie(), public.secure))];
    (status, cleared, Json(Refusal { error })).into_response()
}

/// 32 random bytes in lowercase hex.
fn new_state() -> erris::Result<String> {
    let mut bytes = [0_u8; STATE_BYTES];
    rand::fill(&mut bytes).wrap_report("drawing random bytes")?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The value of the cookie named exactly `name`, from every `Cookie` header; every other cookie is passed by.
pub fn cookie<'h>(headers: &'h HeaderMap, name: &str) -> Option<&'h str> {
    headers.get_all(COOKIE).iter().filter_map(|value| value.to_str().ok()).flat_map(|value| value.split(';')).find_map(
        |pair| {
            let (key, value) = pair.split_once('=')?;
            (key.trim() == name).then_some(value.trim())
        },
    )
}

/// A cookie of this service: out of the page script's reach, and sent along when Slack redirects the browser back
/// (`Lax`), never with a request another site makes in the background. Under https it is a `__Host-` cookie, whose
/// prefix demands `Path=/` and `Secure`; under http it is scoped to this service's routes.
pub fn set_cookie(name: &str, value: &str, max_age: u32, secure: bool) -> String {
    if secure {
        format!("{name}={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Lax; Secure")
    } else {
        format!("{name}={value}; Path={BASE}; Max-Age={max_age}; HttpOnly; SameSite=Lax")
    }
}

/// The same cookie, expired at once.
pub fn clear_cookie(name: &str, secure: bool) -> String {
    set_cookie(name, "", 0, secure)
}

/// Whether the one `Origin` header is exactly the public origin. A missing or repeated header is not.
pub fn origin_allowed(headers: &HeaderMap, public: &Public) -> bool {
    let sent: Vec<&HeaderValue> = headers.get_all(ORIGIN).iter().collect();
    match sent.as_slice() {
        [one] => one.as_bytes() == public.origin.as_bytes(),
        _ => false,
    }
}

/// Whether the body is declared JSON; a cross-site form cannot declare it without the browser asking first.
fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

/// Whether Slack's `state` is the one the browser's cookie holds, compared in constant time. A missing or empty
/// value on either side is no match.
pub fn states_match(cookie: Option<&str>, query: Option<&str>) -> bool {
    match (cookie, query) {
        (Some(kept), Some(sent)) if !kept.is_empty() => {
            constant_time::verify_slices_are_equal(kept.as_bytes(), sent.as_bytes()).is_ok()
        }
        _ => false,
    }
}
