//! What the server's tests share: a loopback stand-in for Slack or OpenTodo that records each request and answers as
//! the test scripts it, a store on a schema of its own (`just test-db`), and the service's routes on a loopback port.

use crate::metrics::Metrics;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use erris::prelude::*;
use serde_json::Value;
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use store::Store;

/// One request a stand-in received.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: Method,
    pub path: String,
    pub query: Option<String>,
    pub authorization: Option<String>,
    /// The body as text.
    pub raw: String,
    /// The body read as JSON, `Null` when it is not.
    pub body: Value,
    /// When it arrived.
    pub at: Instant,
}

impl Seen {
    /// The value of `name` in the query or the form body, decoded.
    pub fn param(&self, name: &str) -> Option<String> {
        let query = self.query.clone().unwrap_or_default();
        [query.as_str(), self.raw.as_str()].into_iter().find_map(|text| {
            reqwest::Url::parse(&format!("http://x/?{text}"))
                .ok()?
                .query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        })
    }
}

type Script = Arc<dyn Fn(&Seen) -> (StatusCode, Value) + Send + Sync>;
pub type Log = Arc<Mutex<Vec<Seen>>>;

#[derive(Clone)]
struct Stand {
    script: Script,
    log: Log,
    /// How long each answer waits before it is sent.
    pace: Duration,
}

async fn handle(State(stand): State<Stand>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let raw = String::from_utf8_lossy(&body).into_owned();
    let seen = Seen {
        method,
        path: uri.path().to_owned(),
        query: uri.query().map(str::to_owned),
        authorization: headers.get("authorization").and_then(|value| value.to_str().ok()).map(str::to_owned),
        body: serde_json::from_str(&raw).unwrap_or(Value::Null),
        raw,
        at: Instant::now(),
    };
    let (status, answer) = (stand.script)(&seen);
    stand.log.lock().unwrap_or_else(PoisonError::into_inner).push(seen);
    tokio::time::sleep(stand.pace).await;
    if status == StatusCode::NO_CONTENT {
        return status.into_response();
    }
    (status, [("content-type", "application/json")], answer.to_string()).into_response()
}

/// Serves `script` on a loopback port: its base address (`http://127.0.0.1:<port>`) and the log of what it saw. A
/// 204 is sent without a body.
pub async fn stand_in(
    script: impl Fn(&Seen) -> (StatusCode, Value) + Send + Sync + 'static,
) -> erris::Result<(String, Log)> {
    paced_stand_in(script, Duration::ZERO).await
}

/// [`stand_in`], each answer sent `pace` after its request arrived, so requests of concurrent callers overlap.
pub async fn paced_stand_in(
    script: impl Fn(&Seen) -> (StatusCode, Value) + Send + Sync + 'static,
    pace: Duration,
) -> erris::Result<(String, Log)> {
    let log: Log = Arc::default();
    let stand = Stand { script: Arc::new(script), log: Arc::clone(&log), pace };
    let base = serve(Router::new().fallback(handle).with_state(stand)).await?;
    Ok((base, log))
}

pub fn requests(log: &Log) -> Vec<Seen> {
    log.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Serves `router` on a loopback port until the test's runtime ends; its base address.
pub async fn serve(router: Router) -> erris::Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok(base)
}

/// An HTTP client that follows no redirect and keeps no cookie: the tests read both themselves.
pub fn browser() -> erris::Result<reqwest::Client> {
    Ok(reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build()?)
}

/// Every value of `name` in `headers`, in order.
pub fn header_values(headers: &reqwest::header::HeaderMap, name: &str) -> Vec<String> {
    headers.get_all(name).iter().filter_map(|value| value.to_str().ok()).map(str::to_owned).collect()
}

/// The sealing key of the test stores: 32 bytes in base64. The store's own tests cover the sealing.
const TEST_KEY: &str = "c2VydmVyLXRlc3RzLXNlYWxpbmcta2V5LTMyLWJ5dGU=";

/// The server the database tests use, set by `just test-db` and by CI.
#[expect(clippy::disallowed_methods, reason = "the database tests take their server from the environment")]
fn test_database_url() -> erris::Result<String> {
    std::env::var("TEST_DATABASE_URL").wrap_report("TEST_DATABASE_URL names no database: run `just test-db`")
}

fn random_hex(bytes: usize) -> erris::Result<String> {
    let mut random = vec![0_u8; bytes];
    aws_lc_rs::rand::fill(&mut random)?;
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// A migrated store on a schema of its own with a fresh key, and a pool on the same schema to look at its tables.
pub async fn fresh_store() -> erris::Result<(Store, PgPool)> {
    let url = test_database_url()?;
    let schema = format!("server_test_{}", random_hex(8)?);
    let admin = PgPool::connect(&url).await?;
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}"))).execute(&admin).await?;
    admin.close().await;
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped = format!("{url}{separator}options[search_path]={schema}");
    let store = Store::connect(&scoped, TEST_KEY).await?;
    store.migrate().await?;
    let pool = PgPoolOptions::new().max_connections(2).connect(&scoped).await?;
    Ok((store, pool))
}

/// The value of the one series `series` (its name and labels as encoded, `todosync_passes_total{end="done"}`) in
/// `metrics`, as text; `None` when it is not there.
pub fn sample(metrics: &Metrics, series: &str) -> erris::Result<Option<String>> {
    let text = metrics.encode()?;
    let prefix = format!("{series} ");
    Ok(text.lines().find_map(|line| line.strip_prefix(prefix.as_str())).map(str::to_owned))
}

pub async fn count(pool: &PgPool, sql: &'static str) -> erris::Result<i64> {
    let (count,): (i64,) = sqlx::query_as(sql).fetch_one(pool).await?;
    Ok(count)
}
