//! Tests of the HTTP side. The cookie, origin and state helpers and the static routes are pure; the flow tests need
//! PostgreSQL (`just test-db`) and run against stand-ins for Slack and OpenTodo on loopback ports.

use crate::config::Zone;
use crate::fleet::{CONTINUE_AFTER, Clock, Fleet, Settings};
use crate::metrics::Metrics;
use crate::test_rig::until;
use crate::test_support::{Log, Seen, browser, count, fresh_store, header_values, requests, serve, stand_in};
use crate::web::{
    BASE,
    Health,
    PAGE,
    Public,
    SCRIPT,
    Web,
    clear_cookie,
    cookie,
    harden,
    health_routes,
    origin_allowed,
    pages,
    router,
    set_cookie,
    states_match,
};
use axum::http::header::{COOKIE, ORIGIN};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use erris::be;
use erris::prelude::*;
use jiff::tz::TimeZone;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::Duration;
use store::{PendingSlack, Store};
use tokio::sync::mpsc;

const PUBLIC: &str = "https://todo.example.com";
const AUTHORIZE: &str = "https://slack.example/oauth/v2/authorize";
const SLACK_USER_TOKEN: &str = "xoxp-1-secret-user-token";
const GOOD_TOKEN: &str = "ot_good-secret-token";
const DEAD_TOKEN: &str = "ot_dead-secret-token";
const FLAKY_TOKEN: &str = "ot_flaky-secret-token";

