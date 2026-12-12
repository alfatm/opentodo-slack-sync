//! Tests of the Home tab and the template window: the views as pure functions of their inputs, then what the commands
//! do with them against the stand-ins and a store of its own (`just test-db`).

use crate::commands::Commands;
use crate::home::{self, Listed, Page, Shown, Submitted};
use crate::socket::{AnswerView, dispatch};
use crate::test_rig::{ORIGIN, Rig, button, old_task, rig, task, text, todo, until};
use crate::test_support::requests;
use axum::http::Method;
use erris::be;
use erris::prelude::*;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use model::{Origin, Task};
use serde_json::{Value, json};
use slack::Incoming;
use std::collections::BTreeMap;
use std::time::Duration;
use store::Store;
use sync::Template;

const LONG: Duration = Duration::from_secs(3600);
const CONNECT_URL: &str = "https://todo.example.com/api/slack-sync/connect";
const NONE_YET: &str = "Пока нет задач из Slack.";
const STANDARD_EXAMPLE_TITLE: &str = "2026.12.12 · #general · Анна: Позвонить Бобу";
const STANDARD_EXAMPLE_DESCRIPTION: &str = "[Открыть в Slack](slack://channel?team=T0SAMPLE&id=C0SAMPLE&message=\
                                            1797076800.000100)\n\n2026.12.12 · #general · Анна\n\nПозвонить Бобу\n\
                                            До пятницы, про бюджет";

type Buttons = Vec<(String, String, String)>;

/// Every button of a view, in order: `(label, action_id, value or url)`.
fn view_buttons(view: &Value) -> Buttons {
    let blocks = view.get("blocks").and_then(Value::as_array).cloned().unwrap_or_default();
    let field = |value: &Value, name: &str| value.get(name).and_then(Value::as_str).unwrap_or_default().to_owned();
    blocks
        .iter()
        .filter_map(|block| block.get("elements").and_then(Value::as_array))
        .flatten()
        .filter(|element| element.get("type").and_then(Value::as_str) == Some("button"))
        .map(|element| {
            let label = element.get("text").map(|text| field(text, "text")).unwrap_or_default();
            let target = element.get("url").map_or_else(|| field(element, "value"), |_| field(element, "url"));
            (label, field(element, "action_id"), target)
        })
        .collect()
}

