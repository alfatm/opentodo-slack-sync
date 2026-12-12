//! A to-do's title as a person reads it. Slack hands a saved message over as its raw text: links and mentions in
//! angle brackets, `&`, `<` and `>` as entities, every line of it. A task's title is one clean line; the rest
//! goes to its description.

use std::collections::BTreeMap;

/// The longest title, in characters; a longer first line is cut and ends in `…`.
const TITLE_CHARS: usize = 200;

/// The title of a task for a to-do titled `raw` and the whole text, cleaned; `None` when `raw` has no text at all.
pub(crate) fn title_and_text(raw: &str, names: &BTreeMap<String, String>) -> Option<(String, String)> {
    let text = plain(raw, names);
    let text = text.trim();
    let line = text.lines().map(str::trim).find(|line| !line.trim_matches('`').trim().is_empty())?;
    // A quoted line keeps its mark in the text; a title that starts with `>` reads as a typo.
    let line = line.trim_start_matches('>').trim_start();
    let mut title: String = line.chars().take(TITLE_CHARS).collect();
    if line.chars().count() > TITLE_CHARS {
        title.push('…');
    }
    Some((title, text.to_owned()))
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
    use super::{mentioned_users, title_and_text};
    use erris::be;
    use erris::prelude::*;
    use std::collections::BTreeMap;

    fn title(raw: &str) -> Option<String> {
        title_and_text(raw, &BTreeMap::new()).map(|(title, _)| title)
    }

    fn both(raw: &str) -> Option<(String, String)> {
        title_and_text(raw, &BTreeMap::new())
    }

    /// A mention reads as the user's name when it is known, and as the id otherwise. Mutations: the name of
    /// another user taken, a labelled mention looked up, an id listed twice.
    #[test]
    fn a_mention_reads_as_the_name_when_it_is_known() -> erris::Result<()> {
        let names = BTreeMap::from([("U1".to_owned(), "Ann".to_owned())]);
        let raw = "<@U1> ask <@U2> and <@U1> again, cc <@U3|carl>";
        be::eq!(
            title_and_text(raw, &names).map(|(title, _)| title).as_deref(),
            Some("@Ann ask @U2 and @Ann again, cc carl")
        )?;
        be::eq!(mentioned_users(raw), vec!["U1".to_owned(), "U2".to_owned()])?;
        be::eq!(mentioned_users("no mention, a <@broken"), Vec::<String>::new())?;
        Ok(())
    }

    /// Links, mentions and entities read as text. Mutations: a label dropped for its url, an entity left in,
    /// `&amp;lt;` read as `<`.
    #[test]
    fn slack_markup_becomes_plain_text() -> erris::Result<()> {
        be::eq!(title("<https://example.com/a?b=1&amp;c=2>").as_deref(), Some("https://example.com/a?b=1&c=2"))?;
        be::eq!(title("see <https://example.com|the doc> now").as_deref(), Some("see the doc now"))?;
        be::eq!(
            title("<mailto:ann@example.com|ann@example.com> - inactive").as_deref(),
            Some("ann@example.com - inactive")
        )?;
        be::eq!(
            title("<@U036D7P16HE> look, <#C1|ops> and <!here>").as_deref(),
            Some("@U036D7P16HE look, #ops and @here")
        )?;
        be::eq!(
            title("run `./build.sh &amp;&amp; ./run.sh` if a &lt; b").as_deref(),
            Some("run `./build.sh && ./run.sh` if a < b")
        )?;
        be::eq!(title("the text &amp;lt; stays").as_deref(), Some("the text &lt; stays"))?;
        be::eq!(title("a < b with no closing bracket").as_deref(), Some("a < b with no closing bracket"))?;
        Ok(())
    }

    /// The title is the first line with text, and the whole cleaned text comes with it. Mutations: a title of several
    /// lines, a fence of backticks taken as the title, a cut in the middle of a character, the text cut to the title,
    /// a quote mark kept in the title or dropped from the text, a text of only blanks and fences taken as text.
    #[test]
    fn the_title_is_one_line_and_the_text_is_all_of_it() -> erris::Result<()> {
        let pair = |title: &str, text: &str| Some((title.to_owned(), text.to_owned()));
        be::eq!(both("Call Bob"), pair("Call Bob", "Call Bob"))?;
        be::eq!(both("\n```\nfirst\nsecond\n```"), pair("first", "```\nfirst\nsecond\n```"))?;
        let long = "я".repeat(250);
        let (title, text) = be::some!(both(&long))?;
        be::eq!(title.chars().count(), 201)?;
        be::eq!(title.chars().last(), Some('…'))?;
        be::eq!(text, long)?;
        be::eq!(both("  \n ``` \n"), None)?;
        be::eq!(both("&gt; Hi Ann"), pair("Hi Ann", "> Hi Ann"))?;
        Ok(())
    }
}