fn headers(pairs: &[(axum::http::HeaderName, &'static str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(name.clone(), HeaderValue::from_static(value));
    }
    map
}

/// The cookie is found by its exact name only, across several cookies and several `Cookie` headers. Mutations: a
/// `contains` or `ends_with` match on the name, only the first `Cookie` header read, the value left untrimmed.
#[test]
fn a_cookie_is_read_by_its_exact_name() -> erris::Result<()> {
    let several = headers(&[(COOKIE, "session=abc; sss_pending = id1 ;theme=dark")]);
    be::eq!(cookie(&several, "sss_pending"), Some("id1"))?;
    let lookalikes = headers(&[(COOKIE, "xsss_pending=no; sss_pending_old=no; my.sss_pending=no")]);
    be::none!(cookie(&lookalikes, "sss_pending"))?;
    let after_lookalike = headers(&[(COOKIE, "old_sss_pending=no; sss_pending=yes")]);
    be::eq!(cookie(&after_lookalike, "sss_pending"), Some("yes"))?;
    let split = headers(&[(COOKIE, "session=abc"), (COOKIE, "sss_state=s1")]);
    be::eq!(cookie(&split, "sss_state"), Some("s1"))?;
    be::none!(cookie(&headers(&[(COOKIE, "session=abc")]), "sss_state"))?;
    be::none!(cookie(&HeaderMap::new(), "sss_state"))?;
    be::eq!(cookie(&headers(&[(COOKIE, "sss_state=")]), "sss_state"), Some(""))?;
    let prefixed = headers(&[(COOKIE, "sss_pending=plain; __Host-sss_pending=host")]);
    be::eq!(cookie(&prefixed, "__Host-sss_pending"), Some("host"))?;
    be::eq!(cookie(&prefixed, "sss_pending"), Some("plain"))?;
    be::none!(cookie(&headers(&[(COOKIE, "__Host-sss_pending=host")]), "sss_pending"))?;
    Ok(())
}

/// Under https the cookies are `__Host-` cookies with `Path=/` and `Secure`; under http they keep their plain names
/// and the service's path. Both carry the age, `HttpOnly` and `SameSite=Lax`. Mutations: `Secure` always or never, a
/// `__Host-` cookie with another path (the browser drops it), the prefix used under http or missing under https,
/// `SameSite=None`, a clear without `Max-Age=0`.
#[test]
fn cookies_carry_their_attributes() -> erris::Result<()> {
    let https = be::ok!(Public::parse("https://todo.example.com/"))?;
    let http = be::ok!(Public::parse("http://todo.example.com"))?;
    be::eq!(https.secure, true)?;
    be::eq!(http.secure, false)?;
    be::eq!((https.state_cookie(), https.pending_cookie()), ("__Host-sss_state", "__Host-sss_pending"))?;
    be::eq!((http.state_cookie(), http.pending_cookie()), ("sss_state", "sss_pending"))?;
    be::eq!(
        set_cookie("__Host-sss_state", "abc", 600, true),
        "__Host-sss_state=abc; Path=/; Max-Age=600; HttpOnly; SameSite=Lax; Secure"
    )?;
    be::eq!(
        set_cookie("sss_pending", "id", 900, false),
        "sss_pending=id; Path=/api/slack-sync; Max-Age=900; HttpOnly; SameSite=Lax"
    )?;
    be::eq!(
        clear_cookie("__Host-sss_pending", true),
        "__Host-sss_pending=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax; Secure"
    )?;
    be::eq!(clear_cookie("sss_state", false), "sss_state=; Path=/api/slack-sync; Max-Age=0; HttpOnly; SameSite=Lax")?;
    Ok(())
}

/// Only the exact public origin passes; a trailing slash of `PUBLIC_URL` is tolerated. Mutations: a `starts_with` or
/// `contains` comparison, the scheme or the port ignored, a missing header let through, the slash kept.
#[test]
fn only_the_public_origin_may_finish() -> erris::Result<()> {
    let public = be::ok!(Public::parse("https://todo.example.com/"))?;
    be::eq!(public.origin, PUBLIC)?;
    let allowed = |origin: &'static str| origin_allowed(&headers(&[(ORIGIN, origin)]), &public);
    be::sure!(allowed("https://todo.example.com"), "the public origin is refused")?;
    for refused in [
        "http://todo.example.com",
        "https://todo.example.com:8443",
        "https://todo.example.com.evil.io",
        "https://evil.io/https://todo.example.com",
        "https://todo.example.com/",
        "https://sub.todo.example.com",
        "null",
        "",
    ] {
        be::sure!(!allowed(refused), "{refused:?} passed as the public origin")?;
    }
    be::sure!(!origin_allowed(&HeaderMap::new(), &public), "a request without Origin passed")?;
    let twice = headers(&[(ORIGIN, "https://todo.example.com"), (ORIGIN, "https://todo.example.com")]);
    be::sure!(!origin_allowed(&twice, &public), "a repeated Origin passed")?;
    let with_port = be::ok!(Public::parse("http://127.0.0.1:8080"))?;
    be::sure!(origin_allowed(&headers(&[(ORIGIN, "http://127.0.0.1:8080")]), &with_port), "a port is refused")?;
    for wrong in
        ["todo.example.com", "ftp://todo.example.com", "https://todo.example.com/todo", "https://", "https://a?b"]
    {
        let refused = be::err!(Public::parse(wrong))?;
        be::contains!(refused.to_string(), "PUBLIC_URL")?;
    }
    Ok(())
}

/// Slack's state must equal the cookie's, and neither may be missing or empty. Mutations: a missing cookie or an
/// empty pair treated as a match, a prefix comparison.
#[test]
fn the_state_must_equal_the_cookie() -> erris::Result<()> {
    be::sure!(states_match(Some("abc123"), Some("abc123")), "equal states do not match")?;
    for (kept, sent) in [
        (Some("abc123"), Some("abc124")),
        (Some("abc123"), Some("abc12")),
        (Some("abc"), Some("abc123")),
        (None, Some("abc123")),
        (Some("abc123"), None),
        (None, None),
        (Some(""), Some("")),
    ] {
        be::sure!(!states_match(kept, sent), "{kept:?} and {sent:?} matched")?;
    }
    Ok(())
}

/// The page answers with its type, the security headers and its policy; an unknown path is hardened too.
/// Mutations: a header left out, the policy dropped or loosened, `harden` not applied to a route.
#[tokio::test]
async fn the_page_is_hardened() -> erris::Result<()> {
    let base = serve(harden(pages())).await?;
    let client = browser()?;
    let answer = client.get(format!("{base}{BASE}/connect")).send().await?;
    be::eq!(answer.status(), reqwest::StatusCode::OK)?;
    be::eq!(header_values(answer.headers(), "content-type"), vec!["text/html; charset=utf-8"])?;
    assert_hardened(answer.headers())?;
    be::eq!(header_values(answer.headers(), "content-security-policy"), vec![PAGE.csp.as_str()])?;
    let missing = client.get(format!("{base}{BASE}/nothing")).send().await?;
    be::eq!(missing.status(), reqwest::StatusCode::NOT_FOUND)?;
    assert_hardened(missing.headers())?;
    be::contains!(PAGE.csp, "default-src 'none'")?;
    be::contains!(PAGE.csp, "frame-ancestors 'none'")?;
    be::sure!(
        !PAGE.csp.contains("unsafe-inline") && !PAGE.csp.contains("'self'; style"),
        "the policy lets other code in"
    )?;
    Ok(())
}

/// `GET /metrics` answers 200 with the Prometheus text content type, hardened, and holds the build's version at 1;
/// it is not under the ingress's prefix. Mutations: the route left out, another content type, the version label not
/// this build's, the route moved under `BASE`.
#[tokio::test]
async fn metrics_are_served_beside_health() -> erris::Result<()> {
    let health = Health { last_round: Arc::new(AtomicI64::new(0)), stale_after: 240, metrics: Arc::default() };
    let base = serve(harden(health_routes(health))).await?;
    let client = browser()?;
    let answer = client.get(format!("{base}/metrics")).send().await?;
    be::eq!(answer.status(), reqwest::StatusCode::OK)?;
    be::eq!(header_values(answer.headers(), "content-type"), vec!["text/plain; version=0.0.4; charset=utf-8"])?;
    assert_hardened(answer.headers())?;
    let text = answer.text().await?;
    let version = env!("CARGO_PKG_VERSION");
    be::sure!(text.lines().any(|line| line == format!("todosync_build_info{{version=\"{version}\"}} 1")), "{text}")?;
    let under_base = client.get(format!("{base}{BASE}/metrics")).send().await?;
    be::eq!(under_base.status(), reqwest::StatusCode::NOT_FOUND)?;
    Ok(())
}

/// The page asks for no file of its own: OpenTodo's service worker answers a script or a stylesheet from a server
/// address with an empty 404, which left the page at "Loading…" in every browser that had opened OpenTodo. The
/// script and the style are inside it, whole, and the policy's hashes are theirs. Mutations: a `src` or `href` to
/// a file, a placeholder left in, a hash of other text (the browser would then refuse to run the script).
#[test]
fn the_page_carries_its_script_and_style() -> erris::Result<()> {
    be::sure!(
        !PAGE.html.contains("<script src") && !PAGE.html.contains("rel=\"stylesheet\""),
        "the page asks for a file"
    )?;
    be::sure!(!PAGE.html.contains("/*SCRIPT*/") && !PAGE.html.contains("/*STYLE*/"), "a placeholder is left in")?;
    be::contains!(PAGE.html, &format!("<script>{SCRIPT}</script>"))?;
    // Text that ends the element early would cut the script and break its hash.
    be::sure!(!SCRIPT.contains("</script") && !SCRIPT.contains("<!--"), "the script cannot sit inside the page")?;
    // sha256 of the empty string, in base64: a hash taken of nothing.
    be::sure!(!PAGE.csp.contains("47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="), "a hash of nothing")?;
    be::eq!(PAGE.csp.matches("'sha256-").count(), 2)?;
    Ok(())
}

fn assert_hardened(headers: &reqwest::header::HeaderMap) -> erris::Result<()> {
    be::eq!(header_values(headers, "cache-control"), vec!["no-store"])?;
    be::eq!(header_values(headers, "x-content-type-options"), vec!["nosniff"])?;
    be::eq!(header_values(headers, "referrer-policy"), vec!["no-referrer"])?;
    Ok(())
}

/// The script never writes markup, never logs and never stores. Mutation: any of the three added to the script.
#[test]
fn the_script_writes_no_markup_logs_nothing_and_stores_nothing() -> erris::Result<()> {
    for banned in ["innerHTML", "outerHTML", "insertAdjacentHTML", "console.", "localStorage", "sessionStorage"] {
        be::sure!(!SCRIPT.contains(banned), "connect.js uses {banned}")?;
    }
    Ok(())
}

/// A person who signs in through the provider has no password: the page proves who they are by sending them
/// through the provider again, in a window it opens on their click, and never asks for a password. Mutations: a
/// password field added, the confirmation opened without a click (browsers block that window), the plain link
/// back, which left the person in OpenTodo's Settings with no way to this page.
#[test]
fn a_sign_in_is_confirmed_through_the_provider_never_by_a_password() -> erris::Result<()> {
    // A password field or a call of OpenTodo's password confirmation; the word in a comment is not one.
    for asking in ["'password'", "\"password\"", "/auth/reauth"] {
        be::sure!(!SCRIPT.contains(asking), "connect.js asks for a password: {asking}")?;
    }
    be::eq!(SCRIPT.matches("window.open('/api/v1/auth/oidc/start'").count(), 1)?;
    be::eq!(SCRIPT.matches("confirmButton()").count(), 4, "the confirmation is offered from a button only")?;
    be::sure!(!SCRIPT.contains("link('/api/v1/auth/oidc/start'"), "the confirmation is a plain link again")?;
    Ok(())
}

/// Nothing connects without a click: `finishConnection`, the one function that mints a token and calls finish, is
/// never called directly, only handed to `button(...)` as its click handler, and the minting and the finish call
/// appear nowhere else; `slack=ok` triggers nothing; after minting, every failure revokes the token. Read on the
/// script's text: every line naming `finishConnection` is its definition, a comment, or a `button(` call passing it.
/// Mutations: an automatic call on page load or on `slack=ok`, a second place minting or finishing, a failure path
/// that keeps the minted token.
#[test]
fn the_script_connects_only_on_a_click() -> erris::Result<()> {
    const DEFINITION: &str = "async function finishConnection() {";
    be::sure!(!SCRIPT.contains("autoFinish"), "connect.js finishes automatically")?;
    be::sure!(!SCRIPT.contains("=== 'ok'") && !SCRIPT.contains("== 'ok'"), "connect.js acts on slack=ok")?;
    be::eq!(SCRIPT.matches("finishConnection(").count(), 1, "finishConnection is called directly")?;
    let mut handlers = 0;
    for line in SCRIPT.lines().map(str::trim).filter(|line| line.contains("finishConnection")) {
        if line == DEFINITION || line.starts_with("//") {
            continue;
        }
        be::sure!(line.contains("button(") && line.contains(", finishConnection)"), "not a click handler: {line}")?;
        handlers += 1;
    }
    be::eq!(handlers, 2)?;
    let (_, after) = be::some!(SCRIPT.split_once(DEFINITION))?;
    let (body, _) = be::some!(after.split_once("\n}\n"))?;
    for call in ["fetch('/api/v1/tokens', {", "fetch(BASE + '/finish', {"] {
        be::eq!(body.matches(call).count(), 1, "{call} in finishConnection")?;
        be::eq!(SCRIPT.matches(call).count(), 1, "{call} outside finishConnection")?;
    }
    be::eq!(body.matches("await revokeToken(tokenId);").count(), 3, "a failure after minting keeps the token")?;
    be::contains!(SCRIPT, "'/api/v1/tokens/' + encodeURIComponent(tokenId)")?;
    be::contains!(SCRIPT, "method: 'DELETE'")?;
    Ok(())
}

/// No screen of the page is a dead end: a screen that shows only text is one the page leaves by itself, and every
/// other one offers a way on, the success screen a link to OpenTodo. Read on the script's text: a one-line
/// `show(paragraph(...));` with no second node after `), ` shows text alone. Mutations: the link dropped from the
/// success screen or from an error.
#[test]
fn every_screen_the_page_stays_on_offers_a_way_on() -> erris::Result<()> {
    const PASSING: [&str; 2] =
        ["show(paragraph('Connecting…'));", "show(paragraph('Confirm sign-in in the window that opened…'));"];
    let alone: Vec<&str> = SCRIPT
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("show(paragraph(") && line.ends_with("));") && !line.contains("), "))
        .filter(|line| !PASSING.contains(line))
        .collect();
    be::eq!(alone, Vec::<&str>::new(), "a screen with text alone")?;
    be::contains!(SCRIPT, "within a couple of minutes.'), openTodoLink());")?;
    be::contains!(SCRIPT, "return link('/', 'Go to OpenTodo');")?;
    Ok(())
}

