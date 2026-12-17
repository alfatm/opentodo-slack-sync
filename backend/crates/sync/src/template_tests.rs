//! Unit tests for [`crate::Template`]: its checking, the removal of what a message does not have, and a person's
//! own template through [`crate::task_for_message`] and [`crate::plan`].

use crate::template::Values;
use crate::{Context, SavedMessage, Source, Template, TemplateError, Wording, plan, task_for_message};
use erris::be;
use erris::prelude::*;
use jiff::civil;
use jiff::tz::TimeZone;
use model::{SlackTodo, TodoSource, TodoStatus};
use std::collections::BTreeMap;

const DATE: &str = "2026.12.12";
const LINK: &str = "[Open in Slack](https://acme.slack.com/archives/C1/p1)";

/// A template the test expects to be taken.
fn parsed(title: &str, description: &str) -> erris::Result<Template> {
    be::some!(Template::parse(title, description).ok(), "{title:?} / {description:?} is taken")
}

/// The values of a message `Call` / `Call\nmore` with a link, and the date, channel and author given.
fn values<'a>(date: Option<&'a str>, channel: Option<&'a str>, author: Option<&'a str>) -> Values<'a> {
    Values { date, channel, author, short_text: "Call", text: Some("Call\nmore"), link: Some(LINK) }
}

/// The standard template is its two source texts as parsed. Mutations: a piece of the hand-built standard wording
/// changed (a separator, a placeholder, a line) without its source text, or the other way round.
#[test]
fn the_standard_template_is_its_source() -> erris::Result<()> {
    be::eq!(
        Template::parse(Template::STANDARD_TITLE, Template::STANDARD_DESCRIPTION),
        core::result::Result::Ok(Template::standard())
    )?;
    Ok(())
}

/// A placeholder without a value goes with the separator before it when a placeholder before it is there, else with
/// the one after it; literal text before the first placeholder stays; a line of placeholders that leaves nothing goes
/// without leaving a double gap; a title that leaves nothing is the short text. Mutations: a dangling ` · ` or a
/// leading `: `, the separator after taken where the one before should go (or the other way round), a leading literal
/// removed, an emptied line kept as an empty line, empty lines not collapsed, a leading empty line kept, an empty
/// title.
#[test]
fn a_missing_value_goes_with_one_separator() -> erris::Result<()> {
    let standard = Template::standard();
    let (date, channel, author) = (Some(DATE), Some("#general"), Some("Ann"));
    let titles = [
        (values(date, channel, author), "2026.12.12 · #general · Ann: Call"),
        (values(date, channel, None), "2026.12.12 · #general: Call"),
        (values(date, None, author), "2026.12.12 · Ann: Call"),
        (values(None, channel, author), "#general · Ann: Call"),
        (values(None, channel, None), "#general: Call"),
        (values(None, None, None), "Call"),
    ];
    for (given, want) in titles {
        be::eq!(standard.render(&given).0, want)?;
    }

    let header = "2026.12.12 · #general · Ann";
    be::eq!(standard.render(&values(date, channel, author)).1, Some(format!("{LINK}\n\n{header}\n\nCall\nmore")))?;
    be::eq!(standard.render(&values(None, None, None)).1, Some(format!("{LINK}\n\nCall\nmore")))?;
    let unlinked = Values { link: None, ..values(None, None, None) };
    be::eq!(standard.render(&unlinked).1, Some("Call\nmore".to_owned()))?;
    let unlinked = Values { link: None, ..values(date, channel, author) };
    be::eq!(standard.render(&unlinked).1, Some(format!("{header}\n\nCall\nmore")))?;

    let tagged = parsed("[Slack] {date} · {author}: {short-text}", "")?;
    be::eq!(tagged.render(&values(None, None, author)).0, "[Slack] Ann: Call")?;
    be::eq!(tagged.render(&values(None, None, None)).0, "[Slack] Call")?;
    be::eq!(tagged.render(&values(date, None, None)).0, "[Slack] 2026.12.12: Call")?;
    be::eq!(parsed("{date}", "")?.render(&values(None, None, None)).0, "Call")?;
    Ok(())
}

/// A value is put in as it is, never read as a template: a text holding ` · `, `{date}`, empty lines and lines that
/// start with `:` comes out unchanged, and a line break in a title value becomes a space. Mutations: values scanned
/// for placeholders or separators, a value's empty lines collapsed or its lines trimmed, a title on two lines.
#[test]
fn a_value_is_not_read_as_a_template() -> erris::Result<()> {
    let text = "a · {date} · b\n\n\n: c\n:{author}: d";
    let given =
        Values { text: Some(text), short_text: "{date} · x", author: Some("Ann\nBee"), ..values(None, None, None) };
    let template = parsed("{short-text} · {author}", "{text}")?;
    be::eq!(template.render(&given), ("{date} · x · Ann Bee".to_owned(), Some(text.to_owned())))?;
    Ok(())
}