/// The texts of a view's sections, in order.
fn sections(view: &Value) -> Vec<String> {
    let blocks = view.get("blocks").and_then(Value::as_array).cloned().unwrap_or_default();
    blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("section"))
        .filter_map(|block| block.get("text").and_then(|text| text.get("text")).and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn a_task(id: &str, created_at: i64, provider: Option<&str>) -> Task {
    Task {
        id: id.to_owned(),
        title: format!("Task {id}"),
        description: None,
        project_id: None,
        due: None,
        completed_at: None,
        deleted_at: None,
        created_at,
        origin: provider.map(|provider| {
            Origin { kind: "import".to_owned(), provider: Some(provider.to_owned()), id: None, url: None }
        }),
    }
}

fn the_buttons() -> Buttons {
    vec![
        button("Sync all", "home_sync_all", ""),
        button("Открыть OpenTodo", "open_opentodo", ORIGIN),
        button("Подключить заново", "connect", CONNECT_URL),
        button("Шаблон задачи", "task_template", ""),
        button("Переимпортировать задачи", "reimport", ""),
    ]
}

fn task_buttons(id: &str) -> Buttons {
    vec![button("Открыть", "open_task", &format!("{ORIGIN}/?task={id}")), button("Выполнено", "task_done", id)]
}

static UTC: TimeZone = TimeZone::UTC;

fn page<'a>(tasks: Listed<'a>, example: &'a (String, Option<String>)) -> Page<'a> {
    Page { origin: ORIGIN, tz: &UTC, last_pass: None, tasks, template: Shown::Standard, example }
}

fn standard_example() -> (String, Option<String>) {
    home::example(&Template::standard(), &TimeZone::UTC)
}

/// The tab of someone not connected says what the app does and has one button, the link to the connect page; the
/// "connect again" tab has the same button. Mutations: another button on it, the wrong address, the text left out.
#[test]
fn the_not_connected_view_has_only_the_connect_button() -> erris::Result<()> {
    for view in [home::stranger(ORIGIN), home::not_connected("Подключите заново.", ORIGIN)] {
        be::eq!(view.get("type"), Some(&json!("home")))?;
        be::eq!(view_buttons(&view), vec![button("Подключить", "connect", CONNECT_URL)])?;
    }
    let intro = sections(&home::stranger(ORIGIN));
    be::sure!(intro.iter().any(|text| text.contains("подключите OpenTodo")), "{intro:?}")?;
    be::eq!(sections(&home::not_connected("Подключите заново.", ORIGIN)), vec!["Подключите заново.".to_owned()])?;
    Ok(())
}

/// The connected tab has Sync all, the link to OpenTodo, the link to the connect page and the template button; the
/// status names the last pass, in the service's zone, only once there was one. Mutations: a button missing or with
/// the wrong id or address, the line shown without a pass, the time in UTC instead of the zone.
#[test]
fn the_connected_view_has_its_buttons_and_the_last_pass_only_after_one() -> erris::Result<()> {
    let example = standard_example();
    let view = home::connected(&page(Listed::Tasks(&[]), &example));
    be::eq!(view.get("type"), Some(&json!("home")))?;
    be::eq!(view_buttons(&view), the_buttons())?;
    let texts = sections(&view);
    be::eq!(texts.first().map(String::as_str), Some("Подключено."))?;
    be::sure!(!texts.iter().any(|text| text.contains("Последняя сверка")), "{texts:?}")?;

    let berlin = TimeZone::get("Europe/Berlin")?;
    let at: Timestamp = "2026-12-12T13:05:00Z".parse()?;
    let summary = "Сверено: новых задач — 2, отправлено в Slack — 1, обновлено в OpenTodo — 0.";
    let with_pass = Page { tz: &berlin, last_pass: Some((at, summary)), ..page(Listed::Tasks(&[]), &example) };
    let texts = sections(&home::connected(&with_pass));
    be::eq!(
        texts.first().map(String::as_str),
        Some(format!("Подключено.\nПоследняя сверка 2026.12.12 14:05. {summary}").as_str())
    )?;
    Ok(())
}

/// «Переимпортировать задачи» carries Slack's confirm dialog, in Russian: the titles and descriptions of open tasks
/// made from Slack are rewritten by the current template, hand edits of those texts are lost, the tasks move to the
/// Inbox, completed ones are not touched; within Slack's 300 characters. Mutations: the dialog dropped (one stray
/// click would rewrite every task), a part of the warning left out, a text over its limit.
#[test]
fn the_reimport_button_asks_before_anything_is_rewritten() -> erris::Result<()> {
    let example = standard_example();
    let view = home::connected(&page(Listed::Tasks(&[]), &example));
    let blocks = view.get("blocks").and_then(Value::as_array).cloned().unwrap_or_default();
    let button = blocks
        .iter()
        .filter_map(|block| block.get("elements").and_then(Value::as_array))
        .flatten()
        .find(|element| element.get("action_id") == Some(&json!("reimport")));
    let confirm = be::some!(button.and_then(|button| button.get("confirm")).cloned())?;
    let text = |name: &str| confirm.pointer(&format!("/{name}/text")).and_then(Value::as_str).unwrap_or_default();
    be::eq!(
        (text("title"), text("confirm"), text("deny")),
        ("Переимпортировать задачи?", "Переимпортировать", "Отмена")
    )?;
    let warning = text("text");
    for part in [
        "Заголовки и описания открытых задач, сделанных из Slack",
        "переписаны по текущему шаблону",
        "Ручные правки этих текстов пропадут",
        "переедут во «Входящие»",
        "Выполненные задачи не изменятся",
    ] {
        be::contains!(warning, part)?;
    }
    be::sure!(warning.chars().count() <= 300, "{warning}")?;
    Ok(())
}

/// The tab lists the five newest live tasks of this service, newest first, each with Открыть and Выполнено; a
/// completed task, one in the Trash and one of another origin are left out. With none it says so; when the tasks could
/// not be listed it says that, and the rest of the tab is still there. Mutations: the filter of completed, deleted
/// or foreign tasks dropped, the oldest first, more than five, the "none" line missing, the tab cut short on a failure.
#[test]
fn the_connected_view_lists_the_five_newest_live_tasks_of_slack() -> erris::Result<()> {
    let mut completed = a_task("k3", 3, Some("slack"));
    completed.completed_at = Some(10);
    let mut deleted = a_task("k5", 5, Some("slack"));
    deleted.deleted_at = Some(10);
    let tasks = vec![
        a_task("k1", 1, Some("slack")),
        a_task("k2", 2, Some("slack")),
        completed,
        a_task("k4", 4, Some("slack")),
        deleted,
        a_task("k6", 6, Some("slack")),
        a_task("k7", 7, Some("todoist")),
        a_task("k8", 8, None),
        a_task("k9", 9, Some("slack")),
        a_task("k10", 10, Some("slack")),
    ];
    let example = standard_example();
    let view = home::connected(&page(Listed::Tasks(&tasks), &example));
    let mut expected = the_buttons();
    for id in ["k10", "k9", "k6", "k4", "k2"] {
        expected.extend(task_buttons(id));
    }
    be::eq!(view_buttons(&view), expected)?;
    let titles: Vec<String> = sections(&view).into_iter().filter(|text| text.starts_with("Task ")).collect();
    be::eq!(titles, vec!["Task k10", "Task k9", "Task k6", "Task k4", "Task k2"])?;
    be::sure!(!sections(&view).iter().any(|text| text == NONE_YET), "a task list said none")?;

    let none = sections(&home::connected(&page(Listed::Tasks(&[]), &example)));
    be::sure!(none.iter().any(|text| text == NONE_YET), "{none:?}")?;

    let failed = home::connected(&page(Listed::Failed, &example));
    let texts = sections(&failed);
    be::sure!(texts.iter().any(|text| text == "Не получилось загрузить задачи. Попробуйте позже."), "{texts:?}")?;
    be::sure!(!texts.iter().any(|text| text == NONE_YET), "{texts:?}")?;
    be::sure!(texts.iter().any(|text| text.starts_with("*Ваш шаблон*")), "{texts:?}")?;
    be::sure!(texts.iter().any(|text| text.starts_with("*Как пользоваться*")), "{texts:?}")?;
    be::eq!(view_buttons(&failed), the_buttons())?;
    Ok(())
}

/// The template section reads «Стандартный» without a template of the person's own, and shows their two texts in code
/// blocks with one; under it the template is rendered on the sample message, its date taken in the service's zone
/// and its link into the Slack app. Mutations: the person's texts not shown or not escaped, the example rendered with
/// the standard template for a custom one, the sample's date read in UTC, a web link instead of the app link.
#[test]
fn the_template_section_shows_the_template_and_an_example() -> erris::Result<()> {
    let example = standard_example();
    be::eq!(example.0, STANDARD_EXAMPLE_TITLE)?;
    be::eq!(example.1.as_deref(), Some(STANDARD_EXAMPLE_DESCRIPTION))?;
    let texts = sections(&home::connected(&page(Listed::Tasks(&[]), &example)));
    be::sure!(texts.iter().any(|text| text == "*Ваш шаблон*\nСтандартный"), "{texts:?}")?;
    let shown = format!(
        "*Пример* на сообщении Анны в #general\nЗаголовок:\n```{STANDARD_EXAMPLE_TITLE}```\nОписание:\n```{}```",
        STANDARD_EXAMPLE_DESCRIPTION.replace('&', "&amp;"),
    );
    be::sure!(texts.contains(&shown), "{texts:?}")?;

    // At UTC+14 noon of the sample's day is still that day; read in UTC it would be the next one.
    let kiritimati = TimeZone::get("Pacific/Kiritimati")?;
    let far_east = home::example(&Template::standard(), &kiritimati);
    be::sure!(far_east.0.starts_with("2026.12.12 "), "{far_east:?}")?;

    let own = store::Template { title: "{short-text} <{author}>".to_owned(), description: "{text}".to_owned() };
    let parsed = be::some!(Template::parse(&own.title, &own.description).ok())?;
    let example = home::example(&parsed, &TimeZone::UTC);
    be::eq!(
        &example,
        &("Позвонить Бобу <Анна>".to_owned(), Some("Позвонить Бобу\nДо пятницы, про бюджет".to_owned()))
    )?;
    let custom = Page { template: Shown::Own(&own), ..page(Listed::Tasks(&[]), &example) };
    let texts = sections(&home::connected(&custom));
    be::sure!(
        texts.iter().any(|text| text == "*Ваш шаблон*\nЗаголовок:\n```{short-text} &lt;{author}&gt;```"),
        "{texts:?}"
    )?;
    be::sure!(texts.iter().any(|text| text == "Описание:\n```{text}```"), "{texts:?}")?;
    be::sure!(texts.iter().any(|text| text.contains("```Позвонить Бобу &lt;Анна&gt;```")), "{texts:?}")?;
    be::sure!(!texts.iter().any(|text| text.contains("Стандартный")), "{texts:?}")?;
    Ok(())
}

/// Over-long task titles, template texts and examples are cut, with «…», and the tab stays within Slack's limits: at
/// most 100 blocks and 3000 characters in a section, the escaping counted. Mutations: no cut, the cut counted before
/// escaping, a cut without its mark.
#[test]
fn long_texts_are_cut_and_the_view_stays_within_slacks_limits() -> erris::Result<()> {
    let tasks: Vec<Task> = (0..8)
        .map(|n| {
            let mut task = a_task(&format!("k{n}"), n, Some("slack"));
            task.title = "&".repeat(5000);
            task
        })
        .collect();
    let own = store::Template { title: "<".repeat(5000), description: "{text}\n".repeat(3000) };
    let example = ("&".repeat(10_000), Some("<".repeat(10_000)));
    let view = home::connected(&Page { template: Shown::Own(&own), ..page(Listed::Tasks(&tasks), &example) });
    let blocks = view.get("blocks").and_then(Value::as_array).map_or(0, Vec::len);
    be::sure!(blocks <= 100, "{blocks} blocks")?;
    let texts = sections(&view);
    for text in &texts {
        be::sure!(text.chars().count() <= 3000, "a section of {} characters", text.chars().count())?;
    }
    let titles: Vec<&String> = texts.iter().filter(|text| text.starts_with("&amp;")).collect();
    be::len!(titles, 5)?;
    for title in titles {
        be::sure!(title.ends_with('…'), "a cut title without its mark")?;
    }
    be::sure!(
        texts.iter().any(|text| text.starts_with("*Ваш шаблон*\nЗаголовок:\n```&lt;") && text.ends_with("…```")),
        "the title source"
    )?;
    be::sure!(
        texts.iter().any(|text| text.starts_with("Описание:\n```{text}") && text.ends_with("…```")),
        "the description source"
    )?;
    be::eq!(own.title.chars().count(), 5000)?;
    Ok(())
}

/// The window holds the two optional inputs filled with the texts given, the description multi-line, and the list of
/// placeholders; an empty text leaves its input empty rather than sending an empty value Slack refuses. Mutations:
/// the wrong block or callback id, the inputs required, the texts not filled in.
#[test]
fn the_template_window_is_filled_with_the_texts() -> erris::Result<()> {
    let window = home::template_window("{short-text}", "");
    be::eq!(window.get("type"), Some(&json!("modal")))?;
    be::eq!(window.get("callback_id"), Some(&json!("task_template")))?;
    be::eq!(window.pointer("/submit/text"), Some(&json!("Сохранить")))?;
    be::eq!(window.pointer("/close/text"), Some(&json!("Отмена")))?;
    be::eq!(window.pointer("/blocks/0/block_id"), Some(&json!("title")))?;
    be::eq!(window.pointer("/blocks/0/optional"), Some(&json!(true)))?;
    be::eq!(window.pointer("/blocks/0/label/text"), Some(&json!("Заголовок")))?;
    be::eq!(window.pointer("/blocks/0/element/action_id"), Some(&json!("title")))?;
    be::eq!(window.pointer("/blocks/0/element/initial_value"), Some(&json!("{short-text}")))?;
    be::eq!(window.pointer("/blocks/0/element/multiline"), Some(&json!(false)))?;
    be::eq!(window.pointer("/blocks/1/block_id"), Some(&json!("description")))?;
    be::eq!(window.pointer("/blocks/1/optional"), Some(&json!(true)))?;
    be::eq!(window.pointer("/blocks/1/label/text"), Some(&json!("Описание")))?;
    be::eq!(window.pointer("/blocks/1/element/multiline"), Some(&json!(true)))?;
    be::none!(window.pointer("/blocks/1/element/initial_value"))?;
    let help = window.pointer("/blocks/2/elements/0/text").and_then(Value::as_str).unwrap_or_default();
    for placeholder in ["{date}", "{channel}", "{author}", "{short-text}", "{text}", "{link}"] {
        be::sure!(help.contains(placeholder), "{placeholder} not listed")?;
    }
    Ok(())
}

fn values(title: &str, description: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let field = |block: &str, value: &str| (block.to_owned(), BTreeMap::from([(block.to_owned(), value.to_owned())]));
    BTreeMap::from([field("title", title), field("description", description)])
}

fn one_error(block: &str, message: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(block.to_owned(), message.to_owned())])
}