/// The stand-in for Slack: `oauth.v2.access` grants the code `full` both to-do scopes, the code `partial` only
/// reading, and refuses any other code; `users.info` names `U1` for the user token and refuses any other token for
/// a missing scope.
fn slack_script(seen: &Seen) -> (StatusCode, Value) {
    if seen.path.ends_with("/users.info") {
        let named = seen.authorization.as_deref() == Some(format!("Bearer {SLACK_USER_TOKEN}").as_str())
            && seen.param("user").as_deref() == Some("U1");
        if named {
            let user = json!({ "id": "U1", "name": "anna", "profile": { "display_name": "Ann S." } });
            return (StatusCode::OK, json!({ "ok": true, "user": user }));
        }
        return (StatusCode::OK, json!({ "ok": false, "error": "missing_scope" }));
    }
    if !seen.path.ends_with("/oauth.v2.access") {
        return (StatusCode::NOT_FOUND, json!({ "ok": false, "error": "unknown_method" }));
    }
    let scope = match seen.param("code").as_deref() {
        Some("full") => "todos:read,todos:write,users:read",
        Some("partial") => "todos:read,users:read",
        _ => return (StatusCode::OK, json!({ "ok": false, "error": "invalid_code" })),
    };
    let grant = json!({
        "ok": true,
        "authed_user": { "id": "U1", "scope": scope, "access_token": SLACK_USER_TOKEN },
        "team": { "id": "T1" },
    });
    (StatusCode::OK, grant)
}