/// `{{` and `}}` are one literal brace, also next to a placeholder. Mutations: an escape read as a placeholder,
/// both braces kept, a `}}` after a placeholder eaten as its closing brace.
#[test]
fn doubled_braces_are_literal() -> erris::Result<()> {
    let template = parsed("{{date}} {short-text}}}", "{{{text}}}")?;
    let given = Values { text: Some("body"), ..values(Some(DATE), None, None) };
    be::eq!(template.render(&given), ("{date} Call}".to_owned(), Some("{body}".to_owned())))?;
    Ok(())
}

/// Each refusal, and the limits counted in characters at their edges; an empty description is taken and gives no
/// description. Mutations: a word accepted that is no placeholder or compared without case, `text` or `link` let into
/// the title, an unclosed brace taken as text, an empty, blank or two-line title taken, a limit counted in bytes
/// (Cyrillic is two bytes a character) or off by one, an empty description refused or rendered as `Some("")`.
#[test]
fn a_bad_template_is_refused() -> erris::Result<()> {
    let refused = |title: &str, description: &str| Template::parse(title, description).err();
    be::eq!(refused("{name}", ""), Some(TemplateError::UnknownPlaceholder("name".into())))?;
    be::eq!(refused("{short-text}", "{Text}"), Some(TemplateError::UnknownPlaceholder("Text".into())))?;
    be::eq!(refused("{text}", ""), Some(TemplateError::NotInTitle("text".into())))?;
    be::eq!(refused("{date} {link}", ""), Some(TemplateError::NotInTitle("link".into())))?;
    be::eq!(refused("{date", ""), Some(TemplateError::Unclosed))?;
    be::eq!(refused("{date}", "{text}\n{link"), Some(TemplateError::Unclosed))?;
    be::eq!(refused("", ""), Some(TemplateError::BadTitle))?;
    be::eq!(refused("  ", ""), Some(TemplateError::BadTitle))?;
    be::eq!(refused("{date}\n{short-text}", ""), Some(TemplateError::BadTitle))?;

    let title = "я".repeat(300);
    let description = "я".repeat(2000);
    be::eq!(refused(&title, &description), None)?;
    be::eq!(refused(&format!("{title}я"), ""), Some(TemplateError::TooLong))?;
    be::eq!(refused("{short-text}", &format!("{description}я")), Some(TemplateError::TooLong))?;

    let bare = parsed("{short-text}", "")?;
    be::eq!(bare.render(&values(Some(DATE), None, None)), ("Call".to_owned(), None))?;
    Ok(())
}

/// A person's own template words the task of a message, the same through [`task_for_message`] and through [`plan`],
/// with its own order and without the parts it does not name. Mutations: the standard template used instead of the
/// one handed in (on either path), a part the template does not name added, the author's separator left behind.
#[test]
fn a_custom_template_words_the_task_of_a_message() -> erris::Result<()> {
    let tz = TimeZone::get("Europe/Berlin")?;
    let names = BTreeMap::new();
    let template = parsed("{short-text} — {author}", "{text}\n\n{link}")?;
    let wording = Wording { team_id: "T0TEAM", names: &names, tz: &tz, app_links: false, template: &template };
    let permalink = "https://acme.slack.com/archives/C1/p1";
    let anna = Source { author: Some("Ann".into()), channel: Some("#general".into()) };
    let message = |source: Source, permalink: Option<&str>| {
        SavedMessage {
            channel_id: "C1".into(),
            message_ts: "1765500000.000100".into(),
            text: "Call Bob\nabout it".into(),
            permalink: permalink.map(str::to_owned),
            source,
        }
    };

    let task = task_for_message(&message(anna.clone(), Some(permalink)), &wording);
    let want = format!("Call Bob\nabout it\n\n[Open in Slack]({permalink})");
    be::eq!((task.title, task.description), ("Call Bob — Ann".to_owned(), Some(want.clone())))?;
    let task = task_for_message(&message(Source::default(), None), &wording);
    be::eq!((task.title, task.description), ("Call Bob".to_owned(), Some("Call Bob\nabout it".to_owned())))?;

    let todo = SlackTodo {
        id: "T1".into(),
        title: "Call Bob\nabout it".into(),
        status: TodoStatus::Pending,
        date_created: 1_765_000_000,
        date_due: None,
        source: TodoSource::Message,
        permalink: Some(permalink.into()),
        channel_id: Some("C1".into()),
        message_ts: Some("1765500000.000100".into()),
    };
    let sources = BTreeMap::from([(crate::message_key("C1", "1765500000.000100"), anna)]);
    let memory = BTreeMap::new();
    let ctx = Context {
        tz: &tz,
        tz_name: "Europe/Berlin",
        default_time: civil::time(9, 0, 0, 0),
        now_ms: 0,
        names: &names,
        memory: &memory,
        team_id: "T0TEAM",
        sources: &sources,
        app_links: false,
        template: &template,
        paired: &BTreeMap::new(),
        unread_todos: false,
    };
    let made = be::some!(plan(&[todo], &[], &ctx).create.into_iter().next())?.task;
    be::eq!((made.title, made.description), ("Call Bob — Ann".to_owned(), Some(want)))?;
    Ok(())
}
