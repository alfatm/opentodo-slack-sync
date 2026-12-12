//! A person's wording of the task of a message: a title and a description, each a text with placeholders that a
//! message fills. A part the message does not have is left out with the separator next to it, so a template reads
//! well whatever Slack told.

/// The longest title source, in characters.
const TITLE_CHARS: usize = 300;
/// The longest description source, in characters.
const DESCRIPTION_CHARS: usize = 2000;

/// How a person's tasks of messages are worded: the title and the description, each a text with placeholders.
///
/// The placeholders are `{date}`, `{channel}`, `{author}`, `{short-text}`, `{text}` and `{link}`; the title takes the
/// first four. A literal brace is written `{{` or `}}`. Within a line, a placeholder the message has no value for is
/// left out with the literal text between it and the placeholder before it that is there, or, with none before it,
/// with the literal text after it up to the next placeholder. A line of placeholders that leaves nothing is left
/// out, runs of empty lines are one, and the result is trimmed. A title that leaves nothing is the short text; a
/// description that leaves nothing is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    title: Line,
    description: Vec<Line>,
}

/// Why a template is not taken, for the person who typed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateError {
    /// A `{word}` that is no placeholder (the word as typed).
    UnknownPlaceholder(String),
    /// A placeholder that the title may not hold (`text`, `link`).
    NotInTitle(String),
    /// A `{` that is never closed.
    Unclosed,
    /// The title is empty or holds a line break.
    BadTitle,
    /// A text over its limit: the title source over 300 characters, the description source over 2000.
    TooLong,
}

/// One line of a template source.
type Line = Vec<Piece>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Literal(String),
    Value(Placeholder),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placeholder {
    Date,
    Channel,
    Author,
    ShortText,
    Text,
    Link,
}

impl Placeholder {
    fn named(word: &str) -> Option<Self> {
        match word {
            "date" => Some(Self::Date),
            "channel" => Some(Self::Channel),
            "author" => Some(Self::Author),
            "short-text" => Some(Self::ShortText),
            "text" => Some(Self::Text),
            "link" => Some(Self::Link),
            _ => None,
        }
    }

    fn in_title(self) -> bool {
        !matches!(self, Self::Text | Self::Link)
    }
}

/// What a message fills a template with; `None` is a value the message does not have.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Values<'a> {
    pub(crate) date: Option<&'a str>,
    pub(crate) channel: Option<&'a str>,
    pub(crate) author: Option<&'a str>,
    pub(crate) short_text: &'a str,
    pub(crate) text: Option<&'a str>,
    pub(crate) link: Option<&'a str>,
}

impl Values<'_> {
    fn of(&self, placeholder: Placeholder) -> Option<&str> {
        match placeholder {
            Placeholder::Date => self.date,
            Placeholder::Channel => self.channel,
            Placeholder::Author => self.author,
            Placeholder::ShortText => Some(self.short_text),
            Placeholder::Text => self.text,
            Placeholder::Link => self.link,
        }
    }
}

impl Template {
    pub const STANDARD_TITLE: &str = "{date} · {channel} · {author}: {short-text}";
    pub const STANDARD_DESCRIPTION: &str = "{link}\n\n{date} · {channel} · {author}\n\n{text}";

    /// The standard wording: [`Self::STANDARD_TITLE`] and [`Self::STANDARD_DESCRIPTION`].
    #[must_use]
    pub fn standard() -> Self {
        let literal = |text: &str| Piece::Literal(text.to_owned());
        let header = || {
            vec![
                Piece::Value(Placeholder::Date),
                literal(" · "),
                Piece::Value(Placeholder::Channel),
                literal(" · "),
                Piece::Value(Placeholder::Author),
            ]
        };
        let mut title = header();
        title.push(literal(": "));
        title.push(Piece::Value(Placeholder::ShortText));
        let description = vec![
            vec![Piece::Value(Placeholder::Link)],
            Vec::new(),
            header(),
            Vec::new(),
            vec![Piece::Value(Placeholder::Text)],
        ];
        Self { title, description }
    }

