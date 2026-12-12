//! The app's Home tab and the window of the task template, as Block Kit JSON, and the check of a submitted template.
//! Pure: everything shown comes from the arguments, so the views are tested without Slack.
//!
//! - Slack takes at most 100 blocks in a Home view and 3000 characters in a section's text: a task's title and a
//!   template's text are cut for display (never the stored value), each to a budget that keeps its section within
//!   the limit.
//! - The texts a person typed and the task titles are escaped for `mrkdwn`.

use crate::commands::{connect_url, escape, task_url};
use jiff::tz::TimeZone;
use jiff::{Timestamp, civil};
use model::Task;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use sync::{SavedMessage, Source, Template, TemplateError, Wording};

/// The action id of the Home button that runs a full pass.
pub const SYNC_ALL: &str = "home_sync_all";
/// The action id of the link to OpenTodo: Slack reports its click, which asks for nothing.
pub const OPEN_OPENTODO: &str = "open_opentodo";
/// The action id of the button that opens the template window, and the window's `callback_id`.
pub const TASK_TEMPLATE: &str = "task_template";
/// The action id of the button that starts a re-import: open tasks made from Slack get today's wording and the Inbox.
pub const REIMPORT: &str = "reimport";
/// What Slack's confirm dialog of the re-import says before anything is done.
const REIMPORT_WARNING: &str = "Заголовки и описания открытых задач, сделанных из Slack, будут переписаны по текущему \
                                шаблону, а сами задачи переедут во «Входящие». Ручные правки этих текстов пропадут. \
                                Выполненные задачи не изменятся.";
/// The `block_id` and `action_id` of the window's title input.
pub const TITLE: &str = "title";
/// The `block_id` and `action_id` of the window's description input.
pub const DESCRIPTION: &str = "description";

/// The newest tasks the Home tab lists.
pub const RECENT_TASKS: usize = 5;
/// The longest template sources the service takes, in characters; `sync::Template::parse` holds the same limits.
const TITLE_LIMIT: usize = 300;
const DESCRIPTION_LIMIT: usize = 2000;

const INTRO: &str = "Это приложение делает задачи OpenTodo из сообщений Slack и сверяет ваши To-dos Slack с задачами \
                     OpenTodo. Чтобы начать, подключите OpenTodo.";
const HOW_TO: &str = "*Как пользоваться*\n\
    • *Добавить в OpenTodo* в меню сообщения: задача из сообщения во «Входящих».\n\
    • *Sync с OpenTodo* в меню сообщения: задача сообщения, если её нет, и сверка To-dos с задачами.\n\
    • *Sync all с OpenTodo* среди ярлыков или кнопка *Sync all* выше: сверка всех To-dos с задачами.\n\
    • Сохранённое сообщение («Save for later») тоже становится задачей.";
const PLACEHOLDERS: &str = "Подстановки: `{date}` `{channel}` `{author}` `{short-text}` `{text}` `{link}`; в заголовке \
                            только первые четыре. Чтобы написать саму фигурную скобку, удвойте её: `{{`. Очистите оба \
                            поля, чтобы вернуть стандартный шаблон.";
const ALL_PLACEHOLDERS: &str = "{date}, {channel}, {author}, {short-text}, {text}, {link}";
const TITLE_PLACEHOLDERS: &str = "{date}, {channel}, {author}, {short-text}";

/// The sample message the Home tab renders the person's template on.
const SAMPLE_TEXT: &str = "Позвонить Бобу\nДо пятницы, про бюджет";
const SAMPLE_AUTHOR: &str = "Анна";
const SAMPLE_CHANNEL: &str = "#general";
/// 2026-12-12 12:00 UTC, for a zone that cannot place noon of that day.
const SAMPLE_UTC_NOON: i64 = 1_797_076_800;

/// What the Home tab of a connected person shows.
pub struct Page<'a> {
    /// The origin people open OpenTodo at.
    pub origin: &'a str,
    /// The service's zone, for the time of the last pass.
    pub tz: &'a TimeZone,
    /// When the last full pass of this process ended, and its summary as Sync all words it.
    pub last_pass: Option<(Timestamp, &'a str)>,
    pub tasks: Listed<'a>,
    /// The person's template sources; `None` is the standard template.
    pub template: Shown<'a>,
    /// The template rendered on the sample message ([`example`]).
    pub example: &'a (String, Option<String>),
}