/// Each mistake lands under the input it came from, with what is wrong: an unknown placeholder by name, one the title
/// may not hold, an unclosed brace, an empty or multi-line title, a text over its limit; mistakes in both fields show
/// at once. Both fields cleared, or the standard texts, remove the template; anything else that parses is kept as
/// typed. Mutations: an error under the wrong input, the word or the limit left out, the second field's error lost,
/// the standard texts kept as a template of the person's own, a valid template refused.
#[test]
fn a_submitted_template_is_checked_field_by_field() -> erris::Result<()> {
    let title_only = "{date} · {channel} · {author}, {short-text}";
    let cases = [
        (
            "{nope}",
            "",
            one_error("title", "Нет подстановки {nope}. В заголовке можно: {date}, {channel}, {author}, {short-text}."),
        ),
        (
            "{text}",
            "",
            one_error(
                "title",
                "{text} нельзя в заголовке. В заголовке можно: {date}, {channel}, {author}, {short-text}.",
            ),
        ),
        (
            "{date",
            "",
            one_error("title", "Не закрыта фигурная скобка «{». Чтобы написать саму скобку, удвойте её: {{."),
        ),
        ("", "{text}", one_error("title", "Заголовок не может быть пустым.")),
        ("a\nb", "", one_error("title", "Заголовок должен быть одной строкой.")),
        (&*"a".repeat(301), "", one_error("title", "Заголовок длиннее 300 символов.")),
        (
            title_only,
            "{nope}",
            one_error(
                "description",
                "Нет подстановки {nope}. Можно: {date}, {channel}, {author}, {short-text}, {text}, {link}.",
            ),
        ),
        (
            title_only,
            "{link",
            one_error("description", "Не закрыта фигурная скобка «{». Чтобы написать саму скобку, удвойте её: {{."),
        ),
        (title_only, &*"a".repeat(2001), one_error("description", "Описание длиннее 2000 символов.")),
    ];
    for (title, description, errors) in cases {
        be::eq!(home::read_template(&values(title, description)), core::result::Result::Err(errors))?;
    }
    let both = be::err!(home::read_template(&values("{nope}", "{link")))?;
    be::eq!(both.keys().cloned().collect::<Vec<String>>(), vec!["description".to_owned(), "title".to_owned()])?;

    be::eq!(home::read_template(&values("", "")), core::result::Result::Ok(Submitted::Standard))?;
    be::eq!(home::read_template(&BTreeMap::new()), core::result::Result::Ok(Submitted::Standard))?;
    let standard = values(Template::STANDARD_TITLE, Template::STANDARD_DESCRIPTION);
    be::eq!(home::read_template(&standard), core::result::Result::Ok(Submitted::Standard))?;
    let own = store::Template { title: title_only.to_owned(), description: String::new() };
    be::eq!(home::read_template(&values(title_only, "")), core::result::Result::Ok(Submitted::Own(own)))?;
    Ok(())
}

