//! The Slack app's own calls, apart from any person's to-dos: the OAuth exchange that hands over a person's user
//! token, the bot's lookup by email and its messages, and the private replies to what a person did.

use crate::Reply;
use crate::client::{CALL_TIMEOUT, JSON_UTF8, RateLimited, read_answer};
use erris::prelude::*;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use serde::Deserialize;
use std::result::Result as StdResult;

/// The user scopes the app asks a person for: their to-dos, names of the people a to-do mentions, the messages they
/// save, and who wrote a message and what its conversation is called, in every kind of conversation.
const USER_SCOPES: &str = "todos:read,todos:write,users:read,stars:read,channels:history,groups:history,im:history,\
    mpim:history,channels:read,groups:read,im:read,mpim:read";
/// The body type of the methods that take no JSON.
pub(crate) const FORM: &str = "application/x-www-form-urlencoded";
/// The one host a `response_url` from Slack lives on.
const HOOKS_HOST: &str = "hooks.slack.com";

/// What Slack hands over when a person allows the app. `Debug` leaves the token out.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthGrant {
    pub user_id: String,
    pub team_id: String,
    pub user_token: String,
    pub scopes: Vec<String>,
}

impl std::fmt::Debug for OAuthGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthGrant")
            .field("user_id", &self.user_id)
            .field("team_id", &self.team_id)
            .field("scopes", &self.scopes)
            .finish_non_exhaustive()
    }
}

/// The Slack app itself: its client credentials for the OAuth exchange, and its bot token, when the service sends
/// invitations, for finding people and writing to them.
pub struct App {
    http: reqwest::Client,
    /// The Web API base without a trailing slash; a method's name is appended to it.
    api_base: String,
    /// The browser's authorization page without a trailing slash.
    authorize_base: String,
    client_id: String,
    client_secret: String,
    /// `Bearer <bot token>`, marked sensitive; `None` when the service runs without invitations.
    bot_authorization: Option<HeaderValue>,
}

/// Names the addresses and the client id only: the client secret and the bot token stay out of every log line and
/// error that prints the app.
impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App")
            .field("api_base", &self.api_base)
            .field("authorize_base", &self.authorize_base)
            .field("client_id", &self.client_id)
            .field("invitations", &self.bot_authorization.is_some())
            .finish_non_exhaustive()
    }
}

impl App {
    /// `api_base` e.g. `https://slack.com/api`, `authorize_base` e.g. `https://slack.com/oauth/v2/authorize` (both
    /// tolerate a trailing slash). `bot_token` is `None` when the service runs without invitations; the bot's calls
    /// then fail without a request. Request timeout 20 s, no redirects followed.
    ///
    /// Fails when the bot token cannot travel in an HTTP header or the HTTP client cannot start. No request is made.
    pub fn new(
        api_base: &str,
        authorize_base: &str,
        client_id: &str,
        client_secret: &str,
        bot_token: Option<&str>,
    ) -> erris::Result<Self> {
        let bot_authorization = match bot_token {
            None => None,
            Some(token) => {
                let mut header = HeaderValue::from_str(&format!("Bearer {token}"))
                    .wrap_report("the Slack bot token cannot travel in an HTTP header")?;
                header.set_sensitive(true);
                Some(header)
            }
        };
        // The Web API does not redirect; a hop followed would carry the secret or the token to wherever it points.
        let http = reqwest::Client::builder()
            .timeout(CALL_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .wrap_report("building the Slack app's HTTP client")?;
        Ok(Self {
            http,
            api_base: api_base.trim_end_matches('/').to_owned(),
            authorize_base: authorize_base.trim_end_matches('/').to_owned(),
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
            bot_authorization,
        })
    }

    /// The address a browser is sent to so the person allows the app their to-dos: user scopes only, no bot scope,
    /// every value percent-encoded. Slack sends the browser back to `redirect_uri` with `state` and a `code` for
    /// [`App::exchange`].
    #[must_use]
    pub fn authorize_url(&self, redirect_uri: &str, state: &str) -> String {
        let query = encode_pairs(&[
            ("client_id", &self.client_id),
            ("user_scope", USER_SCOPES),
            ("redirect_uri", redirect_uri),
            ("state", state),
        ]);
        format!("{}?{query}", self.authorize_base)
    }

    /// Trades the `code` Slack handed the browser for the person's user token (`oauth.v2.access`); `redirect_uri`
    /// must be the one the browser was sent with. The client id and secret travel in the form body only.
    ///
    /// An answer without a user token is an error saying the person granted no user scopes; a bot token in the
    /// answer is passed by.
    pub async fn exchange(&self, code: &str, redirect_uri: &str) -> erris::Result<OAuthGrant> {
        const METHOD: &str = "oauth.v2.access";
        let body = encode_pairs(&[
            ("client_id", &self.client_id),
            ("client_secret", &self.client_secret),
            ("code", code),
            ("redirect_uri", redirect_uri),
        ]);
        let request = self.http.post(self.url(METHOD)).header(CONTENT_TYPE, FORM).body(body);
        let body = send(METHOD, request).await?;
        let answer: OAuthAnswer = read_answer(METHOD, &body)?;
        let user = answer.authed_user.unwrap_or_default();
        let Some(user_token) = user.access_token.filter(|token| !token.is_empty()) else {
            return Err(erris::report!(
                "{METHOD} handed over no user token: the person granted no user scopes, so their to-dos stay closed"
            ));
        };
        let Some(user_id) = user.id.filter(|id| !id.is_empty()) else {
            return Err(erris::report!("{METHOD} handed over a user token without the user's id"));
        };
        let Some(team_id) = answer.team.and_then(|team| team.id).filter(|id| !id.is_empty()) else {
            return Err(erris::report!("{METHOD} handed over a user token without the workspace's id"));
        };
        let scopes = user
            .scope
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|scope| !scope.is_empty())
            .map(str::to_owned)
            .collect();
        Ok(OAuthGrant { user_id, team_id, user_token, scopes })
    }