/// The person's tasks, as far as OpenTodo could list them.
pub enum Listed<'a> {
    Tasks(&'a [Task]),
    Failed,
}

/// The person's template, as far as the store could read it.
pub enum Shown<'a> {
    Standard,
    Own(&'a store::Template),
    Unreadable,
}

/// What a submitted template window asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Submitted {
    /// Both fields empty, or the standard texts: the person's template is removed.
    Standard,
    /// A template that parses, as typed.
    Own(store::Template),
}

/// The Home tab of someone the app cannot work for: `text` (why) and the one button that opens the connect page.
pub fn not_connected(text: &str, origin: &str) -> Value {
    let connect = link_button("Подключить", crate::commands::CONNECT, &connect_url(origin));
    json!({
        "type": "home",
        "blocks": [section(&escape(text)), { "type": "actions", "elements": [connect] }],
    })
}

/// [`not_connected`] with what the app does, for someone who never connected.
pub fn stranger(origin: &str) -> Value {
    not_connected(INTRO, origin)
}

/// The Home tab of a connected person.
pub fn connected(page: &Page<'_>) -> Value {
    let mut status = "Подключено.".to_owned();
    if let Some((at, summary)) = page.last_pass {
        status.push_str(&format!("\nПоследняя сверка {}. {}", wall_time(at, page.tz), summary));
    }
    let mut blocks = vec![
        json!({ "type": "header", "text": plain("OpenTodo") }),
        section(&status),
        json!({
            "type": "actions",
            "elements": [
                action_button("Sync all", SYNC_ALL, ""),
                link_button("Открыть OpenTodo", OPEN_OPENTODO, page.origin),
                link_button("Подключить заново", crate::commands::CONNECT, &connect_url(page.origin)),
                action_button("Шаблон задачи", TASK_TEMPLATE, ""),
                reimport_button(),
            ],
        }),
        json!({ "type": "divider" }),
        section("*Последние задачи*"),
    ];
    match page.tasks {
        Listed::Failed => blocks.push(section("Не получилось загрузить задачи. Попробуйте позже.")),
        Listed::Tasks(tasks) => {
            let recent = recent(tasks);
            if recent.is_empty() {
                blocks.push(section("Пока нет задач из Slack."));
            }
            for task in recent {
                blocks.push(section(&fit(&task.title, 1000)));
                blocks.push(json!({
                    "type": "actions",
                    "elements": [
                        link_button("Открыть", crate::commands::OPEN_TASK, &task_url(page.origin, &task.id)),
                        action_button("Выполнено", crate::commands::TASK_DONE, &task.id),
                    ],
                }));
            }
        }
    }
    blocks.push(json!({ "type": "divider" }));
    match page.template {
        Shown::Standard => blocks.push(section("*Ваш шаблон*\nСтандартный")),
        Shown::Unreadable => blocks.push(section("*Ваш шаблон*\nНе получилось прочитать. Попробуйте позже.")),
        Shown::Own(template) => {
            blocks.push(section(&format!("*Ваш шаблон*\nЗаголовок:\n{}", code(&template.title, 2500))));
            blocks.push(section(&format!("Описание:\n{}", code(&template.description, 2900))));
        }
    }
    let (title, description) = page.example;
    let description = description.as_deref().map_or_else(|| "_без описания_".to_owned(), |text| code(text, 2300));
    blocks.push(section(&format!(
        "*Пример* на сообщении Анны в {SAMPLE_CHANNEL}\nЗаголовок:\n{}\nОписание:\n{description}",
        code(title, 600),
    )));
    blocks.push(json!({ "type": "divider" }));
    blocks.push(section(HOW_TO));
    json!({ "type": "home", "blocks": blocks })
}

