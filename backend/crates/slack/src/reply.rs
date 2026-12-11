//! What the app writes back to a person: a short text with optional buttons, as Slack's blocks.

use serde_json::{Value, json};

/// A private answer to a person, with optional buttons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub text: String,
    pub buttons: Vec<ReplyButton>,
    /// Replaces the message the button was on instead of adding one.
    pub replace_original: bool,
}

/// One button under a [`Reply`]. Its `action_id` and `value` come back as [`crate::Incoming::Button`] when pressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyButton {
    pub text: String,
    pub action_id: String,
    pub value: String,
    /// A link button: opens the address, sends no action.
    pub url: Option<String>,
}

impl Reply {
    /// A section with the text in `mrkdwn`, then the buttons in one actions block; no actions block without buttons.
    pub(crate) fn blocks(&self) -> Vec<Value> {
        let section = json!({ "type": "section", "text": { "type": "mrkdwn", "text": self.text } });
        let mut blocks = vec![section];
        if !self.buttons.is_empty() {
            let elements: Vec<Value> = self.buttons.iter().map(ReplyButton::element).collect();
            blocks.push(json!({ "type": "actions", "elements": elements }));
        }
        blocks
    }
}

impl ReplyButton {
    fn element(&self) -> Value {
        let text = json!({ "type": "plain_text", "text": self.text });
        match &self.url {
            Some(url) => json!({ "type": "button", "text": text, "action_id": self.action_id, "url": url }),
            None => json!({ "type": "button", "text": text, "action_id": self.action_id, "value": self.value }),
        }
    }
}
