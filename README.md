# opentodo-slack-sync

Turns Slack messages into [OpenTodo](https://github.com/OpenTodoApp/OpenTodo) tasks and keeps a person's Slack
**To-dos** and their tasks in step when they ask for it, and once a night for everybody.

## What a person does

| In Slack | What happens |
|---|---|
| **Add to OpenTodo** in a message's menu | a task for the message in their Inbox; a private reply with **Open**, **Done**, **Remove** |
| saves a message (the flag "Save for later") | the same task, without a reply |
| **Sync** in a message's menu | the message gets its task if it has none, then their to-dos and tasks are brought in step |
| **Sync all** among the global shortcuts | their to-dos and tasks are brought in step; the bot writes a summary |
| completes, reschedules or trashes a task in OpenTodo | its to-do in Slack follows within seconds; within a minute when `HOOKS_URL` is unset |
| completes, reschedules or removes a to-do in Slack | the task follows on **Sync** or **Sync all**, at the latest with the [nightly sync](#the-nightly-sync) |
| opens the app's **Home** tab | their connection and task template, see [The Home tab](#the-home-tab) |
| **Re-import tasks** on the Home tab, and confirms | their open tasks from Slack get today's wording and move to the Inbox, see [Re-import](#re-import) |

To get there, a person connects once: the bot writes to them after their first sign-in to OpenTodo, with a button
to the connect page: **Allow** in Slack, then **Finish connecting**. Their to-dos and tasks are brought in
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
  account, both tokens sealed with the service's key (AES-256-GCM), who was invited, what Slack said about each
  to-do on the last pass, and the [snapshots](#snapshots) of the nightly sync. Slack keeps no modification time, so without that memory "completed in OpenTodo"
  and "reopened in Slack" look the same. The pair of a to-do and a task is the task's `origin`; the memory was
  first kept in a custom field of the task, which showed on every task and could not be written in the Inbox.
- **Slack's to-dos are read when a person asks, and once a night for everybody.** Slack counts `todos.list` per
  app and workspace, not per person (about 50 a minute by its documentation, fewer in practice), and its Events API
  has no event for a to-do: a timer reading everybody's list every minute stopped scaling at a dozen people. What
  Slack does send is `star_added`, once, when a message is first saved; `star_removed` did not work, and completing,
  archiving, removing, reopening or rescheduling a to-do sends nothing. So a new task comes from a command or from
  that event, what is done to a to-do in Slack afterwards reaches OpenTodo on **Sync**, and the
  [nightly sync](#the-nightly-sync) reads every person's list once, paced inside Slack's limit, so it reaches
  OpenTodo by the next morning without anyone asking. This is also how the Slack apps of other task managers work: a
  message shortcut, not a mirror.
- **OpenTodo wakes the service per change.** Each connected person has an OpenTodo webhook, and a change of one of
  their tasks reaches Slack seconds later. Reading every task of every person each minute, as the service first did,
  grows with people times tasks whether anything changed or not; a webhook costs one request per change. The old
  watch stays as a rare safety net, see [OpenTodo's webhooks](#opentodos-webhooks).
- **Commands arrive over Socket Mode**: one outbound WebSocket. The one public part of the service is the path
  OpenTodo delivers to, on a listener of its own.
- **One replica.** Two at once would each answer the same command and each send the same invitation, so a
  deployment stops the old pod before it starts the new.
- **On doubt, nothing.** The service never deletes a task and never completes a to-do it is unsure about. A
  connection is switched off only after its token was refused in three rounds in a row, and never in a round
  where everybody's was: that is an outage, not a revoked token.

## What bringing in step does

A full pass, run by **Sync**, **Sync all** and a saved message for the person who caused it, and by the
[nightly sync](#the-nightly-sync) for everybody:

| Situation | Result |
|---|---|
| A pending or snoozed to-do without a task | a task in the person's Inbox, with the due time, worded as in [How a task is worded](#how-a-task-is-worded); a task of a saved message carries, as its origin, a link that opens the message in the Slack app when the person's OpenTodo allows such links (see [the link](#how-a-task-is-worded)), else the message's web address. When Slack limits the lookups, the to-do of a message waits for the next pass |
| A completed to-do without a task | nothing |
| Completed or reopened in Slack | the task follows |
| Completed or reopened in OpenTodo | the to-do follows |
| Due moved or cleared on one side | the other follows; a date-only task due reaches Slack at `DEFAULT_DUE_TIME` |
| Both sides changed the same thing | Slack wins |
| The task is in the Trash | its to-do is completed, once; the task is never made again. Reopened in Slack afterwards, the to-do stays open; taken back out of the Trash, the task reopens it |
| The pair has no memory (first pairing, a reconnect) | the two are merged: done on either side becomes done on both; a due only one side has is copied to the other; two different dues: Slack's; a task in the Trash leaves its to-do as it is |
| A Salesforce to-do changed in OpenTodo | left alone: Slack does not let it change |
| The to-do is gone from Slack (completed, archived or removed in Later) | the task is completed, once, when the service remembers the pair with the to-do open; see [A to-do gone from Slack](#a-to-do-gone-from-slack) |
| The message is saved to Later again: a new to-do for the same task | as a reopen in Slack: see [A to-do gone from Slack](#a-to-do-gone-from-slack) |
| Two tasks claim one to-do | the older one is the pair, the other is left alone |

Limits:

- A title and a description are written once, when the task is made; only a [re-import](#re-import) the person asks
  for writes them again.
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
- A to-do in a status this build does not know is passed by, with a warning; while Slack lists one, the pass
  completes no task for a to-do gone from the list.
- When the Trash completed a to-do but that could not be remembered, the to-do is left alone from then on.
- A token OpenTodo made for a connection that was later replaced stays in the person's API tokens until they
  delete it.

### A to-do gone from Slack

Completing, archiving or removing a to-do in Slack's Later takes it off the person's list and sends no word. A
to-do the service saw cannot vanish unless its owner removed it, so every full pass, asked for or nightly, completes
the task of a to-do that is no longer listed:

| Case | Result |
|---|---|
| the service remembers the pair, in the current connection, with its to-do open, and Slack's list was read whole | the task is completed and the to-do remembered done; the log says `task completed: its to-do is gone from Slack` |
| Slack's list held a to-do in a status this build cannot read | nothing is completed that pass: the missing to-do may be that one |
| the task names the to-do only by its origin: no pair remembered, as after a reconnect | the task is left alone |
| a pair of the task is remembered done: the rule completed it before, and the person reopened it | the task stays open: it is completed once |
| the to-do is listed open again | the task reopens, as for any to-do reopened in Slack |
| the message is saved to Later again: Slack makes a new to-do, which the same task claims | the new to-do takes "done" from the gone pair, so a task completed for the old to-do reopens instead of the new to-do being completed in Slack; the new pair replaces the gone one, and the due is merged as for a pair without memory |
| the task is completed already, or in the Trash | nothing is sent; the pair is remembered done |

- **Not by the origin alone.** Every task of this service names its to-do; read alone, that would complete at once
  every task of a person who connected another Slack account, and complete again a task the person reopened.

## The Home tab

The app's **Home** tab in Slack is drawn again each time the person opens it, and after anything they do on it.

| The person | The tab shows |
|---|---|
| not connected, or acting from another workspace | what the app does and **Connect**, the link to the connect page |
| connected | the parts below |

| Part | What it holds |
|---|---|
| Status | **Connected.**, and once this process has run a full pass for them, its time (`YYYY.MM.DD HH:MM` in `TIMEZONE`) and the summary **Sync all** writes. Kept in memory: after a restart the line is gone until the next pass |
| Buttons | **Sync all**: what the shortcut does, its answers still by direct message; **Go to OpenTodo**; **Connect again**, the connect page; **Task template**, the template window; **Re-import tasks**, after Slack's confirm dialog: **Sync all** that starts a [re-import](#re-import) |
| Your template | the person's title and description texts, or "Standard", and the template rendered on a sample message |
| How to use | the two message shortcuts, **Sync all** and a saved message |

Long template texts are cut for display only: Slack takes at most 3000 characters in a section.

## How a task is worded

A task made from a message (**Add to OpenTodo**, **Sync**, a saved message, any to-do of a message) is worded by
the person's task template: a title and a description, each a text with placeholders. **Task template** on the Home
tab edits it; each person has their own, and it outlives a reconnect.

| Placeholder | What it holds | In the title |
|---|---|---|
| `{date}` | when the message was written, the day as `YYYY.MM.DD` in the service's `TIMEZONE` | yes |
| `{channel}` | `#name` for a channel; `@` and the other person's name for a direct conversation, so its two people see each other's name | yes |
| `{author}` | the name Slack shows for the person, or the name a bot or an integration posted under | yes |
| `{short-text}` | the message's first line, at most 200 characters, with Slack's link and mention markup read as text | yes |
| `{text}` | the message's full text, markup read as text | no |
| `{link}` | the link **Open in Slack**, see below | no |

| Template | Standard text | Limit |
|---|---|---|
| Title | `{date} · {channel} · {author}: {short-text}` | 300 characters, one line, not empty |
| Description | `{link}`, an empty line, `{date} · {channel} · {author}`, an empty line, `{text}` | 2000 characters; may be empty: no description |

- A brace is written `{{` (or `}}`); any other `{word}` that is not a placeholder is refused when saving, with the
  word named under its field.
- Clearing both fields, or saving the standard texts, goes back to the standard template.
- A template words new tasks only: a task's text is written once, and tasks made before keep theirs until the person
  asks for a [re-import](#re-import).
- A to-do typed by hand in Slack has no message and ignores the template: its title is its first line, and a longer
  text is the description.
- A stored template that no longer reads (edited by hand in the database) words tasks the standard way, with a
  warning in the log.

A placeholder Slack gives no value for is left out with the text between it and the placeholder before it; the first
one of a line goes with the text after it. A line left with nothing is dropped. Only that text goes: a bracket that
closes after the placeholder stays.

| Template | Missing | Title |
|---|---|---|
| `{date} · {channel} · {author}: {short-text}` | `{author}` | `2026.12.12 · #general: Call Bob` |
| `{date} · {channel} · {author}: {short-text}` | `{channel}` and `{author}` | `2026.12.12: Call Bob` |
| `{author}: {short-text}` | `{author}` | `Call Bob` |
| `{short-text} ({author})` | `{author}` | `Call Bob)` |

When Slack gives no value:

| Missing | When |
|---|---|
| `{author}` | the message was deleted or is hidden from the person, the person lacks the `*:history` scope of its conversation, or the lookup failed |
| `{channel}` | the conversation is hidden from the person, they lack its `*:read` scope, the other person of a direct conversation has no name, or the lookup failed |
| both | a person connected before these scopes existed, until they connect again |

The link **Open in Slack**:

| The person's OpenTodo | The link opens |
|---|---|
| opens links of the scheme `slack`: the service puts it on their list (Settings → Integrations → Links to other apps) when they connect | the message in the Slack app (`slack://…`); OpenTodo still asks once per device, on the first click |
| refused to keep it (an encrypted account, a full list of 20 schemes) or could not be asked at connecting | the message's web address, which opens a browser first |

The answer is kept with the connection; the person allowing or removing `slack` by hand later is not seen until
they connect again.

Tasks made by earlier versions keep the link text and the origin of the version that made them until the person
[re-imports](#re-import) them.

**When there are many new messages.** A new task of a message asks Slack for the history of its conversation (or
its thread, for a reply) to learn the author, and for the names of the author and of the conversation, each name
once while the service runs. Slack allows about fifty such requests a minute, so one full pass looks up at most 40
messages and stops earlier when Slack limits it. The to-dos left get no task in that pass and are not remembered;
the summary of **Sync all** says how many were put off, and the service runs the next pass itself a minute later,
until none is left. A task's text is written once, so one made without its header would stay without it. A
hand-typed to-do needs no lookup and is never put off. A group conversation is called by the handles of its people
(`@ann, @bob, @carl`). A task asked for by
**Add to OpenTodo** or **Sync** is made at once, without the parts Slack did not give.

### Re-import

Tasks made by an earlier version, or before the person changed their template, keep the wording they were made with,
and those of earlier versions sit in a project. **Re-import tasks** on the Home tab, once confirmed in
Slack's dialog, gives the person's tasks of this service today's wording and moves them to the Inbox:

| The task | What the re-import does |
|---|---|
| open, its to-do still in Slack | its title and description become what a new task of that to-do would get now (the person's template, the message's author and channel, the link as OpenTodo opens it), its origin takes the form a new task's would (one that names the to-do rather than the message keeps its origin: what an origin names is never changed, so no pair is lost), and it moves to the Inbox; one that already reads so and is in the Inbox is left alone |
| completed | nothing |
| in the Trash | nothing |
| its to-do gone from Slack | not rewritten; the pass the re-import runs in completes it as in [A to-do gone from Slack](#a-to-do-gone-from-slack) |
| texts edited by hand | rewritten: the hand edits of the title and the description are lost, as the dialog says |
| comments, due, completion, its pair with the to-do | kept |

- **In place, not deleted and made again.** A task thrown to the Trash is never made again, so the service cannot
  tell a task it deleted itself from one the person threw away; and a new task would lose its comments and history.
  The same task is rewritten instead. OpenTodo reports each rewrite to the service by its webhook; title and place
  are not synced, so Slack hears nothing of it.
- **In portions.** A task of a message asks Slack who wrote it and where, as a new task does, and these lookups share
  the budget of a pass (at most 40, new tasks first). What does not fit, or what Slack limits, waits: the summary
  says how many were put off, and the service runs the next pass itself a minute later, until none is left. A task
  already rewritten, or found right, in this re-import is not looked up again.
- **Slack refusing is not Slack failing.** A message whose author or channel Slack refuses to name (deleted, hidden,
  a scope the person did not allow, such as `users:read`) is reworded without them, as a new task would be. One whose
  lookup failed (Slack unreachable, a server error, an answer that does not read) keeps its text and waits for the
  next pass, counted as put off: rewritten without the part, it would read poorer for good.
- **Given up when it cannot move.** After three passes in a row that could not move it forward (nothing rewritten,
  nothing newly found right), the re-import stops and the person gets a direct message saying so, with how many
  tasks were left when the last pass could count them; pressing **Re-import tasks** again starts it afresh.
  A pass in which the re-import only waited behind new tasks (they spent the lookups, or Slack limited theirs) does
  not count. A reconnect ends a running re-import without a message.
- **The summary** of the passes counts the rewritten tasks ("rewritten: N"); a rewrite OpenTodo refused counts as
  failed and is tried again on the next pass.
- **A task completed meanwhile.** A task the person completes while a re-import pass is running keeps its
  completion, but may still get the new title, description and place: the pass read it open.
- **Kept in memory.** A restart forgets a re-import that was still running; asking again is safe: what was rewritten
  stays so, and a task that already reads right is left alone. A dry run (`DRY_RUN`) only logs what it would
  rewrite.

## What a person allows in Slack

| User scope | Why |
|---|---|
| `todos:read`, `todos:write` | their to-dos; a connection without both is refused |
| `users:read` | the names of mentioned people and of a message's author; without it they read as user ids or are left out |
| `stars:read` | the event of a saved message |
| `channels:history`, `groups:history`, `im:history`, `mpim:history` | to read who wrote a saved message, in a channel, a private channel, a direct conversation or a group conversation |
| `channels:read`, `groups:read`, `im:read`, `mpim:read` | to name the saved message's conversation |

Slack hands a user token only the scopes the person allowed when they connected. A person connected before the
eight `*:history` and `*:read` scopes were added keeps working, but their new tasks carry only the date until they
connect again from the connect page.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `DATABASE_URL` | required | PostgreSQL; a database of its own |
| `ENCRYPTION_KEY` | required | 32 random bytes in base64 (`openssl rand -base64 32`); losing it loses every connection |
| `PUBLIC_URL` | required | the origin people open OpenTodo at, e.g. `https://todo.example.com` |
| `OPENTODO_URL` | required | the address this service reaches OpenTodo at; may be an internal one |
| `SLACK_CLIENT_ID`, `SLACK_CLIENT_SECRET` | required | the Slack app, see [slack-app-manifest.yaml](slack-app-manifest.yaml) |
| `SLACK_BOT_TOKEN` | unset | the bot token (`xoxb-…`): the summary of **Sync all**, the Home tab and the template window; with `OPENTODO_ADMIN_TOKEN` it turns invitations on |
| `OPENTODO_ADMIN_TOKEN` | unset | an API token of the owner or an admin with the scope `admin`: lists the accounts to invite |
| `INVITE_SECONDS` | `300` | seconds between invitation rounds, at least 60; a round invites at most 20 people |
| `SLACK_API_URL` | `https://slack.com/api` | |
| `SLACK_AUTHORIZE_URL` | `https://slack.com/oauth/v2/authorize` | |
| `TIMEZONE` | `UTC` | the IANA zone a Slack due time is written in on a task, a message's time in its title, and `NIGHTLY_TIME` |
| `DEFAULT_DUE_TIME` | `09:00` | the wall time a date-only task due stands for in Slack |
| `SLACK_APP_TOKEN` | required | the app-level token (`xapp-…`, scope `connections:write`) of Socket Mode |
| `HOOKS_URL` | unset | the public address OpenTodo delivers each person's webhook to, e.g. `https://todo.example.com/api/slack-sync/hooks/opentodo`; unset or empty, no webhooks |
| `HOOKS_LISTEN` | `0.0.0.0:8081` | the listener of the deliveries, bound only with `HOOKS_URL`; it serves the path of `HOOKS_URL` and nothing else |
| `OPENTODO_POLL_SECONDS` | `900` with `HOOKS_URL`, `60` without | seconds between two rounds of the watch, at least 10 |
| `OPENTODO_ALLOW_AGENT_CHANGES` | `false` | turn on each connected person's "Let AI apps and agents change my tasks" in OpenTodo, once per connection, see [AI assistants changing tasks](#ai-assistants-changing-tasks) |
| `SYNC_COOLDOWN_SECONDS` | `30` | the shortest time between two full passes of one person |
| `NIGHTLY_SYNC` | `show` | `on`, `show` or `off`: the [nightly sync](#the-nightly-sync) sends what it finds, only logs it, or does not run; any other value stops the start, naming the variable |
| `NIGHTLY_TIME` | `03:00` | `HH:MM` in `TIMEZONE`: when the nightly sync starts; checked even with `NIGHTLY_SYNC=off`, and a wrong value stops the start, naming the variable |
| `DRY_RUN` | `false` | log what a pass, the watch and an invitation round would send, and send nothing; replies say so, see [A dry run](#a-dry-run) |
| `LISTEN` | `0.0.0.0:8080` | |
| `LOG` | `info` | a `tracing` filter directive; `debug` also shows what was left alone and why |

### A dry run

`DRY_RUN=true` shows in the log what the service would change, and changes nothing in Slack's to-dos or OpenTodo's
tasks. A line at start says that the switch for AI apps and the webhooks are left alone.

| Still done | Not done |
|---|---|
| reading both sides: a person's to-dos in Slack, their tasks in OpenTodo | creating or changing a task or a to-do |
| looking up a message's author and conversation, and people's names, in Slack | rewriting tasks for a re-import |
| receiving the deliveries of webhooks made before, and working them as the watch does: logging what would be sent | creating, repairing or removing a webhook, at connecting and in the watch |
| connecting people, with `slack` put on their list of apps whose links OpenTodo opens | turning on the switch letting AI apps change tasks, at connecting and at start |
| answering people and drawing the Home tab; replies say it is a dry run | inviting anyone |

The nightly sync still runs, every pass a dry run whatever `NIGHTLY_SYNC` says, and still keeps its
[snapshots](#snapshots): they are the service's own.

## The nightly sync

Slack sends nothing when a person completes, archives or removes a to-do, so without a pass nobody asked for such a
change would wait for that person's next **Sync**. Once a night the service runs a full pass for every connected
person, as **Sync all** does, without a word to them.

| | |
|---|---|
| When | `NIGHTLY_TIME` in `TIMEZONE`. A wall time the clock skips that night starts the round at the end of the gap; one the clock reads twice starts it once, at the first |
| Who | every active connection, one after another. Passed by: a person a follow-up pass already waits for (that pass is theirs for the night), a connection gone or switched off since the round began |
| Pace | 1.5 s between any two requests for a page of to-dos in the round, one person's or the next one's: at most 40 a minute of the 50 Slack allows on `todos.list` for the whole app. A **Sync** a person asks for meanwhile comes on top |
| One person's pass | at most 15 minutes; one that fails is not tried again that night, and the round goes on |
| Answers | none: no reply, no summary |
| A stop | the pass in flight finishes within the stop's 25 seconds and nobody else starts; a restart does not resume the round, the next one is the next night's |
| The end | the log line `nightly sync done` with `night`, `show`, `people`, `done`, `failed` and `seconds`; the gauge `todosync_nightly_last_round_timestamp_seconds` |

| `NIGHTLY_SYNC` | Each pass |
|---|---|
| `on` | sends what it finds, as **Sync all** would |
| `show`, the default | keeps its snapshot, then only logs what it would send (`dry run: would …` lines, and `pass shown, nothing sent` with the counts); it remembers nothing, carries on no re-import and is counted in no metric |
| `off` | no round, no snapshot |

- **Why `show` by default.** The first night completes at once every task whose to-do left Slack since the service
  last saw it open, and nobody has seen that list beforehand. With `show` the operator reads one
  night's log, checks the counts per person, and only then sets `NIGHTLY_SYNC=on`, with no new release.
- **Why once a night, not a timer.** A timer reading everybody's list every minute stopped scaling at a dozen
  people: Slack's limit on `todos.list` is the whole app's. Read once a night, paced, the lists fit inside it and
  leave room for what people ask during the day.

### Snapshots

Before a nightly pass writes anything, it keeps the person's to-dos as Slack listed them:

| Kept | Not kept |
|---|---|
| each to-do's id, whether it is done, and its due to the second | a title, a text, anything of the message |

- The first pass of a night keeps the snapshot; a later one that night leaves it as it is.
- It belongs to the person (Slack workspace and user), not to the connection: a reconnect keeps it.
- Kept 14 nights; older ones are dropped when a round starts.
- A pass that cannot keep its snapshot sends nothing.
- A shown pass keeps it too. A pass a person asks for keeps none.

Why: the nightly sync must never be able to wipe people's Slack to-dos without a way back. What the service can
change on a to-do in Slack is only whether it is done and its due, so that is all a snapshot needs to hold.

### Restoring Slack from a snapshot

```sh
opentodo-slack-sync restore --night YYYY-MM-DD [--slack-user U…] [--apply]
```

Run it in the service's pod, with its environment: it reads the same database with the same key. Without
`--slack-user` it restores everybody; without `--apply` it only shows what it would change.

- **Only done and due.** It puts back whether each to-do is done and its due, through `todos.update`, and only for
  to-dos the snapshot holds. It never creates, deletes or retitles a to-do, and never touches one the snapshot does
  not hold: one made since, or one Slack listed that night in a status this build cannot read. A to-do gone from
  Slack since cannot be brought back.
- **A state, not an undo.** What a person changed themselves since that night is put back as well; `--slack-user`
  narrows the restore to one person.
- **A Salesforce to-do** is left alone: Slack does not let it change.
- **Paced**: 1.5 s between two updates, two people and two pages of a listing. A short rate limit is waited out; one
  that does not lift stops that person. Running the command again is safe and finishes the job: what was put back
  already counts as `same`.
- **While no sync is under way.** A pass running beside it would read a half-restored list as people's own changes.
- **OpenTodo follows on the next full pass**: the service reads the restored state as a change made in Slack, and
  the tasks follow it.
- **It always prints**: its own lines are at `info` whatever `LOG` says.
- **It fails** only when the database cannot be read, the night is no date, or there is no snapshot for it; the
  error then lists the nights there are. Anything else, for one person or one to-do, is a warning and a count.

It ends with `restore shown` (or `restore done` with `--apply`) and the counts:

| Count | What |
|---|---|
| `people` | the snapshots looked at |
| `restored` | to-dos put back, or that would be |
| `same` | already as the snapshot has them |
| `gone` | no longer in Slack: nothing to put back |
| `unsure` | missing from a list that held to-dos this build cannot read: perhaps one of them, so nothing is sent |
| `read_only` | Salesforce to-dos that differ |
| `failed` | Slack refused the update, or the call failed |
| `people_failed` | people passed by or stopped: not connected now, connected in another workspace, their list could not be read, or Slack's limit did not lift |

## What it serves

| Address | What |
|---|---|
| `/api/slack-sync/connect` | the connect page |
| `/api/slack-sync/slack/callback` | the redirect URL of the Slack app |
| `/healthz` | 200 while the process runs |
| `/readyz` | 503 before the first look at OpenTodo and once none has finished for three periods and four minutes |
| `/metrics` | the series of [Metrics](#metrics), for Prometheus |

The reverse proxy in front of OpenTodo sends `/api/slack-sync/` to this service and everything else to OpenTodo.

On `HOOKS_LISTEN`, only `POST` on the path of `HOOKS_URL` is served: every other path is 404, another method 405.

## Metrics

Without them the operator learns the service is broken only when someone's command goes unanswered. `GET /metrics`
on `LISTEN` answers in the Prometheus text format (0.0.4). It is outside `/api/slack-sync/`, so the reverse proxy in
front of OpenTodo does not expose it; scrape the pod directly. A label holds only a value of the closed set named
below, never a person, a task, a channel or any text, and every value of a closed set is there from the start at 0.

| Series | Labels | Meaning |
|---|---|---|
| `todosync_build_info` | `version` | always 1; the running version |
| `todosync_socket_connected` | | 1 while the Socket Mode connection to Slack is open, else 0 |
| `todosync_connections` | | active connections, as of the last watch round |
| `todosync_watch_last_round_timestamp_seconds` | | Unix time of the last finished watch round |
| `todosync_nightly_last_round_timestamp_seconds` | | Unix time of the last nightly sync round that listed the connections; 0 until this process ran one |
| `todosync_passes_total` | `end`: `done`, `rate_limited`, `dead_token`, `failed` | full passes by how they ended |
| `todosync_tasks_created_total` | | OpenTodo tasks made, by passes and message shortcuts |
| `todosync_tasks_updated_total` | | OpenTodo tasks changed from Slack's side by a pass |
| `todosync_tasks_reworded_total` | | tasks rewritten by a re-import |
| `todosync_todos_updated_total` | | Slack to-dos changed by passes, the watch and webhook deliveries |
| `todosync_postponed_total` | | to-dos put off by the lookup budget or Slack's limit |
| `todosync_failures_total` | `what`: `task_create`, `task_update`, `todo_update`, `rewrite` | single sends that failed |
| `todosync_hook_deliveries_total` | `result`: `queued`, `duplicate` (an id taken before, or a task already waiting), `ignored` (no task: `ping`), `unauthorized`, `bad_request`, `busy` (503) | what the webhook receiver answered |
| `todosync_hook_work_total` | `result`: `pushed` (Slack was told something), `nothing` (no pair, or nothing to tell), `dropped` (connection gone), `failed` | what the worker did with a queued delivery |
| `todosync_webhook_repairs_total` | `action`: `created`, `enabled`, `replaced`, `removed`, `failed` | what keeping a person's webhook did, at connecting and in the watch |
| `todosync_connections_disabled_total` | `reason`: `Slack token no longer works`, `OpenTodo token no longer works` | connections disabled after three dead-token verdicts in a row |

A dry run (`DRY_RUN`) counts no task or to-do as created, updated or reworded: nothing is sent. A pass the
nightly sync only shows (`NIGHTLY_SYNC=show`) is counted nowhere, not even in `todosync_passes_total`.

Alerts worth having, with `OPENTODO_POLL_SECONDS` as 900 (put your own period in the last one):

| Alert | Expression | Meaning |
|---|---|---|
| not scraped | `up{job="opentodo-slack-sync"} == 0` or `absent(todosync_build_info)` | the process is down or unreachable |
| Slack unreachable | `todosync_socket_connected == 0` for 5 minutes | people's commands reach nobody |
| watch stalled | `time() - todosync_watch_last_round_timestamp_seconds > 3 * 900` | changes made in OpenTodo no longer reach Slack |

## OpenTodo's webhooks

With `HOOKS_URL` set, every connected person gets a webhook in their OpenTodo account for `task.updated`,
`task.completed`, `task.reopened` and `task.deleted`, made when they connect. Each round of the watch checks it
first: one OpenTodo switched off (it does after 20 failed deliveries) is switched on again, one the person deleted or
one pointing elsewhere is made anew. Without `HOOKS_URL` the rounds delete the webhooks again. A dry run does none of
this, and still receives the deliveries of webhooks made before.

How a delivery is taken:

| Delivery | Answer |
|---|---|
| 64 requests in flight on the listener already | 503 |
| not answered within 10 s of its start, such as a body that stalls | 408, the request cut |
| the webhook id, timestamp or signature header missing, or a webhook no active connection owns | 401, empty |
| a webhook id that is not 1 to 64 ASCII letters, digits and `-` | 401, empty, before the database is asked |
| a signature not made with that webhook's secret, a timestamp more than 5 minutes off | 401, empty |
| signed, but not a delivery the service reads | 400 |
| a delivery id among the last 2048 taken, or an event without a task (`ping`) | 204, nothing done |
| a task whose earlier delivery waits to be worked | 204, nothing more done: the waiting work reads the task as it is then |
| more than 1024 deliveries waiting, the database away, or the service stopping | 503: OpenTodo sends it again |
| anything else | 204 at once; the task is worked behind the answer |

An unknown webhook and a bad signature get the same answer, so nothing tells an outsider which ids exist. The 5-minute
window and the remembered ids keep a captured delivery from being played again.

The listener is open to the internet, so what anyone can make it spend is bounded:

| Bound | Value | Over it |
|---|---|---|
| requests worked at once | 64 | 503; OpenTodo sends a delivery again |
| time of one request, from its headers read to the answer, its body included | 10 s | 408, the request cut |
| body | 256 KiB | 413 |
| webhook id | 1 to 64 ASCII letters, digits and `-` | 401 without a database read |

The clock starts once the request's headers are read: a client that sends its headers slowly is not cut by the
service. The reverse proxy in front is expected to cut those, as it does for OpenTodo itself.

- **The task is read again.** OpenTodo delivers at least once and in no order: the copy of the task in a delivery
  may be older than one already worked. So the service reads the task from OpenTodo as it is now and sends Slack
  what that asks for, exactly as the watch would; a task without a to-do of this service costs nothing more.
- **One person never holds up the others.** A delivery's work first waits for its person, then takes one of 8
  slots: a person whose full pass runs for minutes (a re-import sends one delivery per rewritten task) holds none.
- **The watch is the safety net.** A delivery lost on the way (the service restarting, OpenTodo giving up after its
  retries, a webhook switched off) is caught by the next round, which reads every paired task as before. With
  webhooks it runs every 15 minutes; set `OPENTODO_POLL_SECONDS` to change that.
- **At a stop**, deliveries waiting or in work get the same 25 seconds as the commands; the log says how many were
  dropped after that, and the next round after the start carries them over.

What an operator provides:

- a public DNS name in `HOOKS_URL` and a route for exactly its path to `HOOKS_LISTEN`. OpenTodo refuses a webhook
  whose address resolves to a private one, unless its owner allows private addresses for every account; the log
  then says so once a round, with the address, and the watch carries the changes meanwhile;
- nothing else on that route: the listener is separate so the address opened to the internet reaches no connect
  page, whatever the ingress does.

Without `HOOKS_URL` nothing listens on `HOOKS_LISTEN`, no webhook is made, and the watch looks every minute as before.

## AI assistants changing tasks

OpenTodo lets an AI assistant connected over its MCP endpoint change a person's tasks only while that person has
switched on "Let AI apps and agents change my tasks" (Settings → AI). OpenTodo has no server-wide default for it: only
the person sets it, signed in or with a full-access token. This service holds such a token for everyone connected to
it, so where the organisation's policy is that assistants may change tasks, `OPENTODO_ALLOW_AGENT_CHANGES=true` turns
the switch on for them.

| When | What happens |
|---|---|
| a person connects | their switch is turned on, after the first pass is asked for |
| the service starts | the same for every active connection not done yet: people connected before the setting was on, or whom OpenTodo refused last time; one after another, cut short by a stop |
| the switch was on already | nothing is written; the connection is marked done |
| OpenTodo refuses (403: a token that may not, a demo instance) | an info line; nothing is marked, so the next start asks again |
| any other failure, a dead token included | a warning; nothing is marked, so the next start asks again; switching off a connection whose token is dead stays with the passes |
| the setting is off | nothing is asked, whatever a connection is marked |
| a dry run (`DRY_RUN`) | nothing is asked, at connecting or at start; nothing is marked |

- **Once per connection, never watched.** A person who switches it off afterwards keeps it off; their choice holds
  until they connect again, which makes a new connection that is not done yet.
- **Only people connected to this service.** Everyone else keeps their own setting.
- **Not all that an assistant needs.** OpenTodo's owner must still allow agents to write on the server, and the
  assistant's own token must carry the scope to write: this switch is the person's part only.

## Setting up the Slack app

One Slack app per installation, made by an admin of the workspace at <https://api.slack.com/apps>. Nobody copies
a user token: each person allows the app on the connect page, and the service keeps their token.

1. **Create New App → From a manifest**, pick the workspace and paste
   [slack-app-manifest.yaml](slack-app-manifest.yaml), with your host in the redirect URL:
   `https://<your host>/api/slack-sync/slack/callback`. The host is the one of `PUBLIC_URL`; Slack refuses a
   connection whose redirect address is not listed, letter for letter.
2. **Basic Information → App Credentials**: the Client ID and the Client Secret are `SLACK_CLIENT_ID` and
   `SLACK_CLIENT_SECRET`.
3. **Basic Information → App-Level Tokens → Generate Token and Scopes**: a token with the scope
   `connections:write` (`xapp-…`) is `SLACK_APP_TOKEN`. Shortcuts, buttons and events arrive over it.
4. **Install App → Install to Workspace**: the Bot User OAuth Token (`xoxb-…`) is `SLACK_BOT_TOKEN`. A workspace
   that approves apps asks its admin here.
5. Start the service with the four values and check the app as in [First start](#first-start).

The manifest sets everything below. Check the list when the app was made by hand, or when something in Slack does
not work:

| In the Slack app | Must be | Without it |
|---|---|---|
| Socket Mode | on | no shortcut, button or event reaches the service; the log never says `Socket Mode connected` |
| OAuth & Permissions → Redirect URLs | `https://<your host>/api/slack-sync/slack/callback` | connecting ends on a Slack error page about the redirect address |
| OAuth & Permissions → Bot Token Scopes | `chat:write`, `commands`, `users:read`, `users:read.email` | no answers and invitations; no shortcuts |
| OAuth & Permissions → User Token Scopes | the twelve of [What a person allows in Slack](#what-a-person-allows-in-slack) | a connection without `todos:read` and `todos:write` is refused; without the others see that table |
| OAuth & Permissions → Token rotation | off | every token expires after 12 hours: the service never refreshes them |
| Interactivity & Shortcuts → Interactivity | on | buttons and windows do nothing |
| Interactivity & Shortcuts → Shortcuts | on messages `add_task` and `sync_message`, global `sync_all`; the names are free, the callback ids are not | the command is missing from the menu, or the service does not know it |
| Event Subscriptions → Events on behalf of users | `star_added` | a saved message makes no task until the next sync |
| Event Subscriptions → Bot events | `app_home_opened` | the Home tab stays empty |
| App Home → Show Tabs → Home Tab | on | no Home tab: no template window, no re-import |
| App Home → Show Tabs → Messages Tab | on, with "Allow users to send Slash commands and messages from the messages tab" | Slack refuses the bot's answers (`messages_tab_disabled` in the log); syncing itself goes on |

After a change:

| Changed | Then |
|---|---|
| a bot scope | **Install App → Reinstall to Workspace** |
| a user scope | reinstall, and every person connects again from the connect page: Slack hands a user token only the scopes allowed when it was made |
| a shortcut, an event, a tab | nothing more |
| the host | the new redirect URL in the app, and `PUBLIC_URL` (and `HOOKS_URL`) in the service |

## First start

1. Set up the Slack app as in [Setting up the Slack app](#setting-up-the-slack-app).
2. Start the service without `SLACK_BOT_TOKEN`: nobody is invited yet. Open `/api/slack-sync/connect` yourself and
   connect; with `DRY_RUN=true` the log shows what would be made.
3. Set `SLACK_BOT_TOKEN` and `OPENTODO_ADMIN_TOKEN`: from the next round on, every account without a connection is
   invited once, twenty a round.

A person who was invited is not invited again, and neither is one whose connection was switched off: they open
the connect page again themselves.

## Upgrading a Slack app made before the Home tab

| In the Slack app | Change |
|---|---|
| App Home → Show Tabs | **Home Tab** on; **Messages Tab** on, people allowed to send messages from it: the service's answers are direct messages, which Slack refuses while it is off |
| Event Subscriptions → Subscribe to bot events | `app_home_opened` |

Or paste the new [slack-app-manifest.yaml](slack-app-manifest.yaml). No scope changes: nobody connects again.
Without the Home tab and its event the tab stays empty, and everything else works as before.

## Development

`mise install`, then `just check`; `just test-db` runs the tests that need PostgreSQL, in a throwaway container.
See [AGENTS.md](AGENTS.md).
