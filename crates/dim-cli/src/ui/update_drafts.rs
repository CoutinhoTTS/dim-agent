//! Versioned handoff types for unsent TUI drafts across `/update` restarts.

use std::path::PathBuf;

use dim_agent_types::ContentBlock;
use serde::{Deserialize, Serialize};

const UPDATE_DRAFT_KIND: &str = "dimcode.updateDrafts";
const UPDATE_DRAFT_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shell {
    Recorded,
    Private,
}

impl Shell {
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Recorded => "!",
            Self::Private => "!!",
        }
    }

    pub fn split(entry: &str) -> (Option<Self>, &str) {
        if let Some(rest) = entry.strip_prefix("!!") {
            (Some(Self::Private), rest)
        } else if let Some(rest) = entry.strip_prefix('!') {
            (Some(Self::Recorded), rest)
        } else {
            (None, entry)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DraftTokenSnapshot {
    pub label: String,
    pub buffer: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_image: Option<bool>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub details: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DraftElementSnapshot {
    pub start: usize,
    pub end: usize,
    pub kind: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<DraftTokenSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DraftSnapshot {
    pub text: String,
    #[serde(default)]
    pub cursor: usize,
    #[serde(default)]
    pub scroll: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elements: Vec<DraftElementSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<Shell>,
    #[serde(default)]
    pub skill_draft: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recalled: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub saved_draft: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_shell: Option<Shell>,
}

impl DraftSnapshot {
    pub(crate) fn plain_text(text: String) -> Self {
        let cursor = text.len();
        Self {
            text,
            cursor,
            scroll: 0,
            elements: Vec::new(),
            shell: None,
            skill_draft: false,
            recalled: None,
            saved_draft: String::new(),
            saved_shell: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LineField {
    #[default]
    Task,
    Title,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LineDraftSnapshot {
    pub session_id: String,
    pub projection_id: u64,
    pub parent: String,
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_number: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LineTitleSnapshot {
    pub text: String,
    #[serde(default)]
    pub cursor: usize,
    #[serde(default)]
    pub focus: LineField,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PaletteLineStashSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_draft: Option<LineDraftSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_title: Option<LineTitleSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateDrafts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) composer: Option<DraftSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) line_draft: Option<LineDraftSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) line_title: Option<LineTitleSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) palette_stash: Option<DraftSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) palette_line_stash: Option<PaletteLineStashSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) unsent_send_now: Vec<DraftSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateDraftEnvelope {
    kind: String,
    version: u32,
    drafts: UpdateDrafts,
}

impl UpdateDrafts {
    pub fn from_plain_text(text: String) -> Self {
        Self {
            composer: Some(DraftSnapshot::plain_text(text)),
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.composer.is_none()
            && self.line_draft.is_none()
            && self.line_title.is_none()
            && self.palette_stash.is_none()
            && self.palette_line_stash.is_none()
            && self.unsent_send_now.is_empty()
    }

    pub fn encode(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(&UpdateDraftEnvelope {
            kind: UPDATE_DRAFT_KIND.to_owned(),
            version: UPDATE_DRAFT_VERSION,
            drafts: self.clone(),
        })
    }

    pub fn decode(raw: &str) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw)
            && value.get("kind").and_then(serde_json::Value::as_str) == Some(UPDATE_DRAFT_KIND)
        {
            let envelope: UpdateDraftEnvelope = serde_json::from_value(value).ok()?;
            if envelope.version != UPDATE_DRAFT_VERSION || envelope.drafts.is_empty() {
                return None;
            }
            return Some(envelope.drafts);
        }
        Some(Self::from_plain_text(raw.to_owned()))
    }
}
