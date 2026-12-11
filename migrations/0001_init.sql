-- Who connected which Slack user to which OpenTodo account. Both tokens are sealed by the service
-- (nonce || ciphertext and tag); the database never sees them in the clear.
CREATE TABLE connection (
    id bigserial PRIMARY KEY,
    slack_user_id text NOT NULL UNIQUE,
    slack_team_id text NOT NULL,
    slack_token bytea NOT NULL,
    opentodo_user_id text NOT NULL UNIQUE,
    opentodo_token bytea NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    disabled_at timestamptz,
    disabled_reason text
);

-- A Slack sign-in waiting for its OpenTodo half: read once, worthless after 15 minutes.
CREATE TABLE pending_slack (
    id text PRIMARY KEY,
    slack_user_id text NOT NULL,
    slack_team_id text NOT NULL,
    slack_token bytea NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- OpenTodo users the invitation round has handled; slack_user_id is null when Slack knows nobody by their email.
CREATE TABLE invite (
    opentodo_user_id text PRIMARY KEY,
    slack_user_id text,
    invited_at timestamptz NOT NULL DEFAULT now()
);