/// Answers submitted windows for [`dispatch`], recording each answer and whether `U1`'s template was already stored
/// when it went out. It waits a little first, so work started before the answer would have landed by then.
struct Answers {
    store: Store,
    seen: Vec<(String, BTreeMap<String, String>, bool)>,
}

impl AnswerView for Answers {
    async fn answer_view(&mut self, envelope_id: &str, errors: &BTreeMap<String, String>) -> erris::Result<()> {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let stored = self.store.template("T1", "U1").await?.is_some();
        self.seen.push((envelope_id.to_owned(), errors.clone(), stored));
        Ok(())
    }
}

fn submitted(callback_id: &str, user: &str, title: &str, description: &str) -> Incoming {
    Incoming::ViewSubmitted {
        callback_id: callback_id.to_owned(),
        user_id: user.to_owned(),
        team_id: "T1".to_owned(),
        private_metadata: String::new(),
        values: values(title, description),
        envelope_id: format!("E{}", title.len()),
    }
}

impl Rig {
    async fn opened(&self, user: &str) {
        self.commands.handle(Incoming::HomeOpened { user_id: user.to_owned(), team_id: "T1".to_owned() }).await;
    }

    /// The last Home tab published.
    fn last_view(&self) -> erris::Result<(String, Value)> {
        be::some!(self.published().pop()).track()
    }