    /// The Slack user id of the person with this email (`users.lookupByEmail`, as the bot), or `None` when Slack
    /// knows nobody by it. Without a bot token this is an error and no request is made.
    pub async fn user_by_email(&self, email: &str) -> erris::Result<Option<String>> {
        const METHOD: &str = "users.lookupByEmail";
        let authorization = self.bot(METHOD)?;
        let url = format!("{}?{}", self.url(METHOD), encode_pairs(&[("email", email)]));
        let request = self.http.get(url).header(AUTHORIZATION, authorization.clone());
        let body = send(METHOD, request).await?;
        let answer: LookupAnswer =
            serde_json::from_slice(&body).wrap_report(format_args!("reading Slack's {METHOD} answer"))?;
        if !answer.ok {
            if answer.error.as_deref() == Some("users_not_found") {
                return Ok(None);
            }
            return Err(answered(METHOD, answer.error));
        }
        let Some(user) = answer.user else {
            return Err(erris::report!("{METHOD} answered ok without a user"));
        };
        Ok(Some(user.id))
    }

    /// Writes `text` as the bot into the person's direct messages with the app (`chat.postMessage`), with one button
    /// labelled `button_text` that opens `url`. Without a bot token this is an error and no request is made.
    pub async fn send_invite(
        &self,
        slack_user_id: &str,
        text: &str,
        button_text: &str,
        url: &str,
    ) -> erris::Result<()> {
        const METHOD: &str = "chat.postMessage";
        let authorization = self.bot(METHOD)?;
        let message = serde_json::json!({
            "channel": slack_user_id,
            "text": text,
            "blocks": [
                { "type": "section", "text": { "type": "mrkdwn", "text": text } },
                {
                    "type": "actions",
                    "elements": [
                        { "type": "button", "text": { "type": "plain_text", "text": button_text }, "url": url }
                    ]
                }
            ]
        });
        self.call_as_bot(METHOD, authorization, &message).await
    }

    /// POSTs `reply` to a `response_url` from Slack as a message only the person sees, or, with `replace_original`,
    /// in place of the message whose button they pressed. No token travels with it.
    ///
    /// The address must be `https` on `hooks.slack.com`, or on the scheme, host and port of this app's `api_base` (so
    /// a stand-in can receive it in tests): anything else is an error and no request is made, since the address came
    /// over the network and a reply must not go wherever it points. A non-2xx answer, or a JSON answer with
    /// `ok: false`, is an error. No error names the address.
    pub async fn respond(&self, response_url: &str, reply: &Reply) -> erris::Result<()> {
        const METHOD: &str = "response_url";
        let allowed = self.reply_address_allowed(response_url);
        if !allowed {
            return Err(erris::report!("a reply was not sent: its {METHOD} is not an https address on {HOOKS_HOST}"));
        }
        let message = serde_json::json!({
            "response_type": "ephemeral",
            "replace_original": reply.replace_original,
            "text": reply.text,
            "blocks": reply.blocks(),
        });
        let body = serde_json::to_vec(&message).wrap_report("writing a reply")?;
        let request = self.http.post(response_url).header(CONTENT_TYPE, JSON_UTF8).body(body);
        let body = send(METHOD, request).await?;
        // Slack answers a response_url with `{"ok":true}` or a bare `ok`; only a JSON refusal is one.
        let verdict: StdResult<Verdict, _> = serde_json::from_slice(&body);
        if let StdResult::Ok(Verdict { ok: false, error }) = verdict {
            return Err(answered(METHOD, error));
        }
        Ok(())
    }

