//! One pass: read both sides, plan, send. A failure of one item never stops the others, and a pass that cannot
//! read a side sends nothing.

use crate::config::Zone;
use erris::prelude::*;
use jiff::Timestamp;
use std::collections::BTreeMap;
use sync::{Context, PairChange, Plan};

/// A dry run's stand-in for the id of a project or field a real pass would make first.
const MISSING: &str = "(not made yet)";

pub struct Sides {
    pub slack: slack::Client,
    pub opentodo: opentodo::Client,
    pub project_name: String,
    pub field_name: String,
    pub zone: Zone,
    pub dry_run: bool,
    /// Slack user ids to names, looked up once per process; `None` for an id Slack could not name, so it is not
    /// asked about on every pass.
    pub names: tokio::sync::Mutex<BTreeMap<String, Option<String>>>,
}

/// What a pass did, for the log line and the health answer.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub created: usize,
    pub to_slack: usize,
    pub to_opentodo: usize,
    pub skipped: usize,
    pub failed: usize,
}

impl Sides {
    pub async fn pass(&self) -> erris::Result<Outcome> {
        // Looked up on every pass: a project or field removed by hand is made again instead of failing forever.
        // A dry run writes nothing, these two included: what is missing gets a name that says so.
        let (project_id, field_id) = if self.dry_run {
            let project = self.opentodo.find_project(&self.project_name).await.wrap_report("finding the project")?;
            let field = self.opentodo.find_text_field(&self.field_name).await.wrap_report("finding the sync field")?;
            (project.unwrap_or_else(|| MISSING.to_owned()), field.unwrap_or_else(|| MISSING.to_owned()))
        } else {
            let project = self.opentodo.ensure_project(&self.project_name).await.wrap_report("finding the project")?;
            let field =
                self.opentodo.ensure_text_field(&self.field_name).await.wrap_report("finding the sync field")?;
            (project, field)
        };
        let todos = self.slack.list_all().await.wrap_report("listing the Slack to-dos")?;
        let tasks = self.opentodo.list_tasks().await.wrap_report("listing the OpenTodo tasks")?;
        let names = self.names_for(&todos).await;
        let ctx = Context {
            names: &names,
            project_id: &project_id,
            field_id: &field_id,
            tz: &self.zone.tz,
            tz_name: &self.zone.name,
            default_time: self.zone.default_time,
            now_ms: Timestamp::now().as_millisecond(),
        };
        let plan = sync::plan(&todos, &tasks, &ctx);
        for skip in &plan.skipped {
            tracing::debug!(todo = ?skip.todo_id, task = ?skip.task_id, reason = ?skip.reason, "left alone");
        }
        if self.dry_run {
            return Ok(describe(&plan));
        }
        Ok(self.send(&plan).await)
    }

    /// The names of the users the to-dos mention. A lookup that fails leaves the id in the text: a task with an
    /// id in its title is better than no task.
    async fn names_for(&self, todos: &[model::SlackTodo]) -> BTreeMap<String, String> {
        let mut known = self.names.lock().await;
        let mut complained = false;
        for id in todos.iter().flat_map(|todo| sync::mentioned_users(&todo.title)) {
            if known.contains_key(&id) {
                continue;
            }
            let looked_up = self.slack.user_name(&id).await;
            let name = match looked_up {
                Ok(name) => name,
                Err(report) => {
                    // One line per pass, not one per mention: without the scope every lookup fails alike.
                    if !complained {
                        tracing::warn!(user = %id, error = ?report, "a mentioned user could not be named");
                        complained = true;
                    }
                    None
                }
            };
            known.insert(id, name);
        }
        known.iter().filter_map(|(id, name)| name.clone().map(|name| (id.clone(), name))).collect()
    }

    async fn send(&self, plan: &Plan) -> Outcome {
        let mut outcome = Outcome { skipped: plan.skipped.len(), ..Outcome::default() };
        for task in &plan.create {
            let created = self.opentodo.create_task(task).await;
            match created {
                Ok(made) => {
                    tracing::info!(task = %made.id, todo = ?task.origin.id, "task created from a to-do");
                    outcome.created += 1;
                }
                Err(report) => {
                    tracing::warn!(todo = ?task.origin.id, error = ?report, "creating a task failed");
                    outcome.failed += 1;
                }
            }
        }
        for pair in &plan.pairs {
            self.send_pair(pair, &mut outcome).await;
        }
        outcome
    }

    /// Slack first: were the task to remember a change Slack then refused, the next pass would read Slack's old
    /// state as a change made there and undo the task.
    async fn send_pair(&self, pair: &PairChange, outcome: &mut Outcome) {
        if let Some(update) = &pair.slack {
            let sent = self.slack.update(&pair.todo_id, update).await;
            if let Err(report) = sent {
                tracing::warn!(todo = %pair.todo_id, task = %pair.task_id, error = ?report, "to-do update failed");
                outcome.failed += 1;
                // What Slack itself changed still reaches the task; the refused change is planned again next pass.
                if let Some(patch) = &pair.task_if_refused {
                    self.patch(pair, patch, outcome).await;
                }
                return;
            }
            tracing::info!(todo = %pair.todo_id, task = %pair.task_id, ?update, "to-do updated");
            outcome.to_slack += 1;
        }
        if let Some(patch) = &pair.task {
            self.patch(pair, patch, outcome).await;
        }
    }

    async fn patch(&self, pair: &PairChange, patch: &model::TaskPatch, outcome: &mut Outcome) {
        let sent = self.opentodo.patch_task(&pair.task_id, patch).await;
        match sent {
            Ok(_) => {
                tracing::info!(todo = %pair.todo_id, task = %pair.task_id, ?patch, "task updated");
                outcome.to_opentodo += 1;
            }
            Err(report) => {
                tracing::warn!(todo = %pair.todo_id, task = %pair.task_id, error = ?report, "task update failed");
                outcome.failed += 1;
            }
        }
    }
}

/// A dry run's answer: the same counts, with every item logged and nothing sent.
fn describe(plan: &Plan) -> Outcome {
    for task in &plan.create {
        tracing::info!(todo = ?task.origin.id, title = %task.title, "dry run: would create a task");
    }
    for pair in &plan.pairs {
        let (todo, task) = (&pair.todo_id, &pair.task_id);
        tracing::info!(%todo, %task, slack = ?pair.slack, opentodo = ?pair.task, "dry run: would update");
    }
    Outcome {
        created: plan.create.len(),
        to_slack: plan.pairs.iter().filter(|pair| pair.slack.is_some()).count(),
        to_opentodo: plan.pairs.iter().filter(|pair| pair.task.is_some()).count(),
        skipped: plan.skipped.len(),
        failed: 0,
    }
}