/// The stand-in for OpenTodo: `GET /api/v1/me` knows the good token, refuses the dead one with 401 and fails with
/// 500 for the flaky one; the export says `slack` is on the person's list already.
fn opentodo_script(seen: &Seen) -> (StatusCode, Value) {
    if seen.path == "/api/v1/export" {
        return (StatusCode::OK, json!({ "user_prefs": [{ "id": "me", "app_link_schemes": "[\"slack\"]" }] }));
    }
    if seen.path != "/api/v1/me" {
        return (StatusCode::NOT_FOUND, json!({ "error": { "code": "not_found", "message": "no route" } }));
    }
    let bearer = |token: &str| seen.authorization.as_deref() == Some(format!("Bearer {token}").as_str());
    if bearer(GOOD_TOKEN) {
        return (StatusCode::OK, json!({ "user": { "id": "O1", "email": "anna@example.com", "name": "Ann" } }));
    }
    if bearer(FLAKY_TOKEN) {
        return (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": { "code": "internal", "message": "down" } }));
    }
    (StatusCode::UNAUTHORIZED, json!({ "error": { "code": "unauthorized", "message": "bad token" } }))
}

/// The service against fresh stand-ins: its base address, the store, a pool on the store's schema, and the logs of
/// the Slack and OpenTodo stand-ins.
struct Rig {
    base: String,
    store: Store,
    pool: PgPool,
    slack: Log,
    opentodo: Log,
    client: reqwest::Client,
}

async fn rig() -> erris::Result<Rig> {
    rig_at(PUBLIC).await
}

/// [`rig`] with `public` as `PUBLIC_URL`.
async fn rig_at(public: &str) -> erris::Result<Rig> {
    let (store, pool) = fresh_store().await?;
    let (slack_base, slack) = stand_in(slack_script).await?;
    let (opentodo_base, opentodo) = stand_in(opentodo_script).await?;
    let slack_api = format!("{slack_base}/api");
    let app = slack::App::new(&slack_api, AUTHORIZE, "CID", "client-secret", None)?;
    let (connected, _) = mpsc::unbounded_channel();
    let public = Public::parse(public)?;
    let metrics = Arc::new(Metrics::new());
    let fleet = Arc::new(Fleet::new(
        Settings {
            slack_api_url: slack_api.clone(),
            opentodo_url: opentodo_base.clone(),
            zone: Zone { tz: TimeZone::UTC, name: "UTC".to_owned(), default_time: jiff::civil::time(9, 0, 0, 0) },
            dry_run: false,
            cooldown: Duration::ZERO,
            continue_after: CONTINUE_AFTER,
            hooks_url: None,
            metrics: Arc::clone(&metrics),
        },
        Arc::new(AtomicI64::new(0)),
        Clock::default(),
    ));
    let web = Web::new(store.clone(), Arc::new(app), public, opentodo_base, slack_api, connected, None, false, fleet);
    let health = Health { last_round: Arc::new(AtomicI64::new(0)), stale_after: 240, metrics };
    let base = serve(router(web, health)).await?;
    Ok(Rig { base, store, pool, slack, opentodo, client: browser()? })
}

impl Rig {
    async fn get(&self, path: &str, cookies: Option<&str>) -> erris::Result<reqwest::Response> {
        let mut request = self.client.get(format!("{}{path}", self.base));
        if let Some(cookies) = cookies {
            request = request.header("cookie", cookies);
        }
        Ok(request.send().await?)
    }

    async fn finish(
        &self,
        origin: Option<&str>,
        content_type: &str,
        cookies: Option<&str>,
        body: &str,
    ) -> erris::Result<reqwest::Response> {
        let mut request = self
            .client
            .post(format!("{}{BASE}/finish", self.base))
            .header("content-type", content_type)
            .body(body.to_owned());
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        if let Some(cookies) = cookies {
            request = request.header("cookie", cookies);
        }
        Ok(request.send().await?)
    }

    async fn pending_rows(&self) -> erris::Result<i64> {
        count(&self.pool, "SELECT count(*) FROM pending_slack").await
    }
}

fn location(answer: &reqwest::Response) -> erris::Result<String> {
    let found = header_values(answer.headers(), "location");
    let mut found = found.into_iter();
    let first = be::some!(found.next())?;
    be::none!(found.next())?;
    Ok(first)
}

/// The value a `Set-Cookie` gives `name`, or `None` when the answer sets no such cookie.
fn cookie_value(answer: &reqwest::Response, name: &str) -> Option<String> {
    header_values(answer.headers(), "set-cookie").into_iter().find_map(|line| {
        let pair = line.split(';').next()?.to_owned();
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| value.to_owned())
    })
}

fn body_error(body: &Value) -> Option<&str> {
    body.get("error").and_then(Value::as_str)
}

/// Start, callback and finish make one connection with the grant's ids and both tokens; each cookie is set and
/// cleared as specified, and the browser goes to Slack with the state of its cookie and the public callback.
/// Mutations: the state in the URL differing from the cookie, the pending cookie not set or the state cookie not
/// cleared at the callback, the pending cookie not cleared at finish, the wrong ids or tokens kept, `Secure` lost.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn start_callback_finish_make_one_connection() -> erris::Result<()> {
    let rig = rig().await?;
    let started = rig.get(&format!("{BASE}/slack/start"), None).await?;
    be::eq!(started.status(), reqwest::StatusCode::FOUND)?;
    assert_hardened(started.headers())?;
    let to_slack = reqwest::Url::parse(&location(&started)?)?;
    be::sure!(to_slack.as_str().starts_with(AUTHORIZE), "start sent the browser to {to_slack}")?;
    let param = |name: &str| to_slack.query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned());
    be::eq!(param("redirect_uri"), Some(format!("{PUBLIC}{BASE}/slack/callback")))?;
    let state = be::some!(param("state"))?;
    be::eq!(state.len(), 64)?;
    be::eq!(
        header_values(started.headers(), "set-cookie"),
        vec![format!("__Host-sss_state={state}; Path=/; Max-Age=600; HttpOnly; SameSite=Lax; Secure")]
    )?;

    let back = rig
        .get(&format!("{BASE}/slack/callback?code=full&state={state}"), Some(&format!("a=1; __Host-sss_state={state}")))
        .await?;
    be::eq!(back.status(), reqwest::StatusCode::FOUND)?;
    be::eq!(location(&back)?, format!("{BASE}/connect?slack=ok"))?;
    let pending_id = be::some!(cookie_value(&back, "__Host-sss_pending"))?;
    be::eq!(
        header_values(back.headers(), "set-cookie"),
        vec![
            format!("__Host-sss_pending={pending_id}; Path=/; Max-Age=900; HttpOnly; SameSite=Lax; Secure"),
            "__Host-sss_state=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax; Secure".to_owned(),
        ]
    )?;
    let exchanges = requests(&rig.slack);
    be::eq!(exchanges.len(), 1)?;
    let exchange = be::some!(exchanges.first())?;
    be::eq!(exchange.param("code"), Some("full".to_owned()))?;
    be::eq!(exchange.param("redirect_uri"), Some(format!("{PUBLIC}{BASE}/slack/callback")))?;

    let cookies = format!("session=opentodo; __Host-sss_pending={pending_id}");
    let status: Value = rig.get(&format!("{BASE}/status"), Some(&cookies)).await?.json().await?;
    be::eq!(status, json!({ "slack": true, "slack_user": "Ann S." }))?;

    let body = json!({ "token": GOOD_TOKEN }).to_string();
    let finished = rig.finish(Some(PUBLIC), "application/json", Some(&cookies), &body).await?;
    be::eq!(finished.status(), reqwest::StatusCode::OK)?;
    assert_hardened(finished.headers())?;
    be::eq!(
        header_values(finished.headers(), "set-cookie"),
        vec!["__Host-sss_pending=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax; Secure"]
    )?;
    let answer: Value = finished.json().await?;
    be::eq!(answer, json!({ "ok": true, "name": "Ann" }))?;
    let asked = requests(&rig.opentodo);
    let bearer = Some(format!("Bearer {GOOD_TOKEN}"));
    be::eq!(
        asked.iter().map(|seen| (seen.path.clone(), seen.authorization.clone())).collect::<Vec<_>>(),
        vec![("/api/v1/me".to_owned(), bearer.clone()), ("/api/v1/export".to_owned(), bearer)]
    )?;

    let connections = rig.store.active_connections().await?;
    be::eq!(connections.len(), 1)?;
    let connection = be::some!(connections.first())?;
    be::eq!(connection.slack_user_id, "U1")?;
    be::eq!(connection.slack_team_id, "T1")?;
    be::eq!(connection.slack_token, SLACK_USER_TOKEN)?;
    be::eq!(connection.opentodo_user_id, "O1")?;
    be::eq!(connection.opentodo_token, GOOD_TOKEN)?;
    be::sure!(connection.app_links, "the Slack links OpenTodo opens were not remembered")?;
    be::eq!(rig.pending_rows().await?, 0)?;
    Ok(())
}