    /// Hands `incoming` on as the Socket Mode loop does, then waits until the Home tab was published `views` times.
    async fn submit(&self, answers: &mut Answers, incoming: Incoming, views: usize) -> erris::Result<()> {
        dispatch(incoming, &self.commands, answers).await?;
        be::sure!(until(|| self.published().len() == views).await, "{} tabs published", self.published().len())?;
        Ok(())
    }
}

/// Opening the Home tab publishes it for that person: the connected tab with their tasks, or the connect button for
/// someone not connected or acting from another workspace. Mutations: the tab published for another user, a stranger
/// shown the connected tab, the workspace not compared.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn opening_the_home_tab_publishes_it_for_that_person() -> erris::Result<()> {
    let rig = rig(LONG).await?;
    rig.connect("U1", "O1").await?;
    rig.world().tasks.push(task("k1", "Call Bob", "message:C1:1.1", None));
    rig.opened("U1").await;
    let (user, view) = rig.last_view()?;
    be::eq!(user, "U1")?;
    let mut expected = the_buttons();
    expected.extend(task_buttons("k1"));
    be::eq!(view_buttons(&view), expected)?;

    rig.opened("U9").await;
    let (user, view) = rig.last_view()?;
    be::eq!(user, "U9")?;
    be::eq!(view_buttons(&view), vec![button("Подключить", "connect", CONNECT_URL)])?;

    rig.commands.handle(Incoming::HomeOpened { user_id: "U1".to_owned(), team_id: "T2".to_owned() }).await;
    let (user, view) = rig.last_view()?;
    be::eq!(user, "U1")?;
    be::eq!(view_buttons(&view), vec![button("Подключить", "connect", CONNECT_URL)])?;
    be::len!(rig.published(), 3)?;
    Ok(())
}

