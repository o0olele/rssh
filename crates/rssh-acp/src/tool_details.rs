use std::fmt::Write as _;

use agent_client_protocol::v1::schema as acp;
use serde_json::Value;

const LABEL_LIMIT: usize = 512;
const INPUT_LIMIT: usize = 8192;
const LOCATION_LIMIT: usize = 8;

/// Display metadata supplied by the Agent for a local permission request.
#[derive(Clone, Default)]
pub(crate) struct ToolDetails {
    pub(crate) name: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) kind: Option<acp::ToolKind>,
    input: Option<String>,
    locations: Vec<String>,
}

impl ToolDetails {
    pub(crate) fn from_call(call: &acp::ToolCall) -> Self {
        Self {
            name: call.name.as_deref().and_then(tool_name),
            title: display_title(&call.title),
            kind: Some(call.kind),
            input: call.raw_input.as_ref().map(input_preview),
            locations: display_locations(&call.locations),
        }
    }

    pub(crate) fn update(&mut self, update: &acp::ToolCallUpdateFields) {
        if let Some(name) = &update.name {
            self.name = tool_name(name);
        }
        if let Some(title) = &update.title {
            self.title = display_title(title);
        }
        if let Some(kind) = update.kind {
            self.kind = Some(kind);
        }
        if let Some(input) = &update.raw_input {
            self.input = Some(input_preview(input));
        }
        if let Some(locations) = &update.locations {
            self.locations = display_locations(locations);
        }
    }

    pub(crate) fn describe(&self) -> String {
        let mut description = self
            .title
            .as_deref()
            .or(self.name.as_deref())
            .unwrap_or("Local tool")
            .to_owned();
        if let (Some(title), Some(name)) = (&self.title, &self.name)
            && title != name
        {
            let _ = write!(description, "\nTool {name}");
        }
        if let Some(kind) = self.kind
            && kind != acp::ToolKind::Other
        {
            let _ = write!(description, "\nKind {kind:?}");
        }
        if !self.locations.is_empty() {
            description.push_str("\n\nFiles\n");
            description.push_str(&self.locations.join("\n"));
        }
        if let Some(input) = &self.input {
            description.push_str("\n\nInput\n");
            description.push_str(input);
        }
        description
    }
}

fn tool_name(name: &str) -> Option<String> {
    (!name.trim().is_empty() && name.len() <= LABEL_LIMIT && !name.chars().any(char::is_control))
        .then(|| name.to_owned())
}

fn display_title(title: &str) -> Option<String> {
    let title = title.trim();
    (!title.is_empty()).then(|| display_label(title))
}

fn display_label(text: &str) -> String {
    let end = text.floor_char_boundary(text.len().min(LABEL_LIMIT));
    let mut label = String::with_capacity(end);
    for character in text[..end].chars() {
        if character.is_control() {
            label.extend(character.escape_debug());
        } else {
            label.push(character);
        }
    }
    if end < text.len() {
        label.push('…');
    }
    label
}

fn display_locations(locations: &[acp::ToolCallLocation]) -> Vec<String> {
    let mut labels: Vec<_> = locations
        .iter()
        .take(LOCATION_LIMIT)
        .map(|location| {
            let mut label = display_label(&location.path.to_string_lossy());
            if let Some(line) = location.line {
                let _ = write!(label, " (line {line})");
            }
            label
        })
        .collect();
    if locations.len() > LOCATION_LIMIT {
        labels.push(format!("… {} more", locations.len() - LOCATION_LIMIT));
    }
    labels
}

fn input_preview(input: &Value) -> String {
    let mut buffer = [0; INPUT_LIMIT];
    let mut remaining = buffer.as_mut_slice();
    let truncated = serde_json::to_writer(&mut remaining, input).is_err();
    let len = INPUT_LIMIT - remaining.len();
    let bytes = &buffer[..len];
    let mut text = match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(error) => String::from_utf8_lossy(&bytes[..error.valid_up_to()]).into_owned(),
    };
    if truncated {
        text.push('…');
    }
    text
}