/// A callback whose state is not the cookie's is refused before Slack is asked or anything is kept; a denial and a
/// grant without both to-do scopes, or a code Slack refuses, go back to the page with their outcome and keep
/// nothing. Under https only the `__Host-` state cookie counts. Mutations: the state check after the exchange or
/// skipped without a cookie, the plain cookie name read under https, the scope check dropped or asking only one
/// scope, a denial handled as a code.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_callback_keeps_nothing_unless_state_and_scopes_hold() -> erris::Result<()> {
    let rig = rig().await?;
    for (query, cookies) in [
        ("code=full&state=bbbb", Some("__Host-sss_state=aaaa")),
        ("code=full&state=aaaa", None),
        ("code=full&state=aaaa", Some("sss_state=aaaa")),
        ("code=full&state=aaaa", Some("x__Host-sss_state=aaaa")),
        ("code=full", Some("__Host-sss_state=aaaa")),
    ] {
        let answer = rig.get(&format!("{BASE}/slack/callback?{query}"), cookies).await?;
        be::eq!(answer.status(), reqwest::StatusCode::BAD_REQUEST)?;
        be::empty!(header_values(answer.headers(), "set-cookie"))?;
        assert_hardened(answer.headers())?;
    }
    be::empty!(requests(&rig.slack))?;

    let denied = rig
        .get(&format!("{BASE}/slack/callback?error=access_denied&state=aaaa"), Some("__Host-sss_state=aaaa"))
        .await?;
    be::eq!(denied.status(), reqwest::StatusCode::FOUND)?;
    be::eq!(location(&denied)?, format!("{BASE}/connect?slack=denied"))?;
    be::empty!(requests(&rig.slack))?;

    let partial =
        rig.get(&format!("{BASE}/slack/callback?code=partial&state=aaaa"), Some("__Host-sss_state=aaaa")).await?;
    be::eq!(partial.status(), reqwest::StatusCode::FOUND)?;
    be::eq!(location(&partial)?, format!("{BASE}/connect?slack=scopes"))?;
    be::none!(cookie_value(&partial, "__Host-sss_pending"))?;

    let refused =
        rig.get(&format!("{BASE}/slack/callback?code=stale&state=aaaa"), Some("__Host-sss_state=aaaa")).await?;
    be::eq!(refused.status(), reqwest::StatusCode::FOUND)?;
    be::eq!(location(&refused)?, format!("{BASE}/connect?slack=failed"))?;
    be::none!(cookie_value(&refused, "__Host-sss_pending"))?;

    be::eq!(requests(&rig.slack).len(), 2)?;
    be::eq!(rig.pending_rows().await?, 0)?;
    be::empty!(rig.store.active_connections().await?)?;
    Ok(())
}

/// Finish refuses a foreign or missing origin, a body not declared JSON, a browser without a Slack half and a token
/// OpenTodo refuses, each leaving the Slack half in place; an unknown or expired half is 409 and its cookie cleared.
/// Mutations: the origin check dropped, the pending row taken before the token is checked, an OpenTodo outage read
/// as a bad token, a 409 that keeps the cookie, the content type not checked.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn finish_refuses_and_keeps_the_slack_half() -> erris::Result<()> {
    let rig = rig().await?;
    let id = rig
        .store
        .save_pending(&PendingSlack {
            slack_user_id: "U1".to_owned(),
            slack_team_id: "T1".to_owned(),
            slack_token: SLACK_USER_TOKEN.to_owned(),
        })
        .await?;
    let cookies = format!("__Host-sss_pending={id}");
    let good = json!({ "token": GOOD_TOKEN }).to_string();
    let json_type = "application/json";
    let refusals = [
        (Some("https://todo.example.com.evil.io"), json_type, Some(cookies.clone()), good.clone(), 403, "bad_origin"),
        (Some("http://todo.example.com"), json_type, Some(cookies.clone()), good.clone(), 403, "bad_origin"),
        (None, json_type, Some(cookies.clone()), good.clone(), 403, "bad_origin"),
        (Some(PUBLIC), "text/plain", Some(cookies.clone()), good.clone(), 415, "not_json"),
        (Some(PUBLIC), json_type, Some(cookies.clone()), "{\"tok\":1}".to_owned(), 400, "bad_body"),
        (Some(PUBLIC), json_type, None, good.clone(), 409, "no_slack"),
        (Some(PUBLIC), json_type, Some(format!("sss_pending={id}")), good.clone(), 409, "no_slack"),
        (Some(PUBLIC), json_type, Some(cookies.clone()), json!({ "token": DEAD_TOKEN }).to_string(), 400, "bad_token"),
        (
            Some(PUBLIC),
            json_type,
            Some(cookies.clone()),
            json!({ "token": FLAKY_TOKEN }).to_string(),
            502,
            "opentodo_unavailable",
        ),
    ];
    for (origin, content_type, cookies, body, status, error) in refusals {
        let answer = rig.finish(origin, content_type, cookies.as_deref(), &body).await?;
        be::eq!(answer.status().as_u16(), status, "{origin:?} {content_type} {cookies:?} {body}")?;
        be::empty!(header_values(answer.headers(), "set-cookie"))?;
        assert_hardened(answer.headers())?;
        let answer: Value = answer.json().await?;
        be::eq!(body_error(&answer), Some(error))?;
        be::eq!(rig.pending_rows().await?, 1)?;
    }
    // Only the dead and the flaky token reached OpenTodo: every other refusal comes before it is asked.
    be::eq!(requests(&rig.opentodo).len(), 2)?;

    let cleared = vec!["__Host-sss_pending=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax; Secure".to_owned()];
    let unknown = format!("__Host-sss_pending={}", "0".repeat(64));
    let answer = rig.finish(Some(PUBLIC), json_type, Some(&unknown), &good).await?;
    be::eq!(answer.status(), reqwest::StatusCode::CONFLICT)?;
    be::eq!(header_values(answer.headers(), "set-cookie"), cleared.clone())?;
    let answer: Value = answer.json().await?;
    be::eq!(body_error(&answer), Some("slack_expired"))?;

    sqlx::query("UPDATE pending_slack SET created_at = now() - interval '16 minutes'").execute(&rig.pool).await?;
    let answer = rig.finish(Some(PUBLIC), json_type, Some(&cookies), &good).await?;
    be::eq!(answer.status(), reqwest::StatusCode::CONFLICT)?;
    be::eq!(header_values(answer.headers(), "set-cookie"), cleared)?;
    let answer: Value = answer.json().await?;
    be::eq!(body_error(&answer), Some("slack_expired"))?;
    be::empty!(rig.store.active_connections().await?)?;
    Ok(())
}

