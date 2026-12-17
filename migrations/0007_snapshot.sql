-- The state of a person's Slack to-dos before a nightly sync wrote anything: what the service can change on a
-- to-do, so that it can be put back. It belongs to the person, not to a connection row, so a reconnect keeps it.
-- `due` is unix seconds exactly as the to-do had it, not cut to the minute as a pair's is; NULL when it had none.
-- No title and no message text is kept.
CREATE TABLE todo_snapshot (
    slack_team_id text NOT NULL,
    slack_user_id text NOT NULL,
    night date NOT NULL,
    todo_id text NOT NULL,
    done boolean NOT NULL,
    due bigint NULL,
    taken_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (slack_team_id, slack_user_id, night, todo_id)
);
