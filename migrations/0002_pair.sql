-- What Slack said about each to-do of a connection on the last pass, and the OpenTodo task it is paired with. A
-- reconnect makes a new connection row, so the old pairs go with the old row and the sync starts again from Slack.
CREATE TABLE pair (
    connection_id bigint NOT NULL REFERENCES connection (id) ON DELETE CASCADE,
    todo_id text NOT NULL,
    task_id text NOT NULL,
    slack_done boolean NOT NULL,
    slack_due bigint NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (connection_id, todo_id)
);
