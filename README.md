# opentodo-slack-sync

Keeps one person's Slack **To-dos** tab and their [OpenTodo](https://github.com/OpenTodoApp/OpenTodo) tasks in
step: a to-do saved in Slack becomes a task, and completing or rescheduling either one moves the other.

## Why it looks like this

- **Slack's to-dos API works for one user at a time.** `todos.list`, `todos.create` and `todos.update` take a
  user token and act on the person who authorised it, so one instance serves one person.
- **No database.** The pair of a to-do and a task is the task's `origin` (`import` / `slack` / the to-do's id). What
  Slack said on the last pass is kept in one global custom text field of the task, because Slack keeps no
  modification time: without that memory "completed in OpenTodo" and "reopened in Slack" look the same. The price
  is one visible field on every task.
- **Polling, both sides.** Slack has no event for a to-do; reading both lists on every pass is simpler than a
  stream on one of them and loses nothing.
- **One instance per person.** Two at once can each make a task for the same new to-do, so a deployment runs one
  replica and stops the old one before it starts the new.
- **On doubt, nothing.** The service never deletes a task and never completes a to-do it is unsure about.

## What a pass does

| Situation | Result |
|---|---|
| A pending or snoozed to-do without a task | a task in the project, with the due time and a link to the message. Its title is the first line of the message, at most 200 characters, with Slack's link and mention markup read as text; a longer message is the task's description in full |
| A completed to-do without a task | nothing |
| Completed or reopened in Slack | the task follows |
| Completed or reopened in OpenTodo | the to-do follows |
| Due moved or cleared on one side | the other follows; a date-only task due reaches Slack at `DEFAULT_DUE_TIME` |
| Both sides changed the same thing | Slack wins |
| The task is in the Trash | its to-do is completed, once; the task is never made again. Reopened in Slack afterwards, the to-do stays open; taken back out of the Trash, the task reopens it |
| The task is in the Inbox | left alone: OpenTodo refuses custom fields there. Move it to any project |
| The task has no memory (the field was cleared) | the task is made to match Slack |
| A Salesforce to-do changed in OpenTodo | left alone: Slack does not let it change |
| The to-do is gone from Slack | the task is left alone |
| Two tasks claim one to-do | the older one is the pair, the other is left alone |

Limits:

- A title and a description are written once, when the task is made.
- A mention reads as the person's name when the token has the user scope `users:read`, and as the user id
  (`@U036D7P16HE`) without it or when the lookup fails on the pass that makes the task.
- A task purged from the Trash while its to-do is still pending is made again.
- A snooze is not carried over: a snoozed to-do counts as pending.
- A Slack due time inside the repeated hour of a clock change moves one hour earlier once.
- Every pass lists all of the person's to-dos, completed ones included, 50 to a request, and waits out Slack's
  rate limit; with thousands of them a pass takes minutes.
- When Slack refuses a change made in OpenTodo, the task keeps it, the log names the refusal on every pass, and
  what Slack itself changes still reaches the task.
- A to-do in a status this build does not know is passed by, with a warning.
- A task trashed while in the Inbox leaves its to-do as it is.
- When the Trash completed a to-do but the task could not be told so, a later reopening in Slack is undone once.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `SLACK_TOKEN` | required | a user token (`xoxp-…`) with the scopes `todos:read` and `todos:write`, and `users:read` for names in mentions |
| `SLACK_API_URL` | `https://slack.com/api` | |
| `OPENTODO_URL` | required | the server's address, e.g. `https://todo.example.com` |
| `OPENTODO_TOKEN` | required | an API token of the account (Settings → Integrations → API tokens, full access) |
| `OPENTODO_PROJECT` | `Slack` | the project new tasks are made in; made when missing |
| `OPENTODO_FIELD` | `Slack sync` | the global text field of the memory; made when missing |
| `TIMEZONE` | `UTC` | the IANA zone a Slack due time is written in on a task |
| `DEFAULT_DUE_TIME` | `09:00` | the wall time a date-only task due stands for in Slack |
| `POLL_SECONDS` | `60` | seconds between passes; fewer than 5 counts as 5 |
| `DRY_RUN` | `false` | log what a pass would send and send nothing |
| `LISTEN` | `0.0.0.0:8080` | the health endpoint |
| `LOG` | `info` | a `tracing` filter directive; `debug` also shows what was left alone and why |

## Commands

| Command | Does |
|---|---|
| `opentodo-slack-sync run` | passes on a timer until stopped |
| `opentodo-slack-sync once` | one pass; with `DRY_RUN=true` a preview |
| `opentodo-slack-sync probe` | lists the to-dos through the live API: checks the token and `todos:read` |
| `opentodo-slack-sync probe --write` | also makes a to-do and completes it: checks `todos:write` |

`/healthz` answers 200 while the process runs; `/readyz` answers 503 before the first pass and once none has read
both sides for three periods and a minute.

## First start

1. Create a Slack app from [slack-app-manifest.yaml](slack-app-manifest.yaml) (the user scopes `todos:read` and
   `todos:write`), install it to the workspace and take the User OAuth Token.
2. `probe`, then `probe --write`.
3. `once` with `DRY_RUN=true` and read what it would create.
4. `run`.

## Development

`mise install`, then `just check`. See [AGENTS.md](AGENTS.md).