    /// Checks and keeps a person's two texts. An empty description is taken: the task then has no description.
    ///
    /// # Errors
    /// The first [`TemplateError`] found, the lengths first, then the title, then the description.
    pub fn parse(title: &str, description: &str) -> Result<Self, TemplateError> {
        if title.chars().count() > TITLE_CHARS || description.chars().count() > DESCRIPTION_CHARS {
            return Err(TemplateError::TooLong);
        }
        if title.trim().is_empty() || title.contains(['\n', '\r']) {
            return Err(TemplateError::BadTitle);
        }
        let title = line(title, true)?;
        let mut lines = Vec::new();
        for source in description.lines() {
            lines.push(line(source, false)?);
        }
        Ok(Self { title, description: lines })
    }

    /// The title and the description of a message with `values`.
    pub(crate) fn render(&self, values: &Values<'_>) -> (String, Option<String>) {
        let title = render_line(&self.title, values).unwrap_or_default().replace(['\n', '\r'], " ");
        let title = title.trim();
        let title = if title.is_empty() { values.short_text } else { title };

        let mut lines: Vec<String> = Vec::new();
        for source in &self.description {
            let Some(rendered) = render_line(source, values) else { continue };
            let blank = rendered.trim().is_empty();
            let after_blank = lines.last().is_some_and(String::is_empty);
            if blank && after_blank {
                continue;
            }
            lines.push(if blank { String::new() } else { rendered });
        }
        let description = lines.join("\n");
        let description = description.trim();
        (title.to_owned(), (!description.is_empty()).then(|| description.to_owned()))
    }
}

/// The pieces of one line of a source; `title` refuses the placeholders a title may not hold.
fn line(source: &str, title: bool) -> Result<Line, TemplateError> {
    let mut pieces = Vec::new();
    let mut literal = String::new();
    let mut chars = source.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                let escaped = chars.next_if_eq(&'{').is_some();
                if escaped {
                    literal.push('{');
                    continue;
                }
                let mut word = String::new();
                let mut closed = false;
                for next in chars.by_ref() {
                    if next == '}' {
                        closed = true;
                        break;
                    }
                    word.push(next);
                }
                if !closed {
                    return Err(TemplateError::Unclosed);
                }
                let Some(placeholder) = Placeholder::named(&word) else {
                    return Err(TemplateError::UnknownPlaceholder(word));
                };
                if title && !placeholder.in_title() {
                    return Err(TemplateError::NotInTitle(word));
                }
                if !literal.is_empty() {
                    pieces.push(Piece::Literal(std::mem::take(&mut literal)));
                }
                pieces.push(Piece::Value(placeholder));
            }
            '}' => {
                // `}}` is one brace; a lone `}` stands for itself.
                let _doubled = chars.next_if_eq(&'}');
                literal.push('}');
            }
            _ => literal.push(ch),
        }
    }
    if !literal.is_empty() {
        pieces.push(Piece::Literal(literal));
    }
    Ok(pieces)
}

/// One line with `values`; `None` when it holds a placeholder and leaves nothing but whitespace.
fn render_line(line: &[Piece], values: &Values<'_>) -> Option<String> {
    // Each kept piece's text, and whether it is literal text.
    let mut out: Vec<(&str, bool)> = Vec::new();
    let mut survived = false;
    let mut drop_next_literal = false;
    let mut holds_placeholder = false;
    for piece in line {
        match piece {
            Piece::Literal(text) => {
                if drop_next_literal {
                    drop_next_literal = false;
                } else {
                    out.push((text, true));
                }
            }
            Piece::Value(placeholder) => {
                holds_placeholder = true;
                drop_next_literal = false;
                match values.of(*placeholder) {
                    Some(value) => {
                        survived = true;
                        out.push((value, false));
                    }
                    None if survived => {
                        let literal_before = out.last().is_some_and(|(_, literal)| *literal);
                        if literal_before {
                            out.pop();
                        }
                    }
                    None => drop_next_literal = true,
                }
            }
        }
    }
    let rendered: String = out.into_iter().map(|(text, _)| text).collect();
    (!(holds_placeholder && rendered.trim().is_empty())).then_some(rendered)
}
