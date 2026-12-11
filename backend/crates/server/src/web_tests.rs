//! Tests of the HTTP side. The cookie, origin and state helpers and the static routes are pure; the flow tests need
//! PostgreSQL (`just test-db`) and run against stand-ins for Slack and OpenTodo on loopback ports.

use crate::test_support::{Log, Seen, browser, count, fresh_store, header_values, requests, serve, stand_in};
use crate::web::{
    BASE,
    Health,
    PAGE_CSP,
    Public,
    SCRIPT,
    Web,
    clear_cookie,
    cookie,
    harden,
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
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use store::{PendingSlack, Store};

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
    Ok(())
}

/// The cookie strings carry the path, the age, `HttpOnly` and `SameSite=Lax`, and `Secure` only for https.
/// Mutations: `Secure` always or never, another path, `SameSite=None`, a clear without `Max-Age=0`.
#[test]
fn cookies_carry_their_attributes() -> erris::Result<()> {
    be::eq!(
        set_cookie("sss_state", "abc", 600, true),
        "sss_state=abc; Path=/api/slack-sync; Max-Age=600; HttpOnly; SameSite=Lax; Secure"
    )?;
    be::eq!(
        set_cookie("sss_pending", "id", 900, false),
        "sss_pending=id; Path=/api/slack-sync; Max-Age=900; HttpOnly; SameSite=Lax"
    )?;
    be::eq!(
        clear_cookie("sss_pending", true),
        "sss_pending=; Path=/api/slack-sync; Max-Age=0; HttpOnly; SameSite=Lax; Secure"
    )?;
    be::eq!(be::ok!(Public::parse("https://todo.example.com/"))?.secure, true)?;
    be::eq!(be::ok!(Public::parse("http://todo.example.com"))?.secure, false)?;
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

/// The page, its script and its style answer with their types and the security headers, the page with its CSP;
/// an unknown path is hardened too. Mutations: a header left out, the CSP dropped or loosened, `harden` not applied
/// to a route.
#[tokio::test]
async fn the_static_routes_are_hardened() -> erris::Result<()> {
    let base = serve(harden(pages())).await?;
    let client = browser()?;
    for (path, content_type, csp) in [
        ("connect", "text/html; charset=utf-8", Some(PAGE_CSP)),
        ("connect.js", "text/javascript; charset=utf-8", None),
        ("connect.css", "text/css; charset=utf-8", None),
    ] {
        let answer = client.get(format!("{base}{BASE}/{path}")).send().await?;
        be::eq!(answer.status(), reqwest::StatusCode::OK)?;
        let headers = answer.headers();
        be::eq!(header_values(headers, "content-type"), vec![content_type])?;
        assert_hardened(headers)?;
        be::eq!(header_values(headers, "content-security-policy"), csp.into_iter().collect::<Vec<_>>())?;
    }
    let missing = client.get(format!("{base}{BASE}/nothing")).send().await?;
    be::eq!(missing.status(), reqwest::StatusCode::NOT_FOUND)?;
    assert_hardened(missing.headers())?;
    be::contains!(PAGE_CSP, "default-src 'none'")?;
    be::contains!(PAGE_CSP, "frame-ancestors 'none'")?;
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

/// The stand-in for Slack: `oauth.v2.access` grants the code `full` both to-do scopes, the code `partial` only
/// reading, and refuses any other code.
fn slack_script(seen: &Seen) -> (StatusCode, Value) {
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
/// 500 for the flaky one.
fn opentodo_script(seen: &Seen) -> (StatusCode, Value) {
    if seen.path != "/api/v1/me" {
        return (StatusCode::NOT_FOUND, json!({ "error": { "code": "not_found", "message": "no route" } }));
    }
    let bearer = |token: &str| seen.authorization.as_deref() == Some(format!("Bearer {token}").as_str());
    if bearer(GOOD_TOKEN) {
        return (StatusCode::OK, json!({ "user": { "id": "O1", "email": "anna@example.com", "name": "Анна" } }));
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
    let (store, pool) = fresh_store().await?;
    let (slack_base, slack) = stand_in(slack_script).await?;
    let (opentodo_base, opentodo) = stand_in(opentodo_script).await?;
    let app = slack::App::new(&format!("{slack_base}/api"), AUTHORIZE, "CID", "client-secret", None)?;
    let web = Web::new(store.clone(), Arc::new(app), Public::parse(PUBLIC)?, opentodo_base);
    let health = Health { last_round: Arc::new(AtomicI64::new(0)), stale_after: 240 };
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
        vec![format!("sss_state={state}; Path=/api/slack-sync; Max-Age=600; HttpOnly; SameSite=Lax; Secure")]
    )?;

    let back = rig
        .get(&format!("{BASE}/slack/callback?code=full&state={state}"), Some(&format!("a=1; sss_state={state}")))
        .await?;
    be::eq!(back.status(), reqwest::StatusCode::FOUND)?;
    be::eq!(location(&back)?, format!("{BASE}/connect?slack=ok"))?;
    let pending_id = be::some!(cookie_value(&back, "sss_pending"))?;
    be::eq!(
        header_values(back.headers(), "set-cookie"),
        vec![
            format!("sss_pending={pending_id}; Path=/api/slack-sync; Max-Age=900; HttpOnly; SameSite=Lax; Secure"),
            "sss_state=; Path=/api/slack-sync; Max-Age=0; HttpOnly; SameSite=Lax; Secure".to_owned(),
        ]
    )?;
    let exchanges = requests(&rig.slack);
    be::eq!(exchanges.len(), 1)?;
    let exchange = be::some!(exchanges.first())?;
    be::eq!(exchange.param("code"), Some("full".to_owned()))?;
    be::eq!(exchange.param("redirect_uri"), Some(format!("{PUBLIC}{BASE}/slack/callback")))?;

    let cookies = format!("session=opentodo; sss_pending={pending_id}");
    let status: Value = rig.get(&format!("{BASE}/status"), Some(&cookies)).await?.json().await?;
    be::eq!(status, json!({ "slack": true }))?;
    let status: Value = rig.get(&format!("{BASE}/status"), Some("session=opentodo")).await?.json().await?;
    be::eq!(status, json!({ "slack": false }))?;

    let body = json!({ "token": GOOD_TOKEN }).to_string();
    let finished = rig.finish(Some(PUBLIC), "application/json", Some(&cookies), &body).await?;
    be::eq!(finished.status(), reqwest::StatusCode::OK)?;
    assert_hardened(finished.headers())?;
    be::eq!(
        header_values(finished.headers(), "set-cookie"),
        vec!["sss_pending=; Path=/api/slack-sync; Max-Age=0; HttpOnly; SameSite=Lax; Secure"]
    )?;
    let answer: Value = finished.json().await?;
    be::eq!(answer, json!({ "ok": true, "name": "Анна" }))?;
    let asked = requests(&rig.opentodo);
    be::eq!(
        asked.iter().map(|seen| seen.authorization.clone()).collect::<Vec<_>>(),
        vec![Some(format!("Bearer {GOOD_TOKEN}"))]
    )?;

    let connections = rig.store.active_connections().await?;
    be::eq!(connections.len(), 1)?;
    let connection = be::some!(connections.first())?;
    be::eq!(connection.slack_user_id, "U1")?;
    be::eq!(connection.slack_team_id, "T1")?;
    be::eq!(connection.slack_token, SLACK_USER_TOKEN)?;
    be::eq!(connection.opentodo_user_id, "O1")?;
    be::eq!(connection.opentodo_token, GOOD_TOKEN)?;
    be::eq!(rig.pending_rows().await?, 0)?;
    Ok(())
}

/// A callback whose state is not the cookie's is refused before Slack is asked or anything is kept; a denial and a
/// grant without both to-do scopes, or a code Slack refuses, go back to the page with their outcome and keep
/// nothing. Mutations: the state check after the exchange or skipped without a cookie, the scope check dropped or
/// asking only one scope, a denial handled as a code.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_callback_keeps_nothing_unless_state_and_scopes_hold() -> erris::Result<()> {
    let rig = rig().await?;
    for (query, cookies) in [
        ("code=full&state=bbbb", Some("sss_state=aaaa")),
        ("code=full&state=aaaa", None),
        ("code=full&state=aaaa", Some("xsss_state=aaaa")),
        ("code=full", Some("sss_state=aaaa")),
    ] {
        let answer = rig.get(&format!("{BASE}/slack/callback?{query}"), cookies).await?;
        be::eq!(answer.status(), reqwest::StatusCode::BAD_REQUEST)?;
        be::empty!(header_values(answer.headers(), "set-cookie"))?;
        assert_hardened(answer.headers())?;
    }
    be::empty!(requests(&rig.slack))?;

    let denied =
        rig.get(&format!("{BASE}/slack/callback?error=access_denied&state=aaaa"), Some("sss_state=aaaa")).await?;
    be::eq!(denied.status(), reqwest::StatusCode::FOUND)?;
    be::eq!(location(&denied)?, format!("{BASE}/connect?slack=denied"))?;
    be::empty!(requests(&rig.slack))?;

    let partial = rig.get(&format!("{BASE}/slack/callback?code=partial&state=aaaa"), Some("sss_state=aaaa")).await?;
    be::eq!(partial.status(), reqwest::StatusCode::FOUND)?;
    be::eq!(location(&partial)?, format!("{BASE}/connect?slack=scopes"))?;
    be::none!(cookie_value(&partial, "sss_pending"))?;

    let refused = rig.get(&format!("{BASE}/slack/callback?code=stale&state=aaaa"), Some("sss_state=aaaa")).await?;
    be::eq!(refused.status(), reqwest::StatusCode::FOUND)?;
    be::eq!(location(&refused)?, format!("{BASE}/connect?slack=failed"))?;
    be::none!(cookie_value(&refused, "sss_pending"))?;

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
    let cookies = format!("sss_pending={id}");
    let good = json!({ "token": GOOD_TOKEN }).to_string();
    let json_type = "application/json";
    let refusals = [
        (Some("https://todo.example.com.evil.io"), json_type, Some(cookies.clone()), good.clone(), 403, "bad_origin"),
        (Some("http://todo.example.com"), json_type, Some(cookies.clone()), good.clone(), 403, "bad_origin"),
        (None, json_type, Some(cookies.clone()), good.clone(), 403, "bad_origin"),
        (Some(PUBLIC), "text/plain", Some(cookies.clone()), good.clone(), 415, "not_json"),
        (Some(PUBLIC), json_type, Some(cookies.clone()), "{\"tok\":1}".to_owned(), 400, "bad_body"),
        (Some(PUBLIC), json_type, None, good.clone(), 409, "no_slack"),
        (Some(PUBLIC), json_type, Some(format!("xsss_pending={id}")), good.clone(), 409, "no_slack"),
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

    let cleared = vec!["sss_pending=; Path=/api/slack-sync; Max-Age=0; HttpOnly; SameSite=Lax; Secure".to_owned()];
    let unknown = format!("sss_pending={}", "0".repeat(64));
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
