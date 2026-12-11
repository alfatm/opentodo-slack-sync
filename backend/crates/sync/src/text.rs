//! A to-do's title as a person reads it. Slack hands a saved message over as its raw text: links and mentions in
//! angle brackets, `&`, `<` and `>` as entities, every line of it. A task's title is one clean line; the rest
//! goes to its description.

use std::collections::BTreeMap;

/// The longest title, in characters; a longer first line is cut and ends in `…`.
const TITLE_CHARS: usize = 200;

/// The title of a task for a to-do titled `raw`, and its description when the title does not say it all.
/// `None` for the title when `raw` has no text at all.
pub(crate) fn title_and_description(raw: &str, names: &BTreeMap<String, String>) -> (Option<String>, Option<String>) {
    let text = plain(raw, names);
    let text = text.trim();
    let first_line = text.lines().map(str::trim).find(|line| !line.trim_matches('`').trim().is_empty());
    let Some(line) = first_line else {
        return (None, None);
    };
    // A quoted line keeps its mark in the description; a title that starts with `>` reads as a typo.
    let line = line.trim_start_matches('>').trim_start();
    let mut title: String = line.chars().take(TITLE_CHARS).collect();
    if line.chars().count() > TITLE_CHARS {
        title.push('…');
    }
    let description = (text != title).then(|| text.to_owned());
    (Some(title), description)
}

/// The ids of the users `raw` mentions without a name of its own (`<@U123>`), each once, in order.
#[must_use]
pub fn mentioned_users(raw: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut rest = raw;
    while let Some((_, after)) = rest.split_once("<@") {
        let Some((token, tail)) = after.split_once('>') else {
            return ids;
        };
        if !token.contains('|') && !ids.iter().any(|id| id == token) {
            ids.push(token.to_owned());
        }
        rest = tail;
    }
    ids
}

/// Slack's message text without its markup: `<url|label>` is the label, `<url>` the url, a mention is `@` and
/// the user's name when `names` has it, else the id; entities are the characters they stand for.
fn plain(raw: &str, names: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some((before, after)) = rest.split_once('<') {
        out.push_str(before);
        match after.split_once('>') {
            Some((token, tail)) => {
                out.push_str(&reference(token, names));
                rest = tail;
            }
            // Slack writes a literal `<` as an entity, so this is not its markup: kept as it is.
            None => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    // `&amp;` last: `&amp;lt;` is the text `&lt;`, not `<`.
    out.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// What stands between `<` and `>`.
fn reference(token: &str, names: &BTreeMap<String, String>) -> String {
    let (target, label) = match token.split_once('|') {
        Some((target, label)) if !label.is_empty() => (target, Some(label)),
        Some((target, _)) => (target, None),
        None => (token, None),
    };
    match (target.chars().next(), label) {
        // `<#C123|general>`: the label is the bare channel name.
        (Some('#'), Some(label)) => format!("#{label}"),
        (_, Some(label)) => label.to_owned(),
        (Some('@'), None) => {
            let id = target.trim_start_matches('@');
            format!("@{}", names.get(id).map_or(id, String::as_str))
        }
        // `<!here>`, `<!channel>`.
        (Some('!'), None) => format!("@{}", target.trim_start_matches('!')),
        (_, None) => target.strip_prefix("mailto:").unwrap_or(target).to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{mentioned_users, title_and_description};
    use erris::be;
    use erris::prelude::*;
    use std::collections::BTreeMap;

    fn both(raw: &str) -> (Option<String>, Option<String>) {
        title_and_description(raw, &BTreeMap::new())
    }

    /// A mention reads as the user's name when it is known, and as the id otherwise. Mutations: the name of
    /// another user taken, a labelled mention looked up, an id listed twice.
    #[test]
    fn a_mention_reads_as_the_name_when_it_is_known() -> erris::Result<()> {
        let names = BTreeMap::from([("U1".to_owned(), "Ann".to_owned())]);
        let raw = "<@U1> ask <@U2> and <@U1> again, cc <@U3|carl>";
        be::eq!(title_and_description(raw, &names).0.as_deref(), Some("@Ann ask @U2 and @Ann again, cc carl"))?;
        be::eq!(mentioned_users(raw), vec!["U1".to_owned(), "U2".to_owned()])?;
        be::eq!(mentioned_users("no mention, a <@broken"), Vec::<String>::new())?;
        Ok(())
    }

    /// Links, mentions and entities read as text. Mutations: a label dropped for its url, an entity left in,
    /// `&amp;lt;` read as `<`.
    #[test]
    fn slack_markup_becomes_plain_text() -> erris::Result<()> {
        be::eq!(both("<https://example.com/a?b=1&amp;c=2>").0.as_deref(), Some("https://example.com/a?b=1&c=2"))?;
        be::eq!(both("see <https://example.com|the doc> now").0.as_deref(), Some("see the doc now"))?;
        be::eq!(
            both("<mailto:ann@example.com|ann@example.com> - inactive").0.as_deref(),
            Some("ann@example.com - inactive")
        )?;
        be::eq!(
            both("<@U036D7P16HE> look, <#C1|ops> and <!here>").0.as_deref(),
            Some("@U036D7P16HE look, #ops and @here")
        )?;
        be::eq!(
            both("run `./build.sh &amp;&amp; ./run.sh` if a &lt; b").0.as_deref(),
            Some("run `./build.sh && ./run.sh` if a < b")
        )?;
        be::eq!(both("the text &amp;lt; stays").0.as_deref(), Some("the text &lt; stays"))?;
        be::eq!(both("a < b with no closing bracket").0.as_deref(), Some("a < b with no closing bracket"))?;
        Ok(())
    }

    /// The title is the first line with text; the whole text is the description only when the title does not say
    /// it all. Mutations: a description that repeats a one-line title, a title of several lines, a fence of
    /// backticks taken as the title, a cut in the middle of a character.
    #[test]
    fn the_title_is_one_line_and_the_rest_is_the_description() -> erris::Result<()> {
        be::eq!(both("Call Bob"), (Some("Call Bob".to_owned()), None))?;
        be::eq!(
            both("\n```\nfirst\nsecond\n```"),
            (Some("first".to_owned()), Some("```\nfirst\nsecond\n```".to_owned()))
        )?;
        let long = "я".repeat(250);
        let (title, description) = both(&long);
        be::eq!(title.as_ref().map(|title| title.chars().count()), Some(201))?;
        be::eq!(title.as_deref().and_then(|title| title.chars().last()), Some('…'))?;
        be::eq!(description, Some(long))?;
        be::eq!(both("  \n ``` \n"), (None, None))?;
        be::eq!(both("&gt; Hi Ann"), (Some("Hi Ann".to_owned()), Some("> Hi Ann".to_owned())))?;
        Ok(())
    }
}
