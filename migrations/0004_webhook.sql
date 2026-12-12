-- The OpenTodo webhook of a connection: its id, and its secret sealed like the tokens. One webhook belongs to one
-- connection at most. A reconnect makes a new row, which starts without.
ALTER TABLE connection ADD COLUMN webhook_id text NULL;
ALTER TABLE connection ADD COLUMN webhook_secret bytea NULL;
CREATE UNIQUE INDEX connection_webhook_id ON connection (webhook_id) WHERE webhook_id IS NOT NULL;

-- A webhook's event names a task: its pair is found by the task, not by the to-do.
CREATE INDEX pair_connection_task ON pair (connection_id, task_id);
