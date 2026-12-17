//! Slack: [`Client`] for one person's to-dos (`todos.list`, `todos.create`, `todos.update`), message links, who wrote
//! a message and what its conversation is called, with their user token; [`App`] for what the Slack app itself does:
//! the OAuth exchange that hands over a person's user token, and, with the bot token, finding a person, writing to
//! them, answering what they did and showing its Home tab and windows; [`Socket`] for what people do with the app
//! (shortcuts, buttons, saved messages, the Home tab opened, windows submitted), delivered over Socket Mode instead of
//! polled for.
//!
//! - The two lookups of a message's source, [`Client::message_author`] and [`Client::channel`], answer rather than
//!   fail when Slack will not say (the message or conversation gone or hidden from the person, a scope missing:
//!   [`Lookup::Unknown`]) or rate-limits them ([`Lookup::Limited`]); what they cannot read is an error as below.
//! - Every other failure is an error for the caller to act on: an `ok: false` answer names the method and Slack's
//!   code, a 429 names the wait Slack asked for, any other non-2xx status names itself. [`dead_token`] tells a token
//!   that will never work again from a failure that may pass, and [`refused`] gives Slack's code of an `ok: false`
//!   answer as a value, for the caller to judge. Only a to-dos listing and [`Client::update_waiting`] wait out a short
//!   rate limit; the caller owns the pace of everything else.
//! - A token travels only in the `Authorization` header, never in a body, a URL, an error or a log line; the app's
//!   client secret and an OAuth `code` travel only in the form body of the exchange. The Socket Mode address (it
//!   carries a ticket) and a `response_url` (whoever holds one can write to the person) stay out of every error, log
//!   line and `Debug` too.
//! - A reply goes only to a `response_url` on Slack's own host: the address comes over the network.
//! - A to-do Slack lists in a status this build cannot read is passed by with a warning and counted in
//!   [`Listing::unread`] rather than failing the call: one odd to-do must not stop the others, and the count tells
//!   the reconciliation that a to-do missing from the listing is not thereby gone from Slack. A Socket
//!   Mode payload this build cannot read is acknowledged and handed on as [`Incoming::Other`]: one odd payload must
//!   not take the connection down.

mod app;
#[cfg(test)]
mod app_tests;
mod client;
#[cfg(test)]
mod client_tests;
mod reply;
mod socket;
#[cfg(test)]
mod socket_tests;

pub use app::{App, OAuthGrant, refused};
pub use client::{Author, Channel, Client, Listing, Lookup, dead_token};
pub use reply::{Reply, ReplyButton};
pub use socket::{Incoming, Socket};