/// The Home Sync all runs a full pass, answers by direct message as the shortcut does, and publishes the tab again with
/// the pass's time and numbers. Mutations: no pass, no answer, no new tab, the last pass not kept for the tab.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_home_sync_all_runs_a_pass_and_publishes_again() -> erris::Result<()> {
    let rig = rig(LONG).await?;
    rig.connect("U1", "O1").await?;
    rig.world().todos.push(todo("T1", "pending", "Call Bob", None));
    rig.opened("U1").await;
    let before = sections(&rig.last_view()?.1);
    be::eq!(before.first().map(String::as_str), Some("Подключено."))?;

    rig.commands.handle(rig.home_button("home_sync_all", "U1", "", Some("TR1"))).await;
    be::len!(rig.slack_calls("todos.list"), 1)?;
    let summary = "Сверено: новых задач — 1, отправлено в Slack — 0, обновлено в OpenTodo — 0.";
    let dms: Vec<String> = rig.slack_calls("chat.postMessage").iter().map(|seen| text(seen).to_owned()).collect();
    be::eq!(dms, vec![summary.to_owned()])?;
    be::len!(rig.published(), 2)?;
    let status = sections(&rig.last_view()?.1).into_iter().next().unwrap_or_default();
    be::sure!(status.starts_with("Подключено.\nПоследняя сверка "), "{status}")?;
    be::sure!(status.ends_with(summary), "{status}")?;
    Ok(())
}

/// A click on «Переимпортировать задачи» runs a full pass that rewrites the person's old task with today's wording and
/// moves it to the Inbox, answers by direct message with the count, and publishes the tab again; inside the cooldown
/// it lists nothing, rewrites nothing and says how long to wait. Mutations: the click passed by, no rewrite, the
/// count left out of the summary, the tab not published again, the cooldown not checked.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_reimport_button_rewrites_the_tasks_and_publishes_again() -> erris::Result<()> {
    let rig = rig(LONG).await?;
    rig.connect("U1", "O1").await?;
    rig.world().todos.push(todo("T1", "pending", "Call Bob", None));
    rig.world().tasks.push(old_task("k1", "Call Bob", "T1"));
    rig.ask_reimport("U1").await;
    let inbox = json!({ "title": "Call Bob", "description": "", "project_id": null, "section_id": null });
    be::eq!(rig.rewrites(), vec![("k1".to_owned(), inbox)])?;
    let summary = "Сверено: новых задач — 0, отправлено в Slack — 0, обновлено в OpenTodo — 0, переписано — 1.";
    let dms: Vec<String> = rig.slack_calls("chat.postMessage").iter().map(|seen| text(seen).to_owned()).collect();
    be::eq!(dms, vec![summary.to_owned()])?;
    be::len!(rig.published(), 1)?;
    let status = sections(&rig.last_view()?.1).into_iter().next().unwrap_or_default();
    be::sure!(status.ends_with(summary), "{status}")?;

    rig.ask_reimport("U1").await;
    be::len!(rig.slack_calls("todos.list"), 1)?;
    be::len!(rig.rewrites(), 1)?;
    let dms: Vec<String> = rig.slack_calls("chat.postMessage").iter().map(|seen| text(seen).to_owned()).collect();
    be::sure!(dms.last().is_some_and(|dm| dm.starts_with("Сверка была только что.")), "{dms:?}")?;
    be::len!(rig.published(), 2)?;
    Ok(())
}

