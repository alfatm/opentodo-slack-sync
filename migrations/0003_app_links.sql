-- Whether OpenTodo opens this person's `slack://` links into the Slack app: the service put the scheme on their list.
-- A reconnect makes a new row, which starts without it.
ALTER TABLE connection ADD COLUMN app_links boolean NOT NULL DEFAULT false;
