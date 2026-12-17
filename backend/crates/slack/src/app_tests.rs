//! Tests of [`crate::App`] and [`crate::dead_token`] against a loopback stand-in for Slack's Web API that records each
//! request and answers as the test scripts it.

use crate::app::percent_encode;
use crate::{App, Client, OAuthGrant, Reply, ReplyButton, dead_token};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use erris::be;
use erris::prelude::*;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const CLIENT_ID: &str = "123.456";
const CLIENT_SECRET: &str = "s3cr+t&secret-test-value";
const BOT_TOKEN: &str = "xoxb-1-secret-bot-token";
const USER_TOKEN: &str = "xoxp-1-secret-user-token";
const USER_TOKEN_OF_CLIENT: &str = "xoxp-2-secret-test-token";
const AUTHORIZE: &str = "https://slack.example/oauth/v2/authorize/";
const REDIRECT: &str = "https://sync.example/slack/callback?from=a b&x=/y";

/// One request the stand-in received.
#[derive(Debug, Clone)]
struct Seen {
    method: Method,
    /// Path and query.
    uri: String,
    authorization: Option<String>,
    content_type: Option<String>,
    raw: String,
    /// The body read as JSON, `Null` when it is not.
    body: Value,
}

impl Seen {
    fn path(&self) -> &str {
        self.uri.split('?').next().unwrap_or_default()
    }

    /// The query string decoded as a browser's form would be, `+` as a space.
    fn query(&self) -> erris::Result<Vec<(String, String)>> {
        let uri: Uri = self.uri.parse()?;
        Ok(Query::<Vec<(String, String)>>::try_from_uri(&uri)?.0)
    }

    /// The body decoded as `application/x-www-form-urlencoded`.
    fn form(&self) -> erris::Result<Vec<(String, String)>> {
        let uri: Uri = format!("/?{}", self.raw).parse()?;
        Ok(Query::<Vec<(String, String)>>::try_from_uri(&uri)?.0)
    }

    fn form_value(&self, name: &str) -> Option<String> {
        let pairs = self.form().ok()?;
        pairs.into_iter().find(|(key, _)| key == name).map(|(_, value)| value)
    }
}

/// What the stand-in answers to one request.
struct Answer {
    status: StatusCode,
    retry_after: Option<&'static str>,
    body: Value,
}

fn ok(body: Value) -> Answer {
    Answer { status: StatusCode::OK, retry_after: None, body }
}

fn refused(code: &str) -> Answer {
    ok(json!({ "ok": false, "error": code }))
}

type Script = Arc<dyn Fn(&Seen) -> Answer + Send + Sync>;
type Log = Arc<Mutex<Vec<Seen>>>;

#[derive(Clone)]
struct Stand {
    script: Script,
    log: Log,
}

async fn handle(State(stand): State<Stand>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok()).map(str::to_owned);
    let raw = String::from_utf8_lossy(&body).into_owned();
    let seen = Seen {
        method,
        uri: uri.to_string(),
        authorization: header("authorization"),
        content_type: header("content-type"),
        body: serde_json::from_str(&raw).unwrap_or(Value::Null),
        raw,
    };
    let answer = (stand.script)(&seen);
    stand.log.lock().unwrap_or_else(PoisonError::into_inner).push(seen);
    let mut response = (answer.status, answer.body.to_string()).into_response();
    if let Some(wait) = answer.retry_after {
        response.headers_mut().insert("retry-after", HeaderValue::from_static(wait));
    }
    response
}

/// Serves `script` on a loopback port: the API base to hand a client (with a trailing slash, which the client must
/// tolerate) and the log of what the stand-in will have seen.
async fn stand_in(script: impl Fn(&Seen) -> Answer + Send + Sync + 'static) -> erris::Result<(String, Log)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/api/", listener.local_addr()?);
    let log: Log = Arc::default();
    let stand = Stand { script: Arc::new(script), log: Arc::clone(&log) };
    let app = Router::new().fallback(handle).with_state(stand);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((base, log))
}

