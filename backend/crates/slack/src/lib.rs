//! The Slack to-dos Web API client: `todos.list`, `todos.create`, `todos.update`, for one user's token.
//!
//! - Every failure is an error for the caller to act on: an `ok: false` answer names the method and Slack's code, a
//!   429 names the wait Slack asked for, any other non-2xx status names itself. The client never retries: the polling
//!   loop above it owns the pace.
//! - The token travels only in the `Authorization` header, never in a body, a URL, an error or a log line.
//! - A to-do Slack describes in a way this build cannot read (an unknown status, a missing field) fails the whole call
//!   rather than being skipped: a to-do missing from a listing would look deleted to the reconciliation.

mod client;
#[cfg(test)]
mod client_tests;

pub use client::Client;
