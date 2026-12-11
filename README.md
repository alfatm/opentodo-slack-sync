# opentodo-slack-sync

Turns Slack messages into [OpenTodo](https://github.com/OpenTodoApp/OpenTodo) tasks and keeps a person's Slack
**To-dos** and their tasks in step when they ask for it.

## What a person does

| In Slack | What happens |
|---|---|
| **Добавить в OpenTodo** in a message's menu | a task for the message in their Inbox; a private reply with **Открыть**, **Выполнено**, **Убрать** |
| saves a message (the flag "Save for later") | the same task, without a reply |
| **Sync** in a message's menu | the message gets its task if it has none, then their to-dos and tasks are brought in step |
| **Sync all** among the global shortcuts | their to-dos and tasks are brought in step; the bot writes a summary |
| completes, reschedules or trashes a task in OpenTodo | its to-do in Slack follows within a minute |
| completes or reschedules a to-do in Slack | nothing until **Sync** or **Sync all** |

To get there, a person connects once: the bot writes to them after their first sign-in to OpenTodo, with a button
to the connect page: **Allow** in Slack, then **Завершить подключение**. Their to-dos and tasks are brought in
step once right after that. When somebody else's sync is running, a person's own waits its turn and the bot says
so.

## Why it looks like this

- **Slack's to-dos API works for one user at a time.** `todos.list`, `todos.create` and `todos.update` take a
  user token and act on the person who authorised it. No bot or admin token reads another person's to-dos, so
  each person allows the app once; that click cannot be removed.
- **The connect page lives on OpenTodo's own origin**, under `/api/slack-sync/`. OpenTodo hands an API token
  only to its signed-in user; a page of the same origin can ask for one in the person's browser, so nobody copies
  a token by hand. The price: this service receives OpenTodo's cookies on its requests and must be trusted like
  OpenTodo itself. It reads only its own two cookies.
- **Two things about that page follow from OpenTodo's service worker**, which controls the whole origin. The
  path is under `/api/` because the worker answers every other navigation with the app itself. And the page
  carries its script and style inside it, named in its policy by their hashes, because the worker answers a
  script or a stylesheet asked from a server address with an empty 404. Should OpenTodo's "refuse" mode be
  switched on, the worker would sandbox the page and the connect flow would stop working.
- **OpenTodo's OAuth was not usable**: its tokens work on the MCP endpoint only, and each person would have to
  switch on "Let AI apps and agents change my tasks" by hand.
- **The database holds connections and a memory, not tasks.** Who connected which Slack user to which OpenTodo
  account, both tokens sealed with the service's key (AES-256-GCM), who was invited, and what Slack said about
  each to-do on the last pass. Slack keeps no modification time, so without that memory "completed in OpenTodo"
  and "reopened in Slack" look the same. The pair of a to-do and a task is the task's `origin`; the memory was
  first kept in a custom field of the task, which showed on every task and could not be written in the Inbox.
- **Slack's to-dos are read only when a person asks.** Slack counts `todos.list` per app and workspace, not per
  person (about 50 a minute by its documentation, fewer in practice), and its Events API has no event for a to-do:
  a timer reading everybody's list every minute stopped scaling at a dozen people. What Slack does send is
  `star_added`, once, when a message is first saved; completing, reopening or rescheduling a to-do sends nothing.
  So a new task comes from a command or from that event, and what is done to a to-do in Slack afterwards reaches
  OpenTodo on **Sync**. This is also how the Slack apps of other task managers work: a message shortcut, not a
  mirror.
- **OpenTodo is watched, cheaply.** It is this service's neighbour and has no such limit: every minute the tasks of
  each person with paired to-dos are read and compared with the memory, and Slack hears only of what changed.
- **Commands arrive over Socket Mode**: one outbound WebSocket, so nothing of the service is public.
- **One replica.** Two at once would each answer the same command and each send the same invitation, so a
  deployment stops the old pod before it starts the new.
- **On doubt, nothing.** The service never deletes a task and never completes a to-do it is unsure about. A
  connection is switched off only after its token was refused in three rounds in a row, and never in a round
  where everybody's was: that is an outage, not a revoked token.

## What bringing in step does

A full pass, run by **Sync**, **Sync all** and a saved message, for the person who caused it:

| Situation | Result |
|---|---|
| A pending or snoozed to-do without a task | a task in the person's Inbox, with the due time and a link to the message. Its title is the first line of the message, at most 200 characters, with Slack's link and mention markup read as text; a longer message is the task's description in full. A task of a saved message starts its description with a link that opens the message in the Slack app, and its origin is the message's web address |
| A completed to-do without a task | nothing |
| Completed or reopened in Slack | the task follows |
| Completed or reopened in OpenTodo | the to-do follows |
| Due moved or cleared on one side | the other follows; a date-only task due reaches Slack at `DEFAULT_DUE_TIME` |
| Both sides changed the same thing | Slack wins |
| The task is in the Trash | its to-do is completed, once; the task is never made again. Reopened in Slack afterwards, the to-do stays open; taken back out of the Trash, the task reopens it |
| The pair has no memory (first pairing, a reconnect) | the two are merged: done on either side becomes done on both; a due only one side has is copied to the other; two different dues: Slack's; a task in the Trash leaves its to-do as it is |
| A Salesforce to-do changed in OpenTodo | left alone: Slack does not let it change |
| The to-do is gone from Slack | the task is left alone |
| Two tasks claim one to-do | the older one is the pair, the other is left alone |

Limits:

- A title and a description are written once, when the task is made.
- The link into the Slack app (`slack://…`) opens only for a person who allowed the scheme `slack` in OpenTodo:
  Settings → Integrations → Links to other apps. Until then it reads as text; the origin's web address works for
  everybody.
- A reconnect starts without memory; its pairs are merged as above, so whatever was reopened on one side on
  purpose while the other stayed done is completed again, a to-do and a task alike.
- Between two syncs a due changed on both sides ends as OpenTodo's: the watch sends the task's due without
  seeing Slack's.
- When Slack refuses a change the watch sent (a Salesforce to-do, a to-do deleted in Slack), the task keeps it and
  it is not sent again until the task changes or the person syncs.
- A mention reads as the person's name when the token has the user scope `users:read`, and as the user id
  (`@U036D7P16HE`) without it or when the lookup fails on the pass that makes the task.
- A task purged from the Trash while its to-do is still pending is made again.
- A snooze is not carried over: a snoozed to-do counts as pending.
- A Slack due time inside the repeated hour of a clock change moves one hour earlier once.
- Every pass lists all of a person's to-dos, completed ones included, 50 to a request, and waits out Slack's
  rate limit; with thousands of them a pass takes minutes.
- When Slack refuses a change made in OpenTodo, the task keeps it, the log names the refusal on every pass, and
  what Slack itself changes still reaches the task.
- A to-do in a status this build does not know is passed by, with a warning.
- When the Trash completed a to-do but that could not be remembered, the to-do is left alone from then on.
- A token OpenTodo made for a connection that was later replaced stays in the person's API tokens until they
  delete it.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `DATABASE_URL` | required | PostgreSQL; a database of its own |
| `ENCRYPTION_KEY` | required | 32 random bytes in base64 (`openssl rand -base64 32`); losing it loses every connection |
| `PUBLIC_URL` | required | the origin people open OpenTodo at, e.g. `https://todo.example.com` |
| `OPENTODO_URL` | required | the address this service reaches OpenTodo at; may be an internal one |
| `SLACK_CLIENT_ID`, `SLACK_CLIENT_SECRET` | required | the Slack app, see [slack-app-manifest.yaml](slack-app-manifest.yaml) |
| `SLACK_BOT_TOKEN` | unset | the bot token (`xoxb-…`): the summary of **Sync all**; with `OPENTODO_ADMIN_TOKEN` it turns invitations on |
| `OPENTODO_ADMIN_TOKEN` | unset | an API token of the owner or an admin with the scope `admin`: lists the accounts to invite |
| `INVITE_SECONDS` | `300` | seconds between invitation rounds, at least 60; a round invites at most 20 people |
| `SLACK_API_URL` | `https://slack.com/api` | |
| `SLACK_AUTHORIZE_URL` | `https://slack.com/oauth/v2/authorize` | |
| `TIMEZONE` | `UTC` | the IANA zone a Slack due time is written in on a task |
| `DEFAULT_DUE_TIME` | `09:00` | the wall time a date-only task due stands for in Slack |
| `SLACK_APP_TOKEN` | required | the app-level token (`xapp-…`, scope `connections:write`) of Socket Mode |
| `OPENTODO_POLL_SECONDS` | `60` | seconds between two looks at OpenTodo, at least 10 |
| `SYNC_COOLDOWN_SECONDS` | `30` | the shortest time between two full passes of one person |
| `DRY_RUN` | `false` | log what a pass, the watch and an invitation round would send, and send nothing; replies say so |
| `LISTEN` | `0.0.0.0:8080` | |
| `LOG` | `info` | a `tracing` filter directive; `debug` also shows what was left alone and why |

## What it serves

| Address | What |
|---|---|
| `/api/slack-sync/connect` | the connect page |
| `/api/slack-sync/slack/callback` | the redirect URL of the Slack app |
| `/healthz` | 200 while the process runs |
| `/readyz` | 503 before the first look at OpenTodo and once none has finished for three periods and four minutes |

The reverse proxy in front of OpenTodo sends `/api/slack-sync/` to this service and everything else to OpenTodo.

## First start

1. Create the Slack app from [slack-app-manifest.yaml](slack-app-manifest.yaml) with your host in its redirect
   URL, and install it to the workspace: that gives the client id and secret and the bot token.
2. Start the service without `SLACK_BOT_TOKEN`: nobody is invited yet. Open `/api/slack-sync/connect` yourself and
   connect; with `DRY_RUN=true` the log shows what would be made.
3. Set `SLACK_BOT_TOKEN` and `OPENTODO_ADMIN_TOKEN`: from the next round on, every account without a connection is
   invited once, twenty a round.

A person who was invited is not invited again, and neither is one whose connection was switched off: they open
the connect page again themselves.

## Development

`mise install`, then `just check`; `just test-db` runs the tests that need PostgreSQL, in a throwaway container.
See [AGENTS.md](AGENTS.md).