    /// Writes `reply` as the bot into the person's direct messages with the app (`chat.postMessage`), with the blocks
    /// of [`App::respond`]; `replace_original` has no meaning here. Without a bot token this is an error and no
    /// request is made.
    pub async fn dm(&self, slack_user_id: &str, reply: &Reply) -> erris::Result<()> {
        const METHOD: &str = "chat.postMessage";
        let authorization = self.bot(METHOD)?;
        let message = serde_json::json!({
            "channel": slack_user_id,
            "text": reply.text,
            "blocks": reply.blocks(),
        });
        self.call_as_bot(METHOD, authorization, &message).await
    }

    /// Shows `view` (a Block Kit view of type `home`, as JSON) as the Home tab of `slack_user_id` (`views.publish`, as
    /// the bot), in place of whatever the tab showed before. Without a bot token this is an error and no request is
    /// made; Slack's refusal is an error naming the method and its code.
    pub async fn publish_home(&self, slack_user_id: &str, view: &serde_json::Value) -> erris::Result<()> {
        const METHOD: &str = "views.publish";
        let authorization = self.bot(METHOD)?;
        let arguments = serde_json::json!({ "user_id": slack_user_id, "view": view });
        self.call_as_bot(METHOD, authorization, &arguments).await
    }

    /// Opens `view` (a Block Kit view of type `modal`, as JSON) as a window for the person whose click carried
    /// `trigger_id` (`views.open`, as the bot). Slack takes a trigger for three seconds after the click: a later one is
    /// refused with `expired_trigger_id`, an error like any other refusal, naming the method and its code. Without a
    /// bot token this is an error and no request is made.
    pub async fn open_modal(&self, trigger_id: &str, view: &serde_json::Value) -> erris::Result<()> {
        const METHOD: &str = "views.open";
        let authorization = self.bot(METHOD)?;
        let arguments = serde_json::json!({ "trigger_id": trigger_id, "view": view });
        self.call_as_bot(METHOD, authorization, &arguments).await
    }

    /// POSTs `arguments` as JSON to the bot's `method`; Slack's refusal is an [`answered`] error.
    async fn call_as_bot(
        &self,
        method: &'static str,
        authorization: &HeaderValue,
        arguments: &serde_json::Value,
    ) -> erris::Result<()> {
        let body = serde_json::to_vec(arguments).wrap_report(format_args!("writing the arguments of {method}"))?;
        let request = self
            .http
            .post(self.url(method))
            .header(AUTHORIZATION, authorization.clone())
            .header(CONTENT_TYPE, JSON_UTF8)
            .body(body);
        let body = send(method, request).await?;
        let verdict: Verdict =
            serde_json::from_slice(&body).wrap_report(format_args!("reading Slack's {method} answer"))?;
        if !verdict.ok {
            return Err(answered(method, verdict.error));
        }
        Ok(())
    }

    /// Whether a reply may go to `address`: `https` on [`HOOKS_HOST`] at its default port, or the origin of
    /// `api_base`.
    fn reply_address_allowed(&self, address: &str) -> bool {
        let StdResult::Ok(address) = reqwest::Url::parse(address) else {
            return false;
        };
        let hooks = address.scheme() == "https" && address.host_str() == Some(HOOKS_HOST) && address.port().is_none();
        let api_base = reqwest::Url::parse(&self.api_base);
        let own = match api_base {
            StdResult::Ok(base) => base.origin().is_tuple() && base.origin() == address.origin(),
            StdResult::Err(_) => false,
        };
        hooks || own
    }

    fn url(&self, method: &str) -> String {
        format!("{}/{method}", self.api_base)
    }

    /// The bot's `Authorization` header, or an error naming `method` when the service runs without invitations.
    fn bot(&self, method: &str) -> erris::Result<&HeaderValue> {
        self.bot_authorization
            .as_ref()
            .ok_or_report(format_args!("{method} needs the bot token, and the service runs without one"))
    }
}