/// The status answers from the store: no cookie is no Slack half; a live half names its Slack user as Slack shows
/// them, or by id when Slack will not name them; an expired or unknown half is none and its cookie is cleared; a
/// peek spends nothing. Mutations: the cookie alone trusted, the row taken by the status, the name lookup's failure
/// failing the status, the stale cookie kept, the user id shown where Slack gave a name.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_status_names_the_slack_half_from_the_store() -> erris::Result<()> {
    let rig = rig().await?;
    let status = |answer: reqwest::Response| {
        async move {
            be::eq!(answer.status(), reqwest::StatusCode::OK)?;
            assert_hardened(answer.headers())?;
            let cookies = header_values(answer.headers(), "set-cookie");
            let body: Value = answer.json().await?;
            erris::Result::Ok((body, cookies))
        }
    };
    let cleared = vec!["__Host-sss_pending=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax; Secure".to_owned()];

    let (body, cookies) = status(rig.get(&format!("{BASE}/status"), Some("session=opentodo")).await?).await?;
    be::eq!(body, json!({ "slack": false }))?;
    be::empty!(cookies)?;

    let named = rig
        .store
        .save_pending(&PendingSlack {
            slack_user_id: "U1".to_owned(),
            slack_team_id: "T1".to_owned(),
            slack_token: SLACK_USER_TOKEN.to_owned(),
        })
        .await?;
    let unnamed = rig
        .store
        .save_pending(&PendingSlack {
            slack_user_id: "U2".to_owned(),
            slack_team_id: "T1".to_owned(),
            slack_token: "xoxp-2-without-users-read".to_owned(),
        })
        .await?;
    for _ in 0..2 {
        let (body, cookies) =
            status(rig.get(&format!("{BASE}/status"), Some(&format!("__Host-sss_pending={named}"))).await?).await?;
        be::eq!(body, json!({ "slack": true, "slack_user": "Ann S." }))?;
        be::empty!(cookies)?;
    }
    let (body, cookies) =
        status(rig.get(&format!("{BASE}/status"), Some(&format!("__Host-sss_pending={unnamed}"))).await?).await?;
    be::eq!(body, json!({ "slack": true, "slack_user": "U2" }))?;
    be::empty!(cookies)?;
    be::eq!(rig.pending_rows().await?, 2)?;
    let lookups: Vec<Option<String>> = requests(&rig.slack)
        .iter()
        .filter(|seen| seen.path.ends_with("/users.info"))
        .map(|s| s.param("user"))
        .collect();
    be::eq!(lookups, vec![Some("U1".to_owned()), Some("U1".to_owned()), Some("U2".to_owned())])?;

    sqlx::query("UPDATE pending_slack SET created_at = now() - interval '16 minutes' WHERE id = $1")
        .bind(&named)
        .execute(&rig.pool)
        .await?;
    for id in [named, "0".repeat(64)] {
        let (body, cookies) =
            status(rig.get(&format!("{BASE}/status"), Some(&format!("__Host-sss_pending={id}"))).await?).await?;
        be::eq!(body, json!({ "slack": false }))?;
        be::eq!(cookies, cleared.clone())?;
    }
    Ok(())
}

/// With an http `PUBLIC_URL` (a local run) the flow keeps the plain cookie names on the service's path and reads only
/// those. Mutations: the `__Host-` names or `Path=/` used under http, the https name read under http.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_local_run_keeps_the_plain_cookies() -> erris::Result<()> {
    let rig = rig_at("http://127.0.0.1:8080").await?;
    let started = rig.get(&format!("{BASE}/slack/start"), None).await?;
    let state = be::some!(cookie_value(&started, "sss_state"))?;
    be::eq!(
        header_values(started.headers(), "set-cookie"),
        vec![format!("sss_state={state}; Path=/api/slack-sync; Max-Age=600; HttpOnly; SameSite=Lax")]
    )?;
    let callback = format!("{BASE}/slack/callback?code=full&state={state}");
    let foreign = rig.get(&callback, Some(&format!("__Host-sss_state={state}"))).await?;
    be::eq!(foreign.status(), reqwest::StatusCode::BAD_REQUEST)?;
    let back = rig.get(&callback, Some(&format!("sss_state={state}"))).await?;
    be::eq!(location(&back)?, format!("{BASE}/connect?slack=ok"))?;
    let pending_id = be::some!(cookie_value(&back, "sss_pending"))?;
    be::eq!(
        header_values(back.headers(), "set-cookie"),
        vec![
            format!("sss_pending={pending_id}; Path=/api/slack-sync; Max-Age=900; HttpOnly; SameSite=Lax"),
            "sss_state=; Path=/api/slack-sync; Max-Age=0; HttpOnly; SameSite=Lax".to_owned(),
        ]
    )?;
    let status: Value =
        rig.get(&format!("{BASE}/status"), Some(&format!("sss_pending={pending_id}"))).await?.json().await?;
    be::eq!(status, json!({ "slack": true, "slack_user": "Ann S." }))?;
    let status: Value =
        rig.get(&format!("{BASE}/status"), Some(&format!("__Host-sss_pending={pending_id}"))).await?.json().await?;
    be::eq!(status, json!({ "slack": false }))?;
    Ok(())
}

/// A finished connection gets its first full pass by itself: Slack's to-dos are listed once, with the new person's
/// token, before they ask for anything. Mutations: no pass requested at finish, the pass asked for another person,
/// two passes.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_finished_connection_gets_its_first_pass() -> erris::Result<()> {
    let rig = crate::test_rig::rig(Duration::ZERO).await?;
    rig.connect("U1", "O1").await?;
    be::eq!(finish_on(&rig, None).await?, reqwest::StatusCode::OK)?;
    let listings = || {
        let bearers: Vec<Option<String>> =
            rig.slack_calls("todos.list").into_iter().map(|seen| seen.authorization).collect();
        bearers
    };
    be::sure!(until(|| !listings().is_empty()).await, "no first pass")?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    be::eq!(listings(), vec![Some(format!("Bearer {SLACK_USER_TOKEN}"))])?;
    Ok(())
}

/// The connect flow served on the stateful stand-ins of [`crate::test_rig`] with the first passes listening and
/// `hooks_url` as `HOOKS_URL`, and `U7` of workspace `T1` finishing it with the good token: the status of the finish
/// answer.
async fn finish_on(rig: &crate::test_rig::Rig, hooks_url: Option<&str>) -> erris::Result<reqwest::StatusCode> {
    finish_with(rig, hooks_url, false).await
}