/// The Home Выполнено completes the task with the person's token and publishes the tab again without the task, with
/// no reply address and no reply; the same button on a message still replies and publishes nothing. Mutations: the
/// Home click refused for lacking a reply address, the tab not published again, a message button publishing.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_home_done_completes_the_task_and_publishes_again() -> erris::Result<()> {
    let rig = rig(LONG).await?;
    rig.connect("U1", "O1").await?;
    rig.world().tasks.extend([task("k1", "Call Bob", "message:C1:1.1", None), task("k2", "Call Ann", "T2", None)]);
    rig.commands.handle(rig.home_button("task_done", "U1", "k1", Some("TR1"))).await;
    let patches: Vec<String> =
        requests(&rig.opentodo).into_iter().filter(|seen| seen.method == Method::PATCH).map(|seen| seen.path).collect();
    be::eq!(patches, vec!["/api/v1/tasks/k1".to_owned()])?;
    be::empty!(rig.replies())?;
    let (user, view) = rig.last_view()?;
    be::eq!(user, "U1")?;
    let mut expected = the_buttons();
    expected.extend(task_buttons("k2"));
    be::eq!(view_buttons(&view), expected)?;

    rig.commands.handle(rig.button("task_done", "U1", "k2")).await;
    be::len!(rig.replies(), 1)?;
    be::len!(rig.published(), 1)?;
    Ok(())
}

/// «Шаблон задачи» opens the window with the click's trigger, filled with the standard texts for someone without a
/// template and with theirs once they have one; a click without a trigger opens nothing. Mutations: the wrong
/// trigger, the person's texts not read, a window opened without a trigger.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn the_template_button_opens_the_window_with_the_persons_texts() -> erris::Result<()> {
    let rig = rig(LONG).await?;
    rig.connect("U1", "O1").await?;
    rig.commands.handle(rig.home_button("task_template", "U1", "", Some("TR1"))).await;
    rig.store
        .set_template(
            "T1",
            "U1",
            Some(&store::Template { title: "{short-text}".to_owned(), description: "{text}".to_owned() }),
        )
        .await?;
    rig.commands.handle(rig.home_button("task_template", "U1", "", Some("TR2"))).await;
    rig.commands.handle(rig.home_button("task_template", "U1", "", None)).await;
    let opened = rig.slack_calls("views.open");
    be::len!(opened, 2)?;
    let initial = |n: usize, block: usize| {
        let pointer = format!("/view/blocks/{block}/element/initial_value");
        opened.get(n).and_then(|seen| seen.body.pointer(&pointer)).cloned()
    };
    be::eq!(opened.first().and_then(|seen| seen.body.get("trigger_id")), Some(&json!("TR1")))?;
    be::eq!(initial(0, 0), Some(json!(Template::STANDARD_TITLE)))?;
    be::eq!(initial(0, 1), Some(json!(Template::STANDARD_DESCRIPTION)))?;
    be::eq!(opened.get(1).and_then(|seen| seen.body.get("trigger_id")), Some(&json!("TR2")))?;
    be::eq!(initial(1, 0), Some(json!("{short-text}")))?;
    be::eq!(initial(1, 1), Some(json!("{text}")))?;
    Ok(())
}