fn requests(log: &Log) -> Vec<Seen> {
    log.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn new_app(base: &str, bot_token: Option<&str>) -> erris::Result<App> {
    App::new(base, AUTHORIZE, CLIENT_ID, CLIENT_SECRET, bot_token)
}

/// Fails when any form of `failed` (its text, its debug chain, its full debug) holds one of `secrets`.
fn keeps_out(failed: &erris::Report, secrets: &[&str]) -> erris::Result<()> {
    for text in [failed.to_string(), format!("{failed:?}"), format!("{failed:#?}")] {
        for secret in secrets {
            be::sure!(!text.contains(secret), "an error carries {secret:?}: {text}")?;
        }
    }
    Ok(())
}

/// The unreserved characters pass, every other byte of the UTF-8 goes as upper-case `%XX`, and every ASCII character
/// comes back whole through a form decoder. Mutations: `+` or a space left bare (a form reads `+` as a space), `/`,
/// `&`, `=`, `%` left bare, lower-case hex, a character encoded per char instead of per UTF-8 byte, an unreserved
/// character encoded.
#[tokio::test]
async fn percent_encoding_keeps_only_the_unreserved_characters() -> erris::Result<()> {
    be::eq!(percent_encode("AZaz09-._~"), "AZaz09-._~")?;
    be::eq!(percent_encode("a+b c&d=e/f%g?h#i:j,k@l"), "a%2Bb%20c%26d%3De%2Ff%25g%3Fh%23i%3Aj%2Ck%40l")?;
    be::eq!(percent_encode("é€\u{1F600}"), "%C3%A9%E2%82%AC%F0%9F%98%80")?;
    be::eq!(percent_encode("\n\u{7f}"), "%0A%7F")?;
    let ascii: String = (0u8..=127).map(char::from).collect();
    let uri: Uri = format!("/?v={}", percent_encode(&ascii)).parse()?;
    let decoded = Query::<Vec<(String, String)>>::try_from_uri(&uri)?.0;
    be::eq!(decoded, vec![("v".to_owned(), ascii)])?;
    Ok(())
}

/// The browser's address is the authorization page (its trailing slash dropped) with the client id, the user scopes
/// and every value percent-encoded, and no bot `scope`. Mutations: a value left raw (`&` in `state` splits it, a
/// space breaks the address), the trailing slash kept, a bot `scope` parameter added, the user scopes changed.
#[tokio::test]
async fn the_authorize_url_encodes_every_value() -> erris::Result<()> {
    let app = new_app("https://slack.example/api", None)?;
    let url = app.authorize_url(REDIRECT, "é ü&/ z");
    let want = "https://slack.example/oauth/v2/authorize?client_id=123.456\
        &user_scope=todos%3Aread%2Ctodos%3Awrite%2Cusers%3Aread%2Cstars%3Aread\
        %2Cchannels%3Ahistory%2Cgroups%3Ahistory%2Cim%3Ahistory%2Cmpim%3Ahistory\
        %2Cchannels%3Aread%2Cgroups%3Aread%2Cim%3Aread%2Cmpim%3Aread\
        &redirect_uri=https%3A%2F%2Fsync.example%2Fslack%2Fcallback%3Ffrom%3Da%20b%26x%3D%2Fy\
        &state=%C3%A9%20%C3%BC%26%2F%20z";
    be::eq!(url.as_str(), want)?;
    be::sure!(!url.contains("?scope=") && !url.contains("&scope="), "the address asks for bot scopes: {url}")?;
    Ok(())
}

/// The exchange sends exactly the four form fields, encoded, and nothing in a header; a grant maps the ids, the user
/// token and the scope list, passing the bot fields by; an answer without a user token says no user scopes were
/// granted; `ok: false` names the method and the code; no error and no `Debug` carries the secret, the code or a
/// token. Mutations: the secret in a header or the query, a field missing, renamed or left unencoded, `+` sent bare,
/// the bot `access_token` taken for the user's, the scopes not split, a missing user token read as a grant, the
/// `ok: false` code dropped, `Debug` of the grant or the app printing a secret.
#[tokio::test]
async fn the_exchange_trades_the_code_for_the_user_token() -> erris::Result<()> {
    let (base, log) = stand_in(|seen| {
        match seen.form_value("code").as_deref() {
            Some("c+de/1 &=x") => {
                ok(json!({
                    "ok": true,
                    "app_id": "A1",
                    "access_token": "xoxb-bot-from-install",
                    "bot_user_id": "UBOT",
                    "authed_user": {
                        "id": "U1", "scope": "todos:read,todos:write,users:read",
                        "access_token": USER_TOKEN, "token_type": "user"
                    },
                    "team": { "id": "T1", "name": "Acme" }
                }))
            }
            Some("no-scopes") => {
                ok(json!({
                    "ok": true, "access_token": "xoxb-bot-from-install",
                    "authed_user": { "id": "U1" }, "team": { "id": "T1" }
                }))
            }
            _ => refused("invalid_code"),
        }
    })
    .await?;
    let app = new_app(&base, Some(BOT_TOKEN))?;
    let grant = app.exchange("c+de/1 &=x", REDIRECT).await?;
    let want = OAuthGrant {
        user_id: "U1".into(),
        team_id: "T1".into(),
        user_token: USER_TOKEN.into(),
        scopes: vec!["todos:read".into(), "todos:write".into(), "users:read".into()],
    };
    be::eq!(grant, want)?;
    let printed = format!("{grant:?}{grant:#?}");
    be::sure!(!printed.contains(USER_TOKEN), "the grant's Debug carries the token: {printed}")?;

    let no_scopes = be::err!(app.exchange("no-scopes", REDIRECT).await)?;
    be::contains!(no_scopes.to_string(), "granted no user scopes")?;
    let invalid = be::err!(app.exchange("expired-code", REDIRECT).await)?;
    be::contains!(invalid.to_string(), "oauth.v2.access answered invalid_code")?;
    for failed in [&no_scopes, &invalid] {
        keeps_out(failed, &[CLIENT_SECRET, "no-scopes", "expired-code", USER_TOKEN, BOT_TOKEN])?;
    }
    let printed = format!("{app:?}{app:#?}");
    for secret in [CLIENT_SECRET, BOT_TOKEN] {
        be::sure!(!printed.contains(secret), "the app's Debug carries {secret:?}: {printed}")?;
    }

    let seen = requests(&log);
    be::len!(seen, 3)?;
    let first = be::some!(seen.first())?;
    be::eq!(first.method.clone(), Method::POST)?;
    be::eq!(first.uri.as_str(), "/api/oauth.v2.access")?;
    be::eq!(first.content_type.as_deref(), Some("application/x-www-form-urlencoded"))?;
    be::eq!(
        first.raw.as_str(),
        "client_id=123.456&client_secret=s3cr%2Bt%26secret-test-value&code=c%2Bde%2F1%20%26%3Dx\
         &redirect_uri=https%3A%2F%2Fsync.example%2Fslack%2Fcallback%3Ffrom%3Da%20b%26x%3D%2Fy"
    )?;
    let pairs = first.form()?;
    let want: Vec<(String, String)> = [
        ("client_id", CLIENT_ID),
        ("client_secret", CLIENT_SECRET),
        ("code", "c+de/1 &=x"),
        ("redirect_uri", REDIRECT),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect();
    be::eq!(pairs, want)?;
    for request in &seen {
        be::eq!(request.authorization.clone(), None)?;
        be::sure!(!request.uri.contains("secret"), "the secret travelled in the address: {}", request.uri)?;
    }
    Ok(())
}

/// The lookup goes as the bot with the email in the query, `+` as `%2B` so it arrives whole; nobody by that email is
/// `None`; any other refusal is an error; without a bot token nothing is sent. Mutations: the email unencoded (Slack
/// reads `a b@x.io`), the user token or no token sent, `users_not_found` an error, `missing_scope` read as `None`,
/// the request made without a bot token.
#[tokio::test]
async fn a_user_is_found_by_email_as_the_bot() -> erris::Result<()> {
    let (base, log) = stand_in(|seen| {
        let email = seen.query().ok().and_then(|pairs| pairs.into_iter().find(|(key, _)| key == "email"));
        match email.map(|(_, value)| value).as_deref() {
            Some("a+b@x.io") => ok(json!({ "ok": true, "user": { "id": "U1", "name": "ann" } })),
            Some("nobody@x.io") => refused("users_not_found"),
            _ => refused("missing_scope"),
        }
    })
    .await?;
    let app = new_app(&base, Some(BOT_TOKEN))?;
    be::eq!(app.user_by_email("a+b@x.io").await?, Some("U1".to_owned()))?;
    be::eq!(app.user_by_email("nobody@x.io").await?, None)?;
    let failed = be::err!(app.user_by_email("scope@x.io").await)?;
    be::contains!(failed.to_string(), "users.lookupByEmail answered missing_scope")?;
    keeps_out(&failed, &[BOT_TOKEN, CLIENT_SECRET])?;

    let seen = requests(&log);
    be::len!(seen, 3)?;
    let first = be::some!(seen.first())?;
    be::eq!(first.uri.as_str(), "/api/users.lookupByEmail?email=a%2Bb%40x.io")?;
    for request in &seen {
        be::eq!(request.method.clone(), Method::GET)?;
        be::eq!(request.path(), "/api/users.lookupByEmail")?;
        be::eq!(request.authorization.clone(), Some(format!("Bearer {BOT_TOKEN}")))?;
    }

    let (base, log) = stand_in(|_| ok(json!({ "ok": true, "user": { "id": "U1" } }))).await?;
    let without_bot = be::err!(new_app(&base, None)?.user_by_email("a+b@x.io").await)?;
    be::contains!(without_bot.to_string(), "users.lookupByEmail")?;
    be::len!(requests(&log), 0)?;
    Ok(())
}

/// The invitation goes as the bot to the person's id, as JSON with the text, one section and one button opening
/// the url; Slack's refusal names the method and the code; without a bot token nothing is sent. Mutations: the text
/// left out of the notification fallback or the section, a second button or none, the url on the wrong key, the
/// channel not the person's id, `reqwest`'s bare `application/json`, `ok: false` read as sent, the request made
/// without a bot token.
#[tokio::test]
async fn an_invitation_is_one_message_with_one_button() -> erris::Result<()> {
    let (base, log) = stand_in(|seen| {
        match seen.body.get("channel").and_then(Value::as_str) {
            Some("U1") => ok(json!({ "ok": true, "channel": "D1", "ts": "1700000000.000100" })),
            _ => refused("channel_not_found"),
        }
    })
    .await?;
    let app = new_app(&base, Some(BOT_TOKEN))?;
    let text = "Connect your *Slack To-dos* & OpenTodo";
    let url = "https://sync.example/connect?invite=abc&x=1";
    app.send_invite("U1", text, "Connect", url).await?;
    let failed = be::err!(app.send_invite("U404", text, "Connect", url).await)?;
    be::contains!(failed.to_string(), "chat.postMessage answered channel_not_found")?;
    keeps_out(&failed, &[BOT_TOKEN, CLIENT_SECRET])?;

    let seen = requests(&log);
    be::len!(seen, 2)?;
    let first = be::some!(seen.first())?;
    be::eq!(first.method.clone(), Method::POST)?;
    be::eq!(first.uri.as_str(), "/api/chat.postMessage")?;
    be::eq!(first.authorization.clone(), Some(format!("Bearer {BOT_TOKEN}")))?;
    be::eq!(first.content_type.as_deref(), Some("application/json; charset=utf-8"))?;
    let want = json!({
        "channel": "U1",
        "text": text,
        "blocks": [
            { "type": "section", "text": { "type": "mrkdwn", "text": text } },
            {
                "type": "actions",
                "elements": [
                    { "type": "button", "text": { "type": "plain_text", "text": "Connect" }, "url": url }
                ]
            }
        ]
    });
    be::eq!(first.body.clone(), want)?;

    let (base, log) = stand_in(|_| ok(json!({ "ok": true }))).await?;
    let without_bot = be::err!(new_app(&base, None)?.send_invite("U1", text, "Connect", url).await)?;
    be::contains!(without_bot.to_string(), "chat.postMessage")?;
    be::len!(requests(&log), 0)?;
    Ok(())
}

/// Each of Slack's five dead-token codes, refused to a person's listing and to the bot's lookup, reads as a dead
/// token, also under context a caller added; a rate limit, a missing scope, an outage and a lost connection do not.
/// A 429 names its `Retry-After` and a 500 its method and status, neither retried. Mutations: a code missing from
/// the list, only the outermost message read, any `answered` read as dead, a 429 or a 500 read as dead, a retry.
#[tokio::test]
async fn a_dead_token_is_told_from_a_passing_failure() -> erris::Result<()> {
    for code in ["invalid_auth", "token_revoked", "token_expired", "account_inactive", "not_authed"] {
        let (base, _) = stand_in(move |_| refused(code)).await?;
        let listing = be::err!(Client::new(&base, USER_TOKEN_OF_CLIENT)?.list_all(Duration::ZERO).await)?;
        be::sure!(dead_token(&listing), "a listing refused with {code} is no dead token: {listing}")?;
        let wrapped = be::err!(
            Client::new(&base, USER_TOKEN_OF_CLIENT)?.list_all(Duration::ZERO).await.wrap_report("syncing Ann")
        )?;
        be::sure!(dead_token(&wrapped), "context hid {code}: {wrapped:?}")?;
        let lookup = be::err!(new_app(&base, Some(BOT_TOKEN))?.user_by_email("a@x.io").await)?;
        be::sure!(dead_token(&lookup), "a lookup refused with {code} is no dead token: {lookup}")?;
    }

    let (base, log) = stand_in(|seen| {
        match seen.path() {
            "/api/users.lookupByEmail" => {
                Answer { status: StatusCode::TOO_MANY_REQUESTS, retry_after: Some("30"), body: json!({}) }
            }
            "/api/chat.postMessage" => {
                Answer { status: StatusCode::INTERNAL_SERVER_ERROR, retry_after: None, body: json!({}) }
            }
            _ => refused("missing_scope"),
        }
    })
    .await?;
    let app = new_app(&base, Some(BOT_TOKEN))?;
    let limited = be::err!(app.user_by_email("a@x.io").await)?;
    be::contains!(limited.to_string(), "users.lookupByEmail")?;
    be::contains!(limited.to_string(), "Retry-After: 30")?;
    let outage = be::err!(app.send_invite("U1", "hi", "Connect", "https://x.example").await)?;
    be::contains!(outage.to_string(), "chat.postMessage")?;
    be::contains!(outage.to_string(), "500")?;
    let scope = be::err!(Client::new(&base, USER_TOKEN_OF_CLIENT)?.list_all(Duration::ZERO).await)?;
    be::contains!(scope.to_string(), "missing_scope")?;
    be::len!(requests(&log), 3, "a failure was retried")?;

    let (_held, address) = refusing_port()?;
    let unreachable_base = format!("http://{address}/api");
    let unreachable = be::err!(new_app(&unreachable_base, None)?.exchange("code", REDIRECT).await)?;

    for failed in [&limited, &outage, &scope, &unreachable] {
        be::sure!(!dead_token(failed), "a passing failure read as a dead token: {failed:?}")?;
        keeps_out(failed, &[BOT_TOKEN, CLIENT_SECRET, USER_TOKEN_OF_CLIENT])?;
    }
    Ok(())
}

/// Slack's `ok: false` to the bot's calls reads as a refusal with its code, also under context a caller added; a 500,
/// a 429 and a refused connection are failures that may pass. Mutations: `refused` matching any error, the code lost,
/// a 429 or a 500 read as a refusal, context hiding the code, the typed answer no longer read by `dead_token`.
#[tokio::test]
async fn a_refusal_is_told_from_a_failure_that_may_pass() -> erris::Result<()> {
    let (base, _) = stand_in(|seen| {
        match (seen.path(), seen.body.get("channel").and_then(Value::as_str)) {
            ("/api/chat.postMessage", Some("U404")) => refused("channel_not_found"),
            ("/api/chat.postMessage", Some("U500")) => {
                Answer { status: StatusCode::INTERNAL_SERVER_ERROR, retry_after: None, body: json!({}) }
            }
            ("/api/chat.postMessage", _) => {
                Answer { status: StatusCode::TOO_MANY_REQUESTS, retry_after: Some("30"), body: json!({}) }
            }
            ("/api/users.lookupByEmail", _) => refused("token_revoked"),
            _ => refused("unknown_method"),
        }
    })
    .await?;
    let app = new_app(&base, Some(BOT_TOKEN))?;
    let channel = be::err!(app.send_invite("U404", "hi", "Connect", "https://x.example").await)?;
    be::eq!(crate::refused(&channel), Some("channel_not_found".to_owned()))?;
    be::contains!(channel.to_string(), "chat.postMessage answered channel_not_found")?;
    let wrapped =
        be::err!(app.send_invite("U404", "hi", "Connect", "https://x.example").await.wrap_report("inviting Ann"))?;
    be::eq!(crate::refused(&wrapped), Some("channel_not_found".to_owned()))?;
    let revoked = be::err!(app.user_by_email("a@x.io").await)?;
    be::eq!(crate::refused(&revoked), Some("token_revoked".to_owned()))?;
    be::sure!(dead_token(&revoked), "a typed refusal with token_revoked is no dead token: {revoked:?}")?;

    let outage = be::err!(app.send_invite("U500", "hi", "Connect", "https://x.example").await)?;
    let limited = be::err!(app.send_invite("U429", "hi", "Connect", "https://x.example").await)?;
    let (_held, address) = refusing_port()?;
    let unreachable_base = format!("http://{address}/api");
    let unreachable = be::err!(new_app(&unreachable_base, Some(BOT_TOKEN))?.user_by_email("a@x.io").await)?;
    for failed in [&outage, &limited, &unreachable] {
        be::none!(crate::refused(failed), "{failed:?} read as Slack's refusal")?;
    }
    Ok(())
}

fn reply_with_buttons() -> Reply {
    Reply {
        text: "Task *Ship it* created & due today".into(),
        buttons: vec![
            ReplyButton { text: "Done".into(), action_id: "complete".into(), value: "task-7".into(), url: None },
            ReplyButton {
                text: "Open".into(),
                action_id: "open".into(),
                value: "ignored".into(),
                url: Some("https://todo.example/t/7?x=1&y=2".into()),
            },
        ],
        replace_original: false,
    }
}

fn reply_blocks_with_buttons() -> Value {
    json!([
        { "type": "section", "text": { "type": "mrkdwn", "text": "Task *Ship it* created & due today" } },
        {
            "type": "actions",
            "elements": [
                {
                    "type": "button", "text": { "type": "plain_text", "text": "Done" }, "action_id": "complete",
                    "value": "task-7"
                },
                {
                    "type": "button", "text": { "type": "plain_text", "text": "Open" }, "action_id": "open",
                    "url": "https://todo.example/t/7?x=1&y=2"
                }
            ]
        }
    ])
}

/// A reply goes to the `response_url` as an ephemeral message with exactly the text, a section and, only with
/// buttons, one actions block (a link button with its `url` and no `value`), `replace_original` as asked, and no
/// token; an address off `hooks.slack.com` and off the API's own origin is refused without a request, as is `http`
/// to Slack's host; Slack's `ok: false` and a 500 are errors; a bare `ok` answer is a success; no error names the
/// address. Mutations: `response_type` missing or `in_channel`, an empty actions block without buttons, a link button
/// sending its `value`, `replace_original` fixed, the bot token sent along, the host check dropped or matched by
/// prefix, suffix or substring, `http` let through to Slack's host, a port or another host on the API's address let
/// through, `ok: false` read as sent, the address in an error.
#[tokio::test]
async fn a_reply_goes_only_to_slacks_response_url() -> erris::Result<()> {
    let (base, log) = stand_in(|seen| {
        match seen.path() {
            "/api/hooks/T1/plain-secret-hook" => ok(json!("ok")),
            "/api/hooks/T1/expired-secret-hook" => refused("expired_url"),
            "/api/hooks/T1/broken-secret-hook" => {
                Answer { status: StatusCode::INTERNAL_SERVER_ERROR, retry_after: None, body: json!({}) }
            }
            _ => ok(json!({ "ok": true })),
        }
    })
    .await?;
    let app = new_app(&base, Some(BOT_TOKEN))?;
    let hook = format!("{base}hooks/T1/good-secret-hook");
    app.respond(&hook, &reply_with_buttons()).await?;
    let plain = Reply { text: "Saved.".into(), buttons: Vec::new(), replace_original: true };
    app.respond(&format!("{base}hooks/T1/plain-secret-hook"), &plain).await?;

    let expired = be::err!(app.respond(&format!("{base}hooks/T1/expired-secret-hook"), &plain).await)?;
    be::eq!(crate::refused(&expired), Some("expired_url".to_owned()))?;
    let broken = be::err!(app.respond(&format!("{base}hooks/T1/broken-secret-hook"), &plain).await)?;
    be::contains!(broken.to_string(), "500")?;

    let seen = requests(&log);
    be::len!(seen, 4)?;
    let first = be::some!(seen.first())?;
    be::eq!(first.method.clone(), Method::POST)?;
    be::eq!(first.uri.as_str(), "/api/hooks/T1/good-secret-hook")?;
    be::eq!(first.content_type.as_deref(), Some("application/json; charset=utf-8"))?;
    let want = json!({
        "response_type": "ephemeral",
        "replace_original": false,
        "text": "Task *Ship it* created & due today",
        "blocks": reply_blocks_with_buttons()
    });
    be::eq!(first.body.clone(), want)?;
    let second = be::some!(seen.get(1))?;
    let want = json!({
        "response_type": "ephemeral",
        "replace_original": true,
        "text": "Saved.",
        "blocks": [{ "type": "section", "text": { "type": "mrkdwn", "text": "Saved." } }]
    });
    be::eq!(second.body.clone(), want)?;
    for request in &seen {
        be::eq!(request.authorization.clone(), None)?;
    }

    let same_server_by_name = format!("{}hooks/T1/name-secret-hook", base.replace("127.0.0.1", "localhost"));
    let elsewhere = [
        "https://evil.example/hooks/elsewhere-secret-hook",
        "http://hooks.slack.com/actions/T1/http-secret-hook",
        "https://hooks.slack.com.evil.example/actions/suffix-secret-hook",
        "https://evil.example/?next=https://hooks.slack.com/actions/query-secret-hook",
        "https://hooks.slack.com@evil.example/actions/userinfo-secret-hook",
        "https://hooks.slack.com:8443/actions/port-secret-hook",
        "not an address secret-hook",
        same_server_by_name.as_str(),
    ];
    let mut failures = vec![expired, broken];
    for address in elsewhere {
        let refused = be::err!(app.respond(address, &plain).await, "a reply went to {address}")?;
        failures.push(refused);
    }
    be::len!(requests(&log), 4, "a reply was sent to an address off Slack's host")?;
    for failed in &failures {
        keeps_out(failed, &["secret-hook", "evil", BOT_TOKEN])?;
    }
    Ok(())
}

/// A direct message goes as the bot to the person's id with the reply's text and blocks and no `response_type`;
/// without a bot token nothing is sent. Mutations: `response_type` or `replace_original` sent along, the blocks
/// differing from a reply's, the channel not the person's id, the request made without a bot token.
#[tokio::test]
async fn a_direct_message_carries_the_replys_blocks() -> erris::Result<()> {
    let (base, log) = stand_in(|_| ok(json!({ "ok": true, "channel": "D1", "ts": "1700000000.000100" }))).await?;
    let app = new_app(&base, Some(BOT_TOKEN))?;
    app.dm("U1", &reply_with_buttons()).await?;
    let seen = requests(&log);
    be::len!(seen, 1)?;
    let first = be::some!(seen.first())?;
    be::eq!(first.uri.as_str(), "/api/chat.postMessage")?;
    be::eq!(first.authorization.clone(), Some(format!("Bearer {BOT_TOKEN}")))?;
    let want = json!({
        "channel": "U1",
        "text": "Task *Ship it* created & due today",
        "blocks": reply_blocks_with_buttons()
    });
    be::eq!(first.body.clone(), want)?;

    let (base, log) = stand_in(|_| ok(json!({ "ok": true }))).await?;
    let without_bot = be::err!(new_app(&base, None)?.dm("U1", &reply_with_buttons()).await)?;
    be::contains!(without_bot.to_string(), "chat.postMessage")?;
    be::len!(requests(&log), 0)?;
    Ok(())
}

/// The Home tab goes as the bot to `views.publish` and a window to `views.open`, each a JSON POST of exactly the
/// person's id or the trigger and the view; Slack's refusal (`expired_trigger_id` for a late trigger) is an error
/// naming the method and the code; without a bot token nothing is sent. Mutations: the wrong method, the user id or
/// trigger under the wrong key, the view altered or wrapped, a form body or bare `application/json`, no token or the
/// user token, `ok: false` read as shown, the code dropped, the request made without a bot token.
#[tokio::test]
async fn the_home_tab_and_a_window_are_shown_as_the_bot() -> erris::Result<()> {
    let (base, log) = stand_in(|seen| {
        match seen.body.get("trigger_id").and_then(Value::as_str) {
            Some("late-trigger") => refused("expired_trigger_id"),
            _ => ok(json!({ "ok": true, "view": { "id": "V1" } })),
        }
    })
    .await?;
    let app = new_app(&base, Some(BOT_TOKEN))?;
    let home = json!({ "type": "home", "blocks": [{ "type": "section", "text": { "type": "mrkdwn", "text": "Hi" } }] });
    let modal = json!({
        "type": "modal", "callback_id": "settings", "title": { "type": "plain_text", "text": "Settings" },
        "blocks": [{ "type": "input", "block_id": "token", "element": { "type": "plain_text_input" } }]
    });
    app.publish_home("U1", &home).await?;
    app.open_modal("1.2.trigger", &modal).await?;
    let late = be::err!(app.open_modal("late-trigger", &modal).await)?;
    be::contains!(late.to_string(), "views.open answered expired_trigger_id")?;
    be::eq!(crate::refused(&late), Some("expired_trigger_id".to_owned()))?;
    keeps_out(&late, &[BOT_TOKEN, CLIENT_SECRET])?;

    let seen = requests(&log);
    be::len!(seen, 3)?;
    let wants = [
        ("/api/views.publish", json!({ "user_id": "U1", "view": home })),
        ("/api/views.open", json!({ "trigger_id": "1.2.trigger", "view": modal })),
    ];
    for (request, (path, body)) in seen.iter().zip(wants) {
        be::eq!(request.method.clone(), Method::POST)?;
        be::eq!(request.uri.as_str(), path)?;
        be::eq!(request.authorization.clone(), Some(format!("Bearer {BOT_TOKEN}")))?;
        be::eq!(request.content_type.as_deref(), Some("application/json; charset=utf-8"))?;
        be::eq!(request.body.clone(), body)?;
    }

    let (base, log) = stand_in(|_| ok(json!({ "ok": true }))).await?;
    let app = new_app(&base, None)?;
    let without_bot = be::err!(app.publish_home("U1", &home).await)?;
    be::contains!(without_bot.to_string(), "views.publish")?;
    let without_bot = be::err!(app.open_modal("1.2.trigger", &modal).await)?;
    be::contains!(without_bot.to_string(), "views.open")?;
    be::len!(requests(&log), 0)?;
    Ok(())
}

/// A lookup that cannot reach Slack fails without the request's address, which holds the email. Mutation: the
/// reqwest error wrapped with its URL.
#[tokio::test]
async fn a_failed_lookup_does_not_name_the_email() -> erris::Result<()> {
    let (_held, address) = refusing_port()?;
    let unreachable_base = format!("http://{address}/api");
    let failed = be::err!(new_app(&unreachable_base, Some(BOT_TOKEN))?.user_by_email("private.person@x.io").await)?;
    be::contains!(failed.to_string(), "users.lookupByEmail")?;
    keeps_out(&failed, &["private.person", "x.io", BOT_TOKEN])?;
    Ok(())
}

/// An address that refuses every connection for as long as the socket lives: bound, so no other test can be handed
/// its port, and never listening, so a connection is refused at once. A port bound and dropped instead can be handed
/// to another test's stand-in in between, which then answers the request meant to fail.
pub(crate) fn refusing_port() -> erris::Result<(tokio::net::TcpSocket, std::net::SocketAddr)> {
    let socket = tokio::net::TcpSocket::new_v4()?;
    socket.bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))?;
    let address = socket.local_addr()?;
    Ok((socket, address))
}
