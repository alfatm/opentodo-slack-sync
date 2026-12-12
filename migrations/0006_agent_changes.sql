-- Whether the service turned on the person's "Let AI apps and agents change my tasks" in OpenTodo
-- (OPENTODO_ALLOW_AGENT_CHANGES). Done once per connection: a person who switches it off afterwards keeps it off. A
-- reconnect makes a new row, which starts without it.
ALTER TABLE connection ADD COLUMN agent_changes_set boolean NOT NULL DEFAULT false;