/// [`finish_on`] with `agent_changes` as `OPENTODO_ALLOW_AGENT_CHANGES`.
async fn finish_with(
    rig: &crate::test_rig::Rig,
    hooks_url: Option<&str>,
    agent_changes: bool,
) -> erris::Result<reqwest::StatusCode> {
    let (connected, first_passes) = mpsc::unbounded_channel();
    tokio::spawn(rig.commands.clone().first_passes(first_passes));
    let app = slack::App::new(&rig.slack_api, AUTHORIZE, "CID", "client-secret", None)?;
    let public = Public::parse(PUBLIC)?;
    let web = Web::new(
        rig.store.clone(),
        Arc::new(app),
        public,
        rig.opentodo_base.clone(),
        rig.slack_api.clone(),
        connected,
        hooks_url.map(str::to_owned),
        agent_changes,
        Arc::clone(&rig.fleet),
    );
    let health =
        Health { last_round: Arc::new(AtomicI64::new(0)), stale_after: 240, metrics: Arc::clone(&rig.metrics) };
    let base = serve(router(web, health)).await?;
    let pending = PendingSlack {
        slack_user_id: "U7".to_owned(),
        slack_team_id: "T1".to_owned(),
        slack_token: SLACK_USER_TOKEN.to_owned(),
    };
    let id = rig.store.save_pending(&pending).await?;
    let finished = browser()?
        .post(format!("{base}{BASE}/finish"))
        .header("content-type", "application/json")
        .header("origin", PUBLIC)
        .header("cookie", format!("__Host-sss_pending={id}"))
        .body(json!({ "token": GOOD_TOKEN }).to_string())
        .send()
        .await?;
    Ok(finished.status())
}

/// Connecting puts `slack` on the person's list of apps whose links OpenTodo opens, remembers that, and the task of
/// the first pass links into the Slack app. When OpenTodo cannot keep it (a list it cannot read, as on an encrypted
/// account) nothing is written or stored and the task links to the web address; when OpenTodo's export fails, the
/// person is still connected and the first pass still runs. Mutations: the answer not stored, `true` stored for
/// `false`, the stored flag not reaching the pass, a failed call failing the connect or skipping the first pass, the
/// call made only after the first pass was asked for.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn connecting_allows_the_slack_links_where_opentodo_lets_it() -> erris::Result<()> {
    let app_link = "[Open in Slack](slack://channel?team=T1&id=C1&message=1700000000.000100)";
    let web_link = "[Open in Slack](https://x.slack.com/archives/C1/p1700000000000100)";
    let cases = [
        ("allowed", false, "", true, app_link, r#"["slack"]"#),
        ("refused", false, "sealed:x", false, web_link, "sealed:x"),
        ("failed", true, "", false, web_link, ""),
    ];
    for (case, export_fails, schemes, allowed, link, kept) in cases {
        let rig = crate::test_rig::rig(Duration::ZERO).await?;
        {
            let mut world = rig.world();
            world.export_fails = export_fails;
            world.app_link_schemes = schemes.to_owned();
            world.todos.push(crate::test_rig::todo("T1", "pending", "Call Bob", Some(("C1", "1700000000.000100"))));
        }
        be::eq!(finish_on(&rig, None).await?, reqwest::StatusCode::OK, "{case}")?;
        be::sure!(until(|| !rig.titles().is_empty()).await, "{case}: no first pass")?;
        let connection = be::some!(rig.store.connection_by_slack_user("U7").await?, "{case}")?;
        be::eq!(connection.app_links, allowed, "{case}")?;
        let description = rig.world().tasks.first().and_then(|task| task.get("description").cloned());
        let description = description.as_ref().and_then(Value::as_str).unwrap_or_default().to_owned();
        be::sure!(description.starts_with(link), "{case}: {description}")?;
        be::eq!(rig.world().app_link_schemes, kept, "{case}")?;
    }
    Ok(())
}

/// With `OPENTODO_ALLOW_AGENT_CHANGES`, connecting reads the person's agent access and turns it on with exactly
/// `{"allow_writes":true}` under the new token, and the connection remembers it; with the setting off nothing is asked.
/// OpenTodo refusing (403) or failing (500) leaves the person connected, the row unset and the first pass run.
/// Mutations: the setting not read (asked when off, or not asked when on); the answer not stored, or stored on a
/// refusal; a refusal or a failure failing the connect or skipping the first pass.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn connecting_lets_ai_apps_change_tasks_when_the_setting_says_so() -> erris::Result<()> {
    let put = ("PUT".to_owned(), json!({ "allow_writes": true }));
    let get = ("GET".to_owned(), Value::Null);
    let cases = [
        ("on", true, None, vec![get.clone(), put], true),
        ("off", false, None, vec![], false),
        ("refused", true, Some(StatusCode::FORBIDDEN), vec![get.clone()], false),
        ("failed", true, Some(StatusCode::INTERNAL_SERVER_ERROR), vec![get], false),
    ];
    for (case, setting, refusal, calls, set) in cases {
        let rig = crate::test_rig::rig(Duration::ZERO).await?;
        {
            let mut world = rig.world();
            world.agent_refusal = refusal;
            world.todos.push(crate::test_rig::todo("T1", "pending", "Call Bob", None));
        }
        be::eq!(finish_with(&rig, None, setting).await?, reqwest::StatusCode::OK, "{case}")?;
        let asked: Vec<Seen> =
            requests(&rig.opentodo).into_iter().filter(|seen| seen.path == "/api/v1/me/agent-access").collect();
        let bearer = Some(format!("Bearer {GOOD_TOKEN}"));
        be::sure!(asked.iter().all(|seen| seen.authorization == bearer), "{case}: {asked:?}")?;
        let asked: Vec<(String, Value)> = asked.into_iter().map(|seen| (seen.method.to_string(), seen.body)).collect();
        be::eq!(asked, calls, "{case}")?;
        let connection = be::some!(rig.store.connection_by_slack_user("U7").await?, "{case}")?;
        be::eq!(connection.agent_changes_set, set, "{case}")?;
        be::eq!(rig.world().agent_writes.contains(GOOD_TOKEN), set, "{case}")?;
        be::sure!(until(|| !rig.titles().is_empty()).await, "{case}: no first pass")?;
    }
    Ok(())
}