/// Sends one request for `method` and hands back the body of a 2xx answer. A 429 is an error naming Slack's
/// `Retry-After`, any other status an error naming itself; nothing is retried. No error names the request's address.
pub(crate) async fn send(method: &str, request: reqwest::RequestBuilder) -> erris::Result<Vec<u8>> {
    let sent = request.send().await;
    let response = without_url(sent).wrap_report(format_args!("calling Slack's {method}"))?;
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry_after =
            response.headers().get(RETRY_AFTER).map(|value| value.to_str().unwrap_or("unreadable").to_owned());
        return Err(RateLimited { retry_after }.report(method));
    }
    if !status.is_success() {
        return Err(erris::report!("Slack answered {method} with HTTP {status}"));
    }
    let read = response.bytes().await;
    let body = without_url(read).wrap_report(format_args!("reading Slack's {method} answer"))?;
    Ok(body.to_vec())
}

/// The result with its error's request address dropped: the lookup's address holds a person's email, and a
/// `response_url` is itself a credential; neither may reach a log line.
fn without_url<T>(result: std::result::Result<T, reqwest::Error>) -> std::result::Result<T, reqwest::Error> {
    match result {
        std::result::Result::Ok(value) => std::result::Result::Ok(value),
        std::result::Result::Err(error) => std::result::Result::Err(error.without_url()),
    }
}

/// Slack's `ok: false` answer with its code, to any call of this crate. It reads `<method> answered <code>`, the
/// text [`crate::dead_token`] looks for; [`refused`] reads the code from the value.
#[derive(Debug)]
struct Answered {
    method: &'static str,
    code: String,
}

impl std::fmt::Display for Answered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} answered {}", self.method, self.code)
    }
}

impl std::error::Error for Answered {}

/// The error of Slack answering `method` with `ok: false` and `code`. An answer without a code says nothing about
/// the request, so it is no refusal: [`refused`] gives `None` for it.
pub(crate) fn answered(method: &'static str, code: Option<String>) -> erris::Report {
    match code {
        Some(code) => erris::Report::from_error(Answered { method, code }),
        None => erris::report!("{method} answered no error code"),
    }
}

/// Slack's code when `error`, from any call of [`App`] or [`crate::Client`], is Slack answering `ok: false` with a
/// code: Slack read the request and said no. Whether asking again may help depends on the code (`ratelimited` and
/// `internal_error` may pass, `todo_not_found` will not); that is the caller's to judge. `None` for a failure with no
/// code: a lost connection, a timeout, an HTTP error status (a 429 included), an unreadable answer, an `ok: false`
/// without a code. Context added around the error does not hide the code.
#[must_use]
pub fn refused(error: &erris::Report) -> Option<String> {
    error.unwrap_recursive::<Answered>().map(|answered| answered.code.clone())
}

/// `name=value` pairs joined by `&`, each value percent-encoded: a query string, or a form body.
pub(crate) fn encode_pairs(pairs: &[(&str, &str)]) -> String {
    let encoded: Vec<String> = pairs.iter().map(|(name, value)| format!("{name}={}", percent_encode(value))).collect();
    encoded.join("&")
}

/// `value` with every byte of its UTF-8 but the unreserved `A-Z a-z 0-9 - . _ ~` written as `%XX`, so it reads the
/// same in a URL query and in a form body (where a bare `+` would read as a space).
pub(crate) fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(hex_digit(byte >> 4));
            encoded.push(hex_digit(byte & 0x0F));
        }
    }
    encoded
}

/// The upper-case hex digit of a nibble (`0..=15`).
fn hex_digit(nibble: u8) -> char {
    let ascii = if nibble < 10 { b'0' + nibble } else { b'A' + nibble - 10 };
    char::from(ascii)
}

/// The answer of `oauth.v2.access`; the bot's fields at the top level are passed by.
#[derive(Deserialize)]
struct OAuthAnswer {
    #[serde(default)]
    authed_user: Option<AuthedUser>,
    #[serde(default)]
    team: Option<Team>,
}

#[derive(Deserialize, Default)]
struct AuthedUser {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
}

#[derive(Deserialize)]
struct Team {
    #[serde(default)]
    id: Option<String>,
}

/// What every answer of the bot's calls carries: whether it is a success, and Slack's code when it is not.
#[derive(Deserialize)]
struct Verdict {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
}

/// The answer of `users.lookupByEmail`.
#[derive(Deserialize)]
struct LookupAnswer {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    user: Option<LookupUser>,
}

#[derive(Deserialize)]
struct LookupUser {
    id: String,
}
