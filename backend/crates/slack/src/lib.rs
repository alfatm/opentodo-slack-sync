//! The Slack Web API: [`Client`] for one person's to-dos (`todos.list`, `todos.create`, `todos.update`) with their user
//! token, and [`App`] for what the Slack app itself does: the OAuth exchange that hands over a person's user token,
//! and, with the bot token, finding a person by email and sending them one invitation.
//!
//! - Every failure is an error for the caller to act on: an `ok: false` answer names the method and Slack's code, a
//!   429 names the wait Slack asked for, any other non-2xx status names itself. [`dead_token`] tells a token that
//!   will never work again from a failure that may pass. Only a to-dos listing waits out a short rate limit; the
//!   polling loop above owns the pace of everything else.
//! - A token travels only in the `Authorization` header, never in a body, a URL, an error or a log line; the app's
//!   client secret and an OAuth `code` travel only in the form body of the exchange.
//! - A to-do Slack describes in a way this build cannot read (an unknown status, a missing field) fails the whole call
//!   rather than being skipped: a to-do missing from a listing would look deleted to the reconciliation.

mod app;
#[cfg(test)]
mod app_tests;
mod client;
#[cfg(test)]
mod client_tests;

pub use app::{App, OAuthGrant, refused};
pub use client::{Client, dead_token};
