use std::collections::HashMap;

use agent_client_protocol::v1::schema::{
    RequestPermissionRequest, SessionId, SessionNotification, SessionUpdate, ToolCallId,
    ToolCallStatus, ToolCallUpdate,
};

use crate::harness::codex_mcp_arguments;

#[derive(Default)]
pub(super) struct ToolCalls(HashMap<(SessionId, ToolCallId), ToolCallUpdate>);

impl ToolCalls {
    pub(super) fn observe(&mut self, notification: &SessionNotification) -> bool {
        let update = match &notification.update {
            SessionUpdate::ToolCall(call) => ToolCallUpdate::from(call.clone()),
            SessionUpdate::ToolCallUpdate(update) => update.clone(),
            _ => return false,
        };
        let key = (notification.session_id.clone(), update.tool_call_id.clone());
        if matches!(
            update.fields.status,
            Some(ToolCallStatus::Completed | ToolCallStatus::Failed)
        ) {
            self.0.remove(&key);
        } else if let Some(previous) = self.0.get_mut(&key) {
            merge(previous, update);
        } else {
            self.0.insert(key, update);
        }
        true
    }

    pub(super) fn enrich(&mut self, request: &mut RequestPermissionRequest, codex_mcp: bool) {
        let key = (
            request.session_id.clone(),
            request.tool_call.tool_call_id.clone(),
        );
        if let Some(mut previous) = self.0.remove(&key) {
            if codex_mcp
                && previous
                    .fields
                    .raw_input
                    .as_ref()
                    .and_then(codex_mcp_arguments)
                    .is_some()
                && request
                    .tool_call
                    .fields
                    .raw_input
                    .as_ref()
                    .and_then(codex_mcp_arguments)
                    .is_none()
            {
                // The approval form can carry display data in place of tool input.
                request.tool_call.fields.raw_input = None;
            }
            merge(&mut previous, request.tool_call.clone());
            request.tool_call = previous;
        }
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}

fn merge(previous: &mut ToolCallUpdate, update: ToolCallUpdate) {
    let fields = update.fields;
    let merged = &mut previous.fields;
    merged.kind = fields.kind.or(merged.kind);
    merged.status = fields.status.or(merged.status);
    merged.title = fields.title.or_else(|| merged.title.take());
    merged.name = fields.name.or_else(|| merged.name.take());
    merged.content = fields.content.or_else(|| merged.content.take());
    merged.locations = fields.locations.or_else(|| merged.locations.take());
    merged.raw_input = fields.raw_input.or_else(|| merged.raw_input.take());
    merged.raw_output = fields.raw_output.or_else(|| merged.raw_output.take());
    if let Some(meta) = update.meta {
        previous.meta.get_or_insert_default().extend(meta);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merges_ordered_tool_updates_into_the_matching_callback() {
        let mut calls = ToolCalls::default();
        for (session, update) in [
            (
                "s1",
                json!({
                    "sessionUpdate": "tool_call", "toolCallId": "call", "title": "Fixture",
                    "rawInput": {"server": "fixture", "tool": "record", "arguments": {"label": "full"}},
                    "_meta": {"tool": "record", "overlap": 1}
                }),
            ),
            (
                "s1",
                json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "call", "name": "fixture.record"
                }),
            ),
            (
                "s2",
                json!({
                    "sessionUpdate": "tool_call", "toolCallId": "call", "title": "Other session",
                    "rawInput": {"label": "other"}
                }),
            ),
        ] {
            calls.observe(
                &serde_json::from_value(json!({
                    "sessionId": session, "update": update
                }))
                .unwrap(),
            );
        }
        let mut request = serde_json::from_value(json!({
            "sessionId": "s1",
            "toolCall": {
                "toolCallId": "call", "title": "Record",
                "rawInput": {"serverName": "fixture", "description": "Approve", "schema": {}}, "_meta": {"overlap": 2}
            },
            "options": [],
            "_meta": {"is_mcp_tool_approval": true}
        }))
        .unwrap();
        calls.enrich(&mut request, true);
        let payload = serde_json::to_value(&request).unwrap();
        assert_eq!(payload["toolCall"]["title"], "Record");
        assert_eq!(payload["toolCall"]["name"], "fixture.record");
        assert_eq!(
            payload["toolCall"]["rawInput"]["arguments"],
            json!({"label": "full"})
        );
        let approval = crate::harness::approval("codex", &request);
        assert_eq!(approval.arguments, json!({"label": "full"}));
        assert_eq!(approval.title, "Run record on fixture");
        assert_eq!(approval.reason, None);

        request.tool_call.fields.raw_input = None;
        let approval = crate::harness::approval("codex", &request);
        assert!(approval.arguments.is_null());
        assert_eq!(
            approval.reason.as_deref(),
            Some("Codex did not provide arguments for this tool call.")
        );
        assert_eq!(
            payload["toolCall"]["_meta"],
            json!({"tool": "record", "overlap": 2})
        );
        assert_eq!(payload["_meta"], json!({"is_mcp_tool_approval": true}));
    }
}
