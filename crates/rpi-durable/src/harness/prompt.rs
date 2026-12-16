//! Positional system prompt planning (port of
//! `packages/durable/src/harness/prompt.ts` @ `b4afdddf`).
//!
//! A conversation's system prompt is positional: `pi.system` entries patch the
//! replayed sections and tools rather than restating the whole prompt. This
//! module replays the sections already in effect, renders the agent's sections
//! for one request, and plans the minimal `pi.system` entries that make the
//! replayed values and tool declarations equal the desired ones.
//!
//! Rust shape notes: upstream `renderSections` catches per-section throws and
//! reports them; a Rust [`PromptSection`] renderer cannot fail (it returns
//! `Option<String>`), so [`render_sections`] has no error path and drops the
//! `shown`/`report` parameters (registered FORM difference). Ordered JS `Map`s
//! become [`serde_json::Map`] (`preserve_order`), so section order is observable
//! exactly as upstream.

use std::sync::Arc;

use rpi_ai::types::{Message, SystemContent, SystemMessage, SystemRole, Tool};
use rpi_ai::utils::transcript::{
    ToolStateChanges, get_current_tools, get_tool_state_changes, to_tool_declaration,
};
use serde_json::{Map, Value};

use crate::chord::context::Context;
use crate::entries::SYSTEM_ENTRY;
use crate::harness::types::{ContextView, PromptInput, PromptSection};
use crate::session::EntryDraft;
use crate::types::{ContextEdit, ContextEditAction};

/// Sections in effect after replaying system messages in order: set in place,
/// `null` deletes, re-adding appends.
pub fn replay_sections(messages: &[Message]) -> Map<String, Value> {
    let mut shown = Map::new();
    for message in messages {
        let Message::System(system) = message else {
            continue;
        };
        let Some(sections) = &system.sections else {
            continue;
        };
        for (key, value) in sections {
            match value {
                Value::Null => {
                    shown.remove(key);
                }
                Value::String(text) => {
                    shown.insert(key.clone(), Value::String(text.clone()));
                }
                _ => {}
            }
        }
    }
    shown
}

/// Render the agent's sections in order. `None` omits a section; tagged text is
/// wrapped as `<key>\n...\n</key>`.
// FORM: upstream `renderSections` takes `shown` and `report` and keeps a shown
// section's text when its renderer throws; the Rust renderer cannot fail.
pub async fn render_sections(
    sections: &[PromptSection],
    input: PromptInput,
    context: &Context,
) -> Map<String, Value> {
    let mut desired = Map::new();
    for section in sections {
        let render = Arc::clone(&section.render);
        let text = (render)(input.clone(), context.clone()).await;
        let Some(text) = text else {
            continue;
        };
        let value = if section.tag {
            format!("<{}>\n{}\n</{}>", section.key, text, section.key)
        } else {
            text
        };
        desired.insert(section.key.clone(), Value::String(value));
    }
    desired
}