/// The tasks the Home tab lists: this service's own (origin provider `slack`), neither completed nor in the Trash,
/// the newest first, at most [`RECENT_TASKS`].
pub fn recent(tasks: &[Task]) -> Vec<&Task> {
    let mut live: Vec<&Task> = tasks
        .iter()
        .filter(|task| task.completed_at.is_none() && task.deleted_at.is_none())
        .filter(|task| task.origin.as_ref().is_some_and(|origin| origin.provider.as_deref() == Some("slack")))
        .collect();
    live.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.id.cmp(&a.id)));
    live.truncate(RECENT_TASKS);
    live
}

/// `template` rendered on the sample message: written by Анна in #general on 2026.12.12 (in `tz`), its link the one
/// into the Slack app.
pub fn example(template: &Template, tz: &TimeZone) -> (String, Option<String>) {
    let noon = civil::date(2026, 12, 12).at(12, 0, 0, 0);
    let seconds = tz.to_ambiguous_timestamp(noon).compatible().map_or(SAMPLE_UTC_NOON, |at| at.as_second());
    let message = SavedMessage {
        channel_id: "C0SAMPLE".to_owned(),
        message_ts: format!("{seconds}.000100"),
        text: SAMPLE_TEXT.to_owned(),
        permalink: None,
        source: Source { author: Some(SAMPLE_AUTHOR.to_owned()), channel: Some(SAMPLE_CHANNEL.to_owned()) },
    };
    let names = BTreeMap::new();
    let wording = Wording { team_id: "T0SAMPLE", names: &names, tz, app_links: true, template };
    let task = sync::task_for_message(&message, &wording);
    (task.title, task.description)
}

/// The template window, its two inputs filled with `title` and `description`.
pub fn template_window(title: &str, description: &str) -> Value {
    json!({
        "type": "modal",
        "callback_id": TASK_TEMPLATE,
        "title": plain("Шаблон задачи"),
        "submit": plain("Сохранить"),
        "close": plain("Отмена"),
        "blocks": [
            input(TITLE, "Заголовок", title, false),
            input(DESCRIPTION, "Описание", description, true),
            { "type": "context", "elements": [{ "type": "mrkdwn", "text": PLACEHOLDERS }] },
        ],
    })
}

/// What a submitted template window asks for, or the errors to show by input `block_id`. Each field is checked
/// against the other's standard text, so an error lands under the field it came from, and both fields' errors show
/// at once.
pub fn read_template(
    values: &BTreeMap<String, BTreeMap<String, String>>,
) -> core::result::Result<Submitted, BTreeMap<String, String>> {
    let field = |block: &str| values.get(block).and_then(|by_action| by_action.get(block)).cloned().unwrap_or_default();
    let (title, description) = (field(TITLE), field(DESCRIPTION));
    let cleared = title.trim().is_empty() && description.trim().is_empty();
    let standard = title.trim() == Template::STANDARD_TITLE && description.trim() == Template::STANDARD_DESCRIPTION;
    if cleared || standard {
        return core::result::Result::Ok(Submitted::Standard);
    }
    let mut errors = BTreeMap::new();
    let title_checked = Template::parse(&title, Template::STANDARD_DESCRIPTION);
    if let core::result::Result::Err(error) = title_checked {
        errors.insert(TITLE.to_owned(), title_error(&error, &title));
    }
    let description_checked = Template::parse(Template::STANDARD_TITLE, &description);
    if let core::result::Result::Err(error) = description_checked {
        errors.insert(DESCRIPTION.to_owned(), description_error(&error));
    }
    if errors.is_empty() {
        core::result::Result::Ok(Submitted::Own(store::Template { title, description }))
    } else {
        core::result::Result::Err(errors)
    }
}

fn title_error(error: &TemplateError, title: &str) -> String {
    match error {
        TemplateError::UnknownPlaceholder(word) => {
            format!("Нет подстановки {{{word}}}. В заголовке можно: {TITLE_PLACEHOLDERS}.")
        }
        TemplateError::NotInTitle(word) => {
            format!("{{{word}}} нельзя в заголовке. В заголовке можно: {TITLE_PLACEHOLDERS}.")
        }
        TemplateError::Unclosed => unclosed(),
        TemplateError::BadTitle if title.trim().is_empty() => "Заголовок не может быть пустым.".to_owned(),
        TemplateError::BadTitle => "Заголовок должен быть одной строкой.".to_owned(),
        TemplateError::TooLong => format!("Заголовок длиннее {TITLE_LIMIT} символов."),
    }
}

