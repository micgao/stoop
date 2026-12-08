//! Pure display mapping: transcript rows -> display rows.
//!
//! No GPUI, no ratatui: both binaries can use this. The TUI does not use
//! it yet (it has its own rendering); the GPUI front-end renders exactly
//! these rows, so what is shown is testable without a window.

use crate::transcript::{Kind, Row, ToolStatus};

/// Whether the thread-catalog sidebar is shown. Session-only: both
/// front-ends start expanded and never persist this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SidebarVisibility(bool);

impl SidebarVisibility {
    pub fn new() -> Self { Self(true) }
    pub fn visible(self) -> bool { self.0 }
    pub fn toggle(&mut self) { self.0 = !self.0; }
}
impl Default for SidebarVisibility { fn default() -> Self { Self::new() } }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    User,
    Assistant,
    Reasoning,
    Tool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DisplayRow {
    pub kind: RowKind,
    /// Short heading line (e.g. "you", "assistant", or a tool heading);
    /// `None` when the body speaks for itself.
    pub heading: Option<String>,
    pub body: String,
    /// True when this row carries an error (a failed tool result).
    pub is_error: bool,
}

fn tool_status_word(status: &ToolStatus) -> &'static str {
    match status {
        ToolStatus::Streaming => "streaming",
        ToolStatus::Ready => "ready",
        ToolStatus::Complete => "complete",
        ToolStatus::Failed => "failed",
    }
}

pub fn display_row(row: &Row) -> DisplayRow {
    match row {
        Row::Text { kind: Kind::User, text, .. } => DisplayRow {
            kind: RowKind::User,
            heading: Some("you".into()),
            body: crate::transcript::strip_injected(text),
            is_error: false,
        },
        Row::Text { kind: Kind::Assistant, text, .. } => DisplayRow {
            kind: RowKind::Assistant,
            heading: Some("assistant".into()),
            body: text.clone(),
            is_error: false,
        },
        Row::Text { kind: Kind::Reasoning, text, .. } => DisplayRow {
            kind: RowKind::Reasoning,
            heading: Some("reasoning".into()),
            body: text.clone(),
            is_error: false,
        },
        Row::Tool { tool_name, input, raw_arguments, result, status, .. } => {
            let args = match raw_arguments {
                Some(raw) if !raw.is_empty() => raw.clone(),
                _ => serde_json::to_string_pretty(input)
                    .unwrap_or_else(|_| input.to_string()),
            };
            let mut body = args;
            let mut is_error = matches!(status, ToolStatus::Failed);
            if let Some((content, err)) = result {
                if !body.is_empty() {
                    body.push_str("\n\n");
                }
                body.push_str(content);
                is_error |= *err;
            }
            DisplayRow {
                kind: RowKind::Tool,
                heading: Some(format!("{} · {}", tool_name, tool_status_word(status))),
                body,
                is_error,
            }
        }
    }
}

pub fn display_rows<'a>(rows: impl Iterator<Item = &'a Row>) -> Vec<DisplayRow> {
    rows.map(display_row).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn user_text_is_stripped_of_injected_blocks() {
        let row = Row::Text {
            kind: Kind::User,
            text: "<user_timestamp>t</user_timestamp> hello".into(),
            otid: Some("o1".into()),
        };
        let d = display_row(&row);
        assert_eq!(d.kind, RowKind::User);
        assert_eq!(d.heading.as_deref(), Some("you"));
        assert_eq!(d.body, "hello");
        assert!(!d.is_error);
    }

    #[test]
    fn assistant_text_passes_through() {
        let row = Row::Text { kind: Kind::Assistant, text: "hi there".into(), otid: None };
        let d = display_row(&row);
        assert_eq!(d.kind, RowKind::Assistant);
        assert_eq!(d.body, "hi there");
    }

    #[test]
    fn reasoning_is_its_own_kind() {
        let row = Row::Text { kind: Kind::Reasoning, text: "thinking".into(), otid: None };
        let d = display_row(&row);
        assert_eq!(d.kind, RowKind::Reasoning);
        assert_eq!(d.heading.as_deref(), Some("reasoning"));
        assert_eq!(d.body, "thinking");
    }

    #[test]
    fn tool_row_heading_body_and_result() {
        let row = Row::Tool {
            tool_call_id: "t1".into(),
            tool_name: "web_search".into(),
            input: json!({"q": "x"}),
            raw_arguments: None,
            arguments_complete: true,
            result: Some(("found it".into(), false)),
            status: ToolStatus::Complete,
        };
        let d = display_row(&row);
        assert_eq!(d.kind, RowKind::Tool);
        assert_eq!(d.heading.as_deref(), Some("web_search · complete"));
        assert!(d.body.contains("\"q\": \"x\""), "body: {}", d.body);
        assert!(d.body.contains("found it"));
        assert!(!d.is_error);
    }

    #[test]
    fn tool_row_prefers_raw_arguments_and_flags_errors() {
        let row = Row::Tool {
            tool_call_id: "t2".into(),
            tool_name: "Bash".into(),
            input: json!({"raw": "ls"}),
            raw_arguments: Some("{\"command\":\"ls\"}".into()),
            arguments_complete: false,
            result: Some(("boom".into(), true)),
            status: ToolStatus::Streaming,
        };
        let d = display_row(&row);
        assert_eq!(d.heading.as_deref(), Some("Bash · streaming"));
        assert!(d.body.starts_with("{\"command\":\"ls\"}"));
        assert!(d.body.contains("boom"));
        assert!(d.is_error);
    }

    #[test]
    fn failed_tool_without_result_is_an_error() {
        let row = Row::Tool {
            tool_call_id: "t3".into(),
            tool_name: "Read".into(),
            input: json!({}),
            raw_arguments: None,
            arguments_complete: true,
            result: None,
            status: ToolStatus::Failed,
        };
        let d = display_row(&row);
        assert_eq!(d.heading.as_deref(), Some("Read · failed"));
        assert!(d.is_error);
    }

    #[test]
    fn sidebar_visibility_default_is_visible() {
        assert!(SidebarVisibility::new().visible());
        assert!(SidebarVisibility::default().visible());
    }

    #[test]
    fn sidebar_visibility_toggle_hides() {
        let mut v = SidebarVisibility::new();
        v.toggle();
        assert!(!v.visible());
    }

    #[test]
    fn sidebar_visibility_second_toggle_restores() {
        let mut v = SidebarVisibility::new();
        v.toggle();
        v.toggle();
        assert!(v.visible());
    }
}