/// A submitted window is answered before anything is stored. One with a mistake is answered with it and stores
/// nothing; a valid one is stored as typed, the tab is published again, and the next task made by the message shortcut
/// is worded by it; the standard texts, or both fields cleared, remove it; another person's template is untouched; a
/// window this build does not know is answered with no errors. Mutations: the storing started before the answer, an
/// invalid template stored, the template cached so the next task misses it, the standard texts stored, the wrong
/// person's template touched, an unknown window answered with errors.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_submitted_template_is_answered_first_then_stored_and_words_the_next_task() -> erris::Result<()> {
    let rig = rig(LONG).await?;
    rig.connect("U1", "O1").await?;
    let theirs = store::Template { title: "{author}".to_owned(), description: String::new() };
    rig.store.set_template("T1", "U2", Some(&theirs)).await?;
    {
        let mut world = rig.world();
        world.authors.insert("1700000000.000100".to_owned(), json!({ "user": "UA" }));
        world.users.insert("UA".to_owned(), "Ann".to_owned());
    }
    let mut answers = Answers { store: rig.store.clone(), seen: Vec::new() };

    dispatch(submitted("task_template", "U1", "{nope}", ""), &rig.commands, &mut answers).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    be::none!(rig.store.template("T1", "U1").await?)?;
    be::empty!(rig.published())?;

    rig.submit(&mut answers, submitted("task_template", "U1", "{short-text} ({author})", "{text}"), 1).await?;
    let own = store::Template { title: "{short-text} ({author})".to_owned(), description: "{text}".to_owned() };
    be::eq!(rig.store.template("T1", "U1").await?, Some(own))?;
    rig.commands.handle(rig.message_shortcut("add_task", "U1", "1700000000.000100", "Call Bob")).await;
    be::eq!(rig.titles(), vec!["Call Bob (Ann)"])?;
    let description = rig.world().tasks.first().and_then(|made| made.get("description").cloned());
    be::eq!(description, Some(json!("Call Bob")))?;

    rig.submit(
        &mut answers,
        submitted("task_template", "U1", Template::STANDARD_TITLE, Template::STANDARD_DESCRIPTION),
        2,
    )
    .await?;
    be::none!(rig.store.template("T1", "U1").await?)?;
    rig.submit(&mut answers, submitted("task_template", "U1", "{short-text}", ""), 3).await?;
    be::some!(rig.store.template("T1", "U1").await?)?;
    rig.submit(&mut answers, submitted("task_template", "U1", "", ""), 4).await?;
    be::none!(rig.store.template("T1", "U1").await?)?;
    be::eq!(rig.store.template("T1", "U2").await?, Some(theirs))?;

    dispatch(submitted("other_window", "U1", "{nope}", ""), &rig.commands, &mut answers).await?;
    let nothing = BTreeMap::new();
    let first_error =
        one_error("title", "Нет подстановки {nope}. В заголовке можно: {date}, {channel}, {author}, {short-text}.");
    let expected = vec![
        ("E6".to_owned(), first_error, false),
        ("E23".to_owned(), nothing.clone(), false),
        (format!("E{}", Template::STANDARD_TITLE.len()), nothing.clone(), true),
        ("E12".to_owned(), nothing.clone(), false),
        ("E0".to_owned(), nothing.clone(), true),
        ("E6".to_owned(), nothing, false),
    ];
    be::eq!(answers.seen, expected)?;
    Ok(())
}

/// A full pass words the new task of a saved message's to-do by the person's template too. Mutation: the pass worded
/// with the standard template.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_full_pass_words_new_tasks_by_the_persons_template() -> erris::Result<()> {
    let rig = rig(LONG).await?;
    rig.connect("U1", "O1").await?;
    let own = store::Template { title: "{short-text} [{channel}]".to_owned(), description: String::new() };
    rig.store.set_template("T1", "U1", Some(&own)).await?;
    {
        let mut world = rig.world();
        world.todos.push(todo("T1", "pending", "Call Bob", Some(("C1", "1700000000.000100"))));
        world.channels.insert("C1".to_owned(), json!({ "name": "general" }));
    }
    rig.commands.handle(rig.home_button("home_sync_all", "U1", "", None)).await;
    be::eq!(rig.titles(), vec!["Call Bob [#general]"])?;
    Ok(())
}

/// A stored template that no longer parses (a hand edit) words the task the standard way rather than failing it.
/// Mutations: the task refused, the broken template used.
#[tokio::test]
#[ignore = "needs PostgreSQL: just test-db"]
async fn a_stored_template_that_does_not_parse_words_the_standard_way() -> erris::Result<()> {
    let rig = rig(LONG).await?;
    rig.connect("U1", "O1").await?;
    let broken = store::Template { title: "{nope}".to_owned(), description: "{text}".to_owned() };
    rig.store.set_template("T1", "U1", Some(&broken)).await?;
    rig.commands.handle(rig.message_shortcut("add_task", "U1", "1700000000.000100", "Call Bob")).await;
    be::eq!(rig.titles(), vec!["2023.11.14: Call Bob"])?;
    rig.opened("U1").await;
    let texts = sections(&rig.last_view()?.1);
    be::sure!(texts.iter().any(|text| text.contains("```{nope}```")), "{texts:?}")?;
    let standard_example = format!("```{STANDARD_EXAMPLE_TITLE}```");
    be::sure!(texts.iter().any(|text| text.contains(&standard_example)), "{texts:?}")?;
    Ok(())
}

/// [`Commands::view_errors`] answers the template window with its check and any other window with none. Mutation: an
/// unknown window answered with the template's errors.
#[test]
fn the_errors_of_a_window_depend_on_its_callback_id() -> erris::Result<()> {
    be::eq!(Commands::view_errors("task_template", &values("{nope}", "")).len(), 1)?;
    be::empty!(Commands::view_errors("other_window", &values("{nope}", "")))?;
    Ok(())
}
