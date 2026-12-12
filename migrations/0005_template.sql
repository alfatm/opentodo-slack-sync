-- A person's own wording of their tasks, in place of the standard one. It belongs to the person, not to a connection
-- row, so a reconnect keeps it.
CREATE TABLE task_template (
    slack_team_id text NOT NULL,
    slack_user_id text NOT NULL,
    title text NOT NULL,
    description text NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (slack_team_id, slack_user_id)
);
