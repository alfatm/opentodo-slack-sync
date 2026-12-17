# opentodo-slack-sync

Turns Slack messages into OpenTodo tasks on a person's command and keeps their Slack To-dos and tasks in step when
they ask; Slack's to-do list is read on a person's command, and once a night for everybody. The pair of a to-do and
a task is the task's `origin`; the database holds who connected which Slack user to which OpenTodo account, with
both tokens sealed, what Slack said about each to-do on the last pass, and each night's snapshot of a person's
to-dos, which the `restore` command puts back.

## Layout

A Rust workspace, crates flat under `backend/crates`, each depending only on the ones below it:

| Crate | Holds | Depends on |
|---|---|---|
| `server` | the binary `opentodo-slack-sync`: configuration, the commands people send from Slack, the watch of OpenTodo, the nightly sync, the connect pages, invitations; the `restore` command | all |
| `sync` | the reconciliation of one pass: pure, no network, no clock of its own | `model` |
| `store` | PostgreSQL: connections, pending sign-ins, invitations, nightly snapshots; tokens sealed with the service's key | nothing |
| `slack` | the Slack Web API: a person's `todos.*`, the app's OAuth exchange and the bot's invitation | `model` |
| `opentodo` | the OpenTodo REST client | `model` |
| `model` | the types the others share | nothing |

## Rules

- `just check` is the one check; run it before handing anything on, and `just test-db` after a change to `store`
  or `server`. CI runs neither: it only builds the image of a new version. Tests run through `cargo nextest`, never
  plain `cargo test`. Tools come from mise (`mise.toml`), the compiler from `rust-toolchain.toml`: never name a
  toolchain on a command.
- No panic reaches production or a test: no `unwrap`, `expect`, `panic!`, indexing or slicing. A failure is an
  `erris::Result`; context is added with `wrap_report`, never `map_err`. A test returns `erris::Result<()>`.
- The environment is read once, in `server`'s configuration.
- Mutating or fallible calls never sit inside an `if`, `if let` or `while let` condition: bind the result first,
  then branch. A `while let` that drains a source is the one exception.
- A token never reaches a log line or an error message.
- On doubt the service does nothing and says so in the log: it never deletes a task and never completes a to-do it
  is unsure about.
- Docs hold the contract and the reasons, not a walk through the code.