/// Plan the `pi.system` entry that makes the replayed sections and tools of
/// `view` equal `desired` and `tools` in values; `None` when nothing needs
/// appending.
///
/// - A head marker with no later `pi.system` entry in context: a complete
///   baseline in the desired order that omits every retained earlier
///   `pi.system` entry, written even when it restates the replayed values.
/// - Otherwise the minimal section patch (changed values, new sections, `null`
///   removals) with the minimal tool changes (pi-ai's
///   `get_tool_state_changes`, as the coding agent declares them: new and
///   changed declarations added, gone and changed ones removed). A section
///   keeps the place the model has it in, also when its value changes; a new
///   one or one that comes back appends. A tool keeps its place unless its
///   declaration changed: new and changed ones append. So the shown order may
///   differ from the desired one until the next baseline (restating everything
///   to restore the order would re-send the whole prompt or tool set for no
///   change in meaning).
pub fn plan_system_entry(
    view: &ContextView,
    desired: &Map<String, Value>,
    tools: &[Tool],
    timestamp: i64,
) -> Option<EntryDraft> {
    if let Some(head) = &view.head
        && !view
            .entries
            .iter()
            .any(|entry| entry.kind == SYSTEM_ENTRY && entry.id > head.id)
    {
        let edits: Vec<ContextEdit> = view
            .entries
            .iter()
            .filter(|entry| entry.kind == SYSTEM_ENTRY)
            .map(|entry| ContextEdit {
                target: entry.id,
                action: ContextEditAction::Omit,
            })
            .collect();
        let changes = ToolStateChanges {
            tools_removed: Vec::new(),
            tools_added: tools.iter().map(to_tool_declaration).collect(),
        };
        let mut baseline = system_entry(Some(desired.clone()), &changes, timestamp);
        if !edits.is_empty() {
            baseline.edits = Some(edits);
        }
        return Some(baseline);
    }
    let sections = plan_sections(&replay_sections(&view.messages), desired);
    let changes = get_tool_state_changes(&get_current_tools(&view.messages), tools);
    let tools_changed = !changes.tools_removed.is_empty() || !changes.tools_added.is_empty();
    if sections.is_none() && !tools_changed {
        return None;
    }
    Some(system_entry(sections, &changes, timestamp))
}

/// The minimal section patch from `shown` to `desired`: each changed or new
/// value, `null` for each section gone; `None` when the values are equal.
/// Order is not compared (see [`plan_system_entry`]).
fn plan_sections(
    shown: &Map<String, Value>,
    desired: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    let mut patch = Map::new();
    for (key, value) in shown {
        let next = desired.get(key);
        if next != Some(value) {
            patch.insert(key.clone(), next.cloned().unwrap_or(Value::Null));
        }
    }
    for (key, value) in desired {
        if !shown.contains_key(key) {
            patch.insert(key.clone(), value.clone());
        }
    }
    if patch.is_empty() { None } else { Some(patch) }
}