fn description_error(error: &TemplateError) -> String {
    match error {
        TemplateError::UnknownPlaceholder(word) => format!("Нет подстановки {{{word}}}. Можно: {ALL_PLACEHOLDERS}."),
        TemplateError::Unclosed => unclosed(),
        TemplateError::TooLong => format!("Описание длиннее {DESCRIPTION_LIMIT} символов."),
        // Parsed against the standard title, the description raises neither.
        TemplateError::NotInTitle(_) | TemplateError::BadTitle => "Описание не подходит.".to_owned(),
    }
}

fn unclosed() -> String {
    "Не закрыта фигурная скобка «{». Чтобы написать саму скобку, удвойте её: {{.".to_owned()
}

/// `at` in `tz` as `YYYY.MM.DD HH:MM`.
fn wall_time(at: Timestamp, tz: &TimeZone) -> String {
    let wall = tz.to_datetime(at);
    format!("{:04}.{:02}.{:02} {:02}:{:02}", wall.year(), wall.month(), wall.day(), wall.hour(), wall.minute())
}

/// `raw` escaped for `mrkdwn`, at most `max` characters: a longer text is cut and ends with `…`.
fn fit(raw: &str, max: usize) -> String {
    let budget = max.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0_usize;
    for ch in raw.chars() {
        let piece = escape(ch.encode_utf8(&mut [0_u8; 4]));
        let len = piece.chars().count();
        if used.saturating_add(len) > budget {
            out.push('…');
            return out;
        }
        used = used.saturating_add(len);
        out.push_str(&piece);
    }
    out
}

/// `raw` in a code block, cut to fit `max` characters with the fences; an empty text reads `_пусто_`.
fn code(raw: &str, max: usize) -> String {
    if raw.is_empty() {
        return "_пусто_".to_owned();
    }
    format!("```{}```", fit(raw, max.saturating_sub(6)))
}

fn plain(text: &str) -> Value {
    json!({ "type": "plain_text", "text": text })
}

fn section(text: &str) -> Value {
    json!({ "type": "section", "text": { "type": "mrkdwn", "text": text } })
}

fn action_button(label: &str, action_id: &str, value: &str) -> Value {
    let mut button = serde_json::Map::new();
    button.insert("type".to_owned(), json!("button"));
    button.insert("text".to_owned(), plain(label));
    button.insert("action_id".to_owned(), json!(action_id));
    if !value.is_empty() {
        button.insert("value".to_owned(), json!(value));
    }
    Value::Object(button)
}

/// «Переимпортировать задачи», behind Slack's confirm dialog: the click reaches the service only once the person
/// confirms what will be rewritten.
fn reimport_button() -> Value {
    json!({
        "type": "button",
        "text": plain("Переимпортировать задачи"),
        "action_id": REIMPORT,
        "confirm": {
            "title": plain("Переимпортировать задачи?"),
            "text": plain(REIMPORT_WARNING),
            "confirm": plain("Переимпортировать"),
            "deny": plain("Отмена"),
        },
    })
}

fn link_button(label: &str, action_id: &str, url: &str) -> Value {
    json!({ "type": "button", "text": plain(label), "action_id": action_id, "url": url })
}

fn input(block_id: &str, label: &str, initial: &str, multiline: bool) -> Value {
    let mut element = serde_json::Map::new();
    element.insert("type".to_owned(), json!("plain_text_input"));
    element.insert("action_id".to_owned(), json!(block_id));
    element.insert("multiline".to_owned(), json!(multiline));
    // Slack refuses an empty initial value.
    if !initial.is_empty() {
        element.insert("initial_value".to_owned(), json!(initial));
    }
    json!({ "type": "input", "block_id": block_id, "optional": true, "label": plain(label), "element": element })
}