/// In a dry run, connecting with `HOOKS_URL` and `OPENTODO_ALLOW_AGENT_CHANGES` set asks nothing of the agent access
/// and makes no webhook call: the replaced connection's webhook is not deleted and no new one is made or stored. The
/// person is connected and the first pass still runs. Mutations: the dry run not read for the switch (a `PUT` to the
/// agent access), or for the webhooks (`POST /webhooks`, a `DELETE` of the old one).
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_dry_run_connect_turns_on_no_switch_and_makes_no_webhook() -> erris::Result<()> {
    let hooks_url = "https://todo.example.com/api/slack-sync/hooks/opentodo";
    let rig = crate::test_rig::dry_rig().await?;
    let old = rig.connect("U7", "O7").await?;
    rig.store
        .set_webhook(old.id, Some(&store::Hook { id: "w-old".to_owned(), secret: "whsec_old".to_owned() }))
        .await?;
    rig.world().webhooks.insert("w-old".to_owned(), json!({ "id": "w-old", "url": hooks_url, "events": [] }));
    be::eq!(finish_with(&rig, Some(hooks_url), true).await?, reqwest::StatusCode::OK)?;
    let touched: Vec<String> = requests(&rig.opentodo)
        .into_iter()
        .filter(|seen| seen.path == "/api/v1/me/agent-access" || seen.path.starts_with("/api/v1/webhooks"))
        .map(|seen| format!("{} {}", seen.method, seen.path))
        .collect();
    be::empty!(touched)?;
    let connection = be::some!(rig.store.connection_by_slack_user("U7").await?)?;
    be::none!(connection.webhook)?;
    be::sure!(!connection.agent_changes_set, "a dry run marked the connection")?;
    be::sure!(rig.world().webhooks.contains_key("w-old"), "a dry run deleted the old webhook")?;
    be::sure!(until(|| !rig.slack_calls("todos.list").is_empty()).await, "no first pass")?;
    Ok(())
}

/// With `HOOKS_URL`, a reconnect deletes the webhook of the connection it replaced, with the new token, and the new
/// connection gets a webhook of its own, made for that address and stored; OpenTodo refusing the webhook leaves the
/// person connected, without one, with the first pass still run. Mutations: the old webhook read after the row is
/// replaced (it is then gone and never deleted), the new one not made or not stored, a webhook failure failing the
/// connect or skipping the first pass.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_reconnect_replaces_the_webhook_and_a_failure_does_not_fail_it() -> erris::Result<()> {
    let hooks_url = "https://todo.example.com/api/slack-sync/hooks/opentodo";
    let rig = crate::test_rig::rig(Duration::ZERO).await?;
    let old = rig.connect("U7", "O7").await?;
    let old_hook = store::Hook { id: "w-old".to_owned(), secret: "whsec_old".to_owned() };
    rig.store.set_webhook(old.id, Some(&old_hook)).await?;
    rig.world().webhooks.insert("w-old".to_owned(), json!({ "id": "w-old", "url": hooks_url, "events": [] }));
    be::eq!(finish_on(&rig, Some(hooks_url)).await?, reqwest::StatusCode::OK)?;
    let deleted: Vec<Option<String>> = requests(&rig.opentodo)
        .into_iter()
        .filter(|seen| seen.method == reqwest::Method::DELETE && seen.path == "/api/v1/webhooks/w-old")
        .map(|seen| seen.authorization)
        .collect();
    be::eq!(deleted, vec![Some(format!("Bearer {GOOD_TOKEN}"))])?;
    let connection = be::some!(rig.store.connection_by_slack_user("U7").await?)?;
    let hook = be::some!(connection.webhook)?;
    let made = be::some!(rig.world().webhooks.get(&hook.id).cloned())?;
    be::eq!(made.get("url"), Some(&json!(hooks_url)))?;
    be::sure!(!rig.world().webhooks.contains_key("w-old"), "the old webhook stayed")?;

    let rig = crate::test_rig::rig(Duration::ZERO).await?;
    rig.world().webhook_refusal = Some((StatusCode::INTERNAL_SERVER_ERROR, "internal"));
    rig.world().todos.push(crate::test_rig::todo("T1", "pending", "Call Bob", None));
    be::eq!(finish_on(&rig, Some(hooks_url)).await?, reqwest::StatusCode::OK)?;
    let connection = be::some!(rig.store.connection_by_slack_user("U7").await?)?;
    be::none!(connection.webhook)?;
    be::sure!(until(|| !rig.titles().is_empty()).await, "no first pass")?;
    Ok(())
}

/// The connect step holds the person while it keeps the new connection's webhook: a watch round that comes while
/// OpenTodo is still making that webhook passes the person by, and one webhook is made and stored. Mutation: the hold
/// removed, so the round, reading the row before the webhook is stored, makes a second one and overwrites the first.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_watch_round_during_the_connect_makes_no_second_webhook() -> erris::Result<()> {
    let hooks_url = "https://todo.example.com/api/slack-sync/hooks/opentodo";
    let rig = crate::test_rig::paced_hooks_rig(hooks_url, Duration::from_millis(500)).await?;
    let making = || {
        requests(&rig.opentodo)
            .iter()
            .any(|seen| seen.method == reqwest::Method::POST && seen.path == "/api/v1/webhooks")
    };
    let round = async {
        // OpenTodo has the request to make the webhook and holds its answer back for the pace.
        let started = until(making).await;
        rig.fleet.watch_round(&rig.store).await;
        started
    };
    let (finished, started) = tokio::join!(finish_on(&rig, Some(hooks_url)), round);
    be::eq!(finished?, reqwest::StatusCode::OK)?;
    be::sure!(started, "the connect step never made a webhook")?;
    let made: Vec<String> = rig.world().webhooks.keys().cloned().collect();
    be::len!(made, 1)?;
    let connection = be::some!(rig.store.connection_by_slack_user("U7").await?)?;
    let stored = be::some!(connection.webhook)?;
    be::eq!(made, vec![stored.id])?;
    Ok(())
}

/// The usual reconnect follows a disabled connection: its webhook is deleted in OpenTodo all the same. Mutation: the
/// old webhook read from the active connection only, which a disabled one is not.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_reconnect_after_a_disable_deletes_the_old_webhook() -> erris::Result<()> {
    let hooks_url = "https://todo.example.com/api/slack-sync/hooks/opentodo";
    let rig = crate::test_rig::rig(Duration::ZERO).await?;
    let old = rig.connect("U7", "O7").await?;
    rig.store
        .set_webhook(old.id, Some(&store::Hook { id: "w-old".to_owned(), secret: "whsec_old".to_owned() }))
        .await?;
    rig.store.disable(old.id, "OpenTodo token no longer works").await?;
    rig.world().webhooks.insert("w-old".to_owned(), json!({ "id": "w-old", "url": hooks_url, "events": [] }));
    be::eq!(finish_on(&rig, Some(hooks_url)).await?, reqwest::StatusCode::OK)?;
    be::sure!(!rig.world().webhooks.contains_key("w-old"), "the disabled connection's webhook stayed")?;
    be::len!(rig.world().webhooks, 1)?;
    Ok(())
}