/// One `pi.system` entry draft carrying section and tool changes.
fn system_entry(
    sections: Option<Map<String, Value>>,
    tools: &ToolStateChanges,
    timestamp: i64,
) -> EntryDraft {
    let tools_removed = (!tools.tools_removed.is_empty()).then(|| tools.tools_removed.clone());
    let tools_added = (!tools.tools_added.is_empty()).then(|| tools.tools_added.clone());
    let message = SystemMessage {
        role: SystemRole::System,
        content: SystemContent::Text(String::new()),
        sections,
        tools_added,
        tools_removed,
        timestamp,
    };
    let mut draft = EntryDraft::new(SYSTEM_ENTRY);
    draft.model = Some(vec![Message::System(message)]);
    draft
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_ai::types::Tool;

    fn tool(name: &str) -> Tool {
        Tool {
            name: name.to_string(),
            description: format!("{name} tool"),
            parameters: serde_json::json!({ "type": "object" }),
            constrained_sampling: None,
        }
    }

    fn system(sections: &[(&str, Option<&str>)]) -> Message {
        let mut map = Map::new();
        for (key, value) in sections {
            map.insert(
                (*key).to_string(),
                value
                    .map(|text| Value::String(text.to_string()))
                    .unwrap_or(Value::Null),
            );
        }
        Message::System(SystemMessage {
            role: SystemRole::System,
            content: SystemContent::Text(String::new()),
            sections: Some(map),
            tools_added: None,
            tools_removed: None,
            timestamp: 1,
        })
    }

    #[test]
    fn replay_sets_and_deletes_sections_in_order() {
        let messages = vec![
            system(&[("a", Some("one")), ("b", Some("two"))]),
            system(&[("a", None), ("c", Some("three"))]),
        ];
        let shown = replay_sections(&messages);
        let keys: Vec<&String> = shown.keys().collect();
        assert_eq!(keys, vec!["b", "c"]);
        assert_eq!(shown.get("c"), Some(&Value::String("three".into())));
    }

    #[test]
    fn plan_sections_patches_changed_values_and_removals_without_comparing_order() {
        let mut shown = Map::new();
        shown.insert("a".to_string(), Value::String("1".into()));
        shown.insert("b".to_string(), Value::String("2".into()));
        let mut desired = Map::new();
        desired.insert("b".to_string(), Value::String("2".into()));
        desired.insert("a".to_string(), Value::String("3".into()));
        desired.insert("c".to_string(), Value::String("x".into()));
        let patch = plan_sections(&shown, &desired).expect("patch");
        assert_eq!(patch.get("a"), Some(&Value::String("3".into())));
        assert_eq!(patch.get("c"), Some(&Value::String("x".into())));
        assert_eq!(
            patch.len(),
            2,
            "unchanged and reordered values are not resent"
        );
        assert!(plan_sections(&desired, &desired).is_none());
    }

    fn view(
        messages: Vec<Message>,
        entries: Vec<crate::types::EntryRecord>,
        head: Option<crate::types::EntryRecord>,
    ) -> ContextView {
        ContextView {
            head,
            entries,
            contributions: Vec::new(),
            messages,
        }
    }

    #[test]
    fn plan_system_entry_returns_none_when_only_order_changes() {
        let mut desired = Map::new();
        desired.insert("a".to_string(), Value::String("one".into()));
        desired.insert("b".to_string(), Value::String("two".into()));
        let messages = vec![system(&[("b", Some("two")), ("a", Some("one"))])];
        let same = view(messages, Vec::new(), None);
        assert!(
            plan_system_entry(&same, &desired, &[], 1).is_none(),
            "same values and tools in another order need no entry"
        );
        let empty = view(Vec::new(), Vec::new(), None);
        let entry =
            plan_system_entry(&empty, &desired, &[tool("a")], 1).expect("baseline-like patch");
        let Message::System(message) = &entry.model.expect("model")[0] else {
            panic!("system entry");
        };
        assert_eq!(message.tools_added.as_ref().map(Vec::len), Some(1));
    }

    #[test]
    fn plan_system_entry_sends_one_incremental_entry_for_a_new_section() {
        let existing = view(vec![system(&[("a", Some("one"))])], Vec::new(), None);
        let mut desired = Map::new();
        desired.insert("a".to_string(), Value::String("one".into()));
        desired.insert("b".to_string(), Value::String("two".into()));
        let entry = plan_system_entry(&existing, &desired, &[], 1).expect("entry");
        let Message::System(message) = &entry.model.expect("model")[0] else {
            panic!("system entry");
        };
        let sections = message.sections.as_ref().expect("sections");
        assert_eq!(sections.len(), 1, "only the new section is sent");
        assert_eq!(sections.get("b"), Some(&Value::String("two".into())));
    }

    #[test]
    fn plan_system_entry_writes_a_full_baseline_after_a_head_marker() {
        let head = crate::types::EntryRecord::new(
            crate::ids::id_from_number(2),
            crate::ids::id_from_number(1),
            SYSTEM_ENTRY,
        );
        let entries = vec![head.clone()];
        let mut desired = Map::new();
        desired.insert("b".to_string(), Value::String("two".into()));
        desired.insert("a".to_string(), Value::String("one".into()));
        let context = view(
            vec![system(&[("a", Some("one")), ("b", Some("two"))])],
            entries,
            Some(head),
        );
        let entry = plan_system_entry(&context, &desired, &[tool("a")], 1).expect("baseline");
        let Message::System(message) = &entry.model.expect("model")[0] else {
            panic!("system entry");
        };
        let sections = message.sections.as_ref().expect("sections");
        let keys: Vec<&String> = sections.keys().collect();
        assert_eq!(keys, vec!["b", "a"], "baseline restores desired order");
        assert_eq!(entry.edits.as_ref().map(Vec::len), Some(1));
    }
}
