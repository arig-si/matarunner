use agent_client_protocol::v1::schema::{
    PermissionOptionId, PermissionOptionKind, RequestPermissionRequest, ToolKind,
};
use serde_json::{Value, json};

use super::{claude_code, codex, remote_acp};

pub struct Approval {
    pub tool_name: String,
    pub title: String,
    pub arguments: Value,
    pub reason: Option<String>,
    pub actions: Vec<(&'static str, Option<PermissionOptionId>)>,
}

pub(crate) fn is_codex_mcp_approval(harness: &str, request: &RequestPermissionRequest) -> bool {
    harness == codex::NAME
        && request
            .meta
            .as_ref()
            .and_then(|m| m.get("is_mcp_tool_approval"))
            == Some(&Value::Bool(true))
}

fn codex_mcp_identity(input: &Value) -> Option<(&str, &str)> {
    input.get("arguments")?;
    input["server"].as_str().zip(input["tool"].as_str())
}

fn has_arguments(input: &Value) -> bool {
    !input.is_null() && !input.as_object().is_some_and(serde_json::Map::is_empty)
}

pub(crate) fn codex_mcp_arguments(input: &Value) -> Option<&Value> {
    let arguments = if codex_mcp_identity(input).is_some() {
        &input["arguments"]
    } else if input["serverName"].is_string()
        && input["description"].is_string()
        && input.get("schema").is_some()
    {
        // A standalone MCP approval can carry an elicitation form.
        return None;
    } else {
        input
    };
    has_arguments(arguments).then_some(arguments)
}

pub fn approval(harness: &str, request: &RequestPermissionRequest) -> Approval {
    let call = &request.tool_call;
    let fields = &call.fields;
    let meta = request.meta.as_ref();
    let tool_meta = call.meta.as_ref();
    let prompt = meta.and_then(|m| {
        m.get("permission_prompt")
            .or_else(|| m.get("jetbrains")?.get("air")?.get("permission"))
    });

    let mut name = fields.name.as_deref().filter(|name| !name.is_empty());
    let mut arguments = fields.raw_input.clone().unwrap_or(Value::Null);
    let mcp_name;
    let mut mcp_title = None;
    let codex_mcp = is_codex_mcp_approval(harness, request);
    let (once, rejects, item, fallback_name): (_, &[_], _, _) = match harness {
        claude_code::NAME | claude_code::MATARA_NAME => {
            let native_name = tool_meta
                .and_then(|m| m.get("claudeCode"))
                .and_then(|m| m.get("toolName"))
                .and_then(Value::as_str);
            name = name.or(native_name);
            if name == Some("ExitPlanMode") {
                // Exit into manual approval without granting later tool calls.
                (Some("exit-plan-default"), &["reject"], None, "ExitPlanMode")
            } else {
                (
                    Some("allow-once"),
                    &["reject"],
                    claude_item_grant(name, request),
                    "Claude Code tool",
                )
            }
        }
        codex::NAME if codex_mcp => {
            let identity = codex_mcp_identity(&arguments);
            mcp_name = identity.map(|(server, tool)| format!("mcp.{server}.{tool}"));
            mcp_title = identity.map(|(server, tool)| format!("Run {tool} on {server}"));
            arguments = codex_mcp_arguments(&arguments)
                .cloned()
                .unwrap_or(Value::Null);
            name = name.or(mcp_name.as_deref()).or_else(|| {
                fields
                    .title
                    .as_deref()
                    .filter(|title| title.starts_with("mcp."))
            });
            if mcp_title.is_none()
                && let Some(name) = name.and_then(|name| name.strip_prefix("mcp."))
            {
                mcp_title = Some(format!("Run MCP tool {name}"));
            }
            (
                Some("allow_once"),
                &["cancel"],
                Some("allow_session"),
                "Codex MCP tool",
            )
        }
        codex::NAME
            if name == Some("request_permissions") || arguments.get("permissions").is_some() =>
        {
            (
                None,
                &["reject_permissions"],
                Some("allow_permissions_session"),
                "request_permissions",
            )
        }
        codex::NAME if fields.kind == Some(ToolKind::Edit) => {
            if !has_arguments(&arguments)
                && (fields
                    .locations
                    .as_ref()
                    .is_some_and(|value| !value.is_empty())
                    || fields
                        .content
                        .as_ref()
                        .is_some_and(|value| !value.is_empty()))
            {
                arguments = json!({"locations": fields.locations, "content": fields.content});
            }
            (
                Some("allow_once"),
                &["decline", "cancel"],
                Some("allow_for_session"),
                "apply_patch",
            )
        }
        codex::NAME
            if fields.kind == Some(ToolKind::Execute)
                && !call.tool_call_id.0.starts_with("elicitation") =>
        {
            (
                Some("allow_once"),
                &["decline", "cancel"],
                Some("allow_for_session"),
                "shell_command",
            )
        }
        codex::NAME if call.tool_call_id.0.starts_with("plan-review:") => {
            (None, &["revise_plan"], None, "Codex plan implementation")
        }
        codex::NAME if call.tool_call_id.0.starts_with("elicitation") => {
            (None, &["decline", "cancel"], None, "Codex MCP elicitation")
        }
        _ => (None, &[], None, "ACP tool"),
    };
    let tool_name = name
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback_name);
    let actions = if harness == remote_acp::NAME {
        let offered = |kind| {
            request
                .options
                .iter()
                .find(|option| option.kind == kind)
                .map(|option| option.option_id.clone())
        };
        actions(
            offered(PermissionOptionKind::AllowOnce),
            offered(PermissionOptionKind::RejectOnce),
            None,
        )
    } else {
        supported(request, once, rejects, item)
    };
    let field = |key| prompt.and_then(|p| p.get(key)).and_then(Value::as_str);
    let title = mcp_title
        .as_deref()
        .or_else(|| field("title"))
        .or(request.tool_call.fields.title.as_deref())
        .filter(|title| !title.is_empty())
        .unwrap_or(tool_name);
    let mut reason = field("description")
        .map(|reason| reason.strip_prefix("Reason: ").unwrap_or(reason))
        .filter(|reason| !reason.is_empty())
        .map(str::to_owned);
    if harness == codex::NAME && !has_arguments(&arguments) {
        arguments = Value::Null;
        let message = "Codex did not provide arguments for this tool call.";
        reason = Some(match reason {
            Some(reason) => format!("{reason}\n\n{message}"),
            None => message.to_owned(),
        });
    }
    Approval {
        tool_name: tool_name.to_owned(),
        title: title.to_owned(),
        arguments,
        reason,
        actions,
    }
}

fn claude_item_grant(
    name: Option<&str>,
    request: &RequestPermissionRequest,
) -> Option<&'static str> {
    match name? {
        // The adapter validates read grants as session-only Read rules.
        "Read" | "Glob" | "Grep" => Some("allow-with-updates"),
        // The adapter writes these specific rules to the item's local settings.
        "WebFetch" | "SandboxNetworkAccess" => Some("allow-with-updates"),
        "Skill" => Some("allow-skill-exact"),
        // The pinned adapter's shell option label distinguishes command rules from
        // path rules, directory changes and mixed grants. ACP omits the update bundle.
        "Bash" | "PowerShell" => request.options.iter().find_map(|option| {
            let commands = option
                .name
                .strip_prefix("Yes, and don't ask again for ")?
                .strip_suffix(" commands")?;
            (option.option_id.0.as_ref() == "allow-with-updates"
                && option.kind == PermissionOptionKind::AllowAlways
                && !commands.trim().is_empty())
            .then_some("allow-with-updates")
        }),
        name => {
            // Both Claude MCP paths restrict the option to exact-tool rules.
            // The Floor gives each item private Claude and project settings.
            let (server, tool) = name.strip_prefix("mcp__")?.split_once("__")?;
            (!server.is_empty() && !tool.is_empty() && !name.contains('*'))
                .then_some("allow-with-updates")
        }
    }
}

fn supported(
    request: &RequestPermissionRequest,
    once: Option<&str>,
    rejects: &[&str],
    item: Option<&str>,
) -> Vec<(&'static str, Option<PermissionOptionId>)> {
    use PermissionOptionKind::{AllowAlways, AllowOnce, RejectOnce};
    let option = |id: &str, kind| {
        request
            .options
            .iter()
            .find(|o| o.option_id.0.as_ref() == id && o.kind == kind)
            .map(|o| o.option_id.clone())
    };
    let once = once.and_then(|id| option(id, AllowOnce));
    let item = item.and_then(|id| option(id, AllowAlways));
    let reject = rejects.iter().find_map(|id| option(id, RejectOnce));
    actions(once, reject, item)
}

fn actions(
    once: Option<PermissionOptionId>,
    reject: Option<PermissionOptionId>,
    item: Option<PermissionOptionId>,
) -> Vec<(&'static str, Option<PermissionOptionId>)> {
    once.map(|id| ("allow_once", Some(id)))
        .into_iter()
        .chain([("reject", reject)])
        .chain(item.map(|id| ("allow_for_work_item", Some(id))))
        .collect()
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::v1::schema::{
        RequestPermissionOutcome, RequestPermissionResponse, SelectedPermissionOutcome,
    };

    use super::*;

    fn offers(
        request: &RequestPermissionRequest,
        harness: &str,
        expected: &[(&str, Option<&str>)],
    ) -> Approval {
        let approval = approval(harness, request);
        assert_eq!(approval.actions.len(), expected.len());
        for ((action, id), &(expected_action, expected_id)) in approval.actions.iter().zip(expected)
        {
            assert_eq!(*action, expected_action);
            let reply = RequestPermissionResponse::new(match id {
                Some(id) => {
                    RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id.clone()))
                }
                None => RequestPermissionOutcome::Cancelled,
            });
            let outcome = match expected_id {
                Some(id) => json!({"outcome": "selected", "optionId": id}),
                None => json!({"outcome": "cancelled"}),
            };
            assert_eq!(
                serde_json::to_value(reply).unwrap(),
                json!({"outcome": outcome})
            );
        }
        approval
    }

    #[test]
    fn claude_translates_exact_tool_grant_and_one_shot_choices() {
        let mut request: RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "session", "toolCall": {
                "toolCallId": "tool", "title": "business: record", "rawInput": {"label": "fixture"},
                "_meta": {"claudeCode": {"toolName": "mcp__business__record"}}
            },
            "_meta": {"jetbrains": {"air": {"permission": {"description": "Reason: Synthetic fixture"}}}},
            "options": [
                {"optionId": "allow-with-updates", "kind": "allow_always", "name": "Remember"},
                {"optionId": "reject", "kind": "reject_once", "name": "No"},
                {"optionId": "allow-once", "kind": "allow_once", "name": "Yes"}
            ]
        }))
        .unwrap();
        let result = offers(
            &request,
            claude_code::NAME,
            &[
                ("allow_once", Some("allow-once")),
                ("reject", Some("reject")),
                ("allow_for_work_item", Some("allow-with-updates")),
            ],
        );
        assert_eq!(result.tool_name, "mcp__business__record");
        assert_eq!(result.title, "business: record");
        assert_eq!(result.arguments, json!({"label": "fixture"}));
        assert_eq!(result.reason.as_deref(), Some("Synthetic fixture"));
        let one_shot = [
            ("allow_once", Some("allow-once")),
            ("reject", Some("reject")),
        ];
        for name in ["Bash", "Edit", "Write", "NotebookEdit"] {
            request.tool_call.fields.name = Some(name.into());
            offers(&request, claude_code::NAME, &one_shot);
        }
        for name in [
            "Read",
            "Glob",
            "Grep",
            "WebFetch",
            "SandboxNetworkAccess",
            "mcp__computer-use__record",
        ] {
            request.tool_call.fields.name = Some(name.into());
            offers(
                &request,
                claude_code::NAME,
                &[
                    ("allow_once", Some("allow-once")),
                    ("reject", Some("reject")),
                    ("allow_for_work_item", Some("allow-with-updates")),
                ],
            );
        }
        request.tool_call.fields.name = Some("Skill".into());
        request.options = serde_json::from_value(json!([
            {"optionId": "allow-skill-prefix", "kind": "allow_always", "name": "Allow Skill commands"},
            {"optionId": "allow-skill-exact", "kind": "allow_always", "name": "Allow this Skill"}
        ]))
        .unwrap();
        offers(
            &request,
            claude_code::NAME,
            &[
                ("reject", None),
                ("allow_for_work_item", Some("allow-skill-exact")),
            ],
        );
        request.options[1].kind = PermissionOptionKind::AllowOnce;
        let refusal = offers(&request, claude_code::NAME, &[("reject", None)]);
        assert_eq!(refusal.tool_name, "Skill");
    }

    #[test]
    fn claude_bash_touch_without_native_grant_offers_only_one_shot_choices() {
        let request: RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "session",
            "toolCall": {
                "toolCallId": "tool", "kind": "execute", "name": "Bash",
                "rawInput": {"command": "touch a.txt", "description": "Create empty file a.txt"}
            },
            "options": [
                {"optionId": "allow-once", "name": "Yes", "kind": "allow_once"},
                {"optionId": "reject", "name": "No", "kind": "reject_once"}
            ]
        }))
        .unwrap();
        offers(
            &request,
            claude_code::NAME,
            &[
                ("allow_once", Some("allow-once")),
                ("reject", Some("reject")),
            ],
        );
    }

    #[test]
    fn claude_bash_compound_touch_maps_the_native_command_grant() {
        let request: RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "session",
            "toolCall": {
                "toolCallId": "tool", "kind": "execute", "name": "Bash",
                "rawInput": {
                    "command": "touch d.txt && touch e.txt",
                    "description": "Create empty files d.txt and e.txt"
                }
            },
            "options": [
                {"optionId": "allow-once", "name": "Yes", "kind": "allow_once"},
                {
                    "optionId": "allow-with-updates",
                    "name": "Yes, and don't ask again for touch d.txt and touch e.txt commands",
                    "kind": "allow_always"
                },
                {"optionId": "reject", "name": "No", "kind": "reject_once"}
            ]
        }))
        .unwrap();
        offers(
            &request,
            claude_code::NAME,
            &[
                ("allow_once", Some("allow-once")),
                ("reject", Some("reject")),
                ("allow_for_work_item", Some("allow-with-updates")),
            ],
        );
    }

    #[test]
    fn claude_translates_only_command_only_shell_grants() {
        let mut request: RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "session",
            "toolCall": {"toolCallId": "tool", "kind": "execute"},
            "options": [
                {"optionId": "allow-once", "kind": "allow_once", "name": "Yes"},
                {"optionId": "reject", "kind": "reject_once", "name": "No"},
                {"optionId": "allow-with-updates", "kind": "allow_always", "name": "Remember"}
            ]
        }))
        .unwrap();
        let one_shot = [
            ("allow_once", Some("allow-once")),
            ("reject", Some("reject")),
        ];
        for tool in ["Bash", "PowerShell"] {
            request.tool_call.fields.name = Some(tool.into());
            request.options[2].name = "Yes, and don't ask again for git status commands".into();
            offers(
                &request,
                claude_code::NAME,
                &[
                    one_shot[0],
                    one_shot[1],
                    ("allow_for_work_item", Some("allow-with-updates")),
                ],
            );
            for label in [
                "Yes, allow reading from src/ from this project",
                "Yes, and always allow access to src/ from this project",
                "Yes, and allow access to src/ and git status commands",
                "Yes, and use auto mode",
            ] {
                request.options[2].name = label.into();
                offers(&request, claude_code::NAME, &one_shot);
            }
        }
    }

    #[test]
    fn claude_translates_only_the_supported_plan_mode_options() {
        let mut request: RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "session",
            "toolCall": {"toolCallId": "tool", "kind": "switch_mode", "name": "EnterPlanMode"},
            "options": [
                {"optionId": "allow-once", "kind": "allow_once", "name": "Yes, enter plan mode"},
                {"optionId": "reject", "kind": "reject_once", "name": "No, start implementing now"}
            ]
        }))
        .unwrap();
        offers(
            &request,
            claude_code::NAME,
            &[
                ("allow_once", Some("allow-once")),
                ("reject", Some("reject")),
            ],
        );

        request.tool_call.fields.name = Some("ExitPlanMode".into());
        request.options = serde_json::from_value(json!([
            {"optionId": "exit-plan-auto", "kind": "allow_always", "name": "Yes, and use auto mode"},
            {"optionId": "exit-plan-default", "kind": "allow_once", "name": "Yes, manually approve edits"},
            {"optionId": "reject", "kind": "reject_once", "name": "No, keep planning"}
        ]))
        .unwrap();
        offers(
            &request,
            claude_code::NAME,
            &[
                ("allow_once", Some("exit-plan-default")),
                ("reject", Some("reject")),
            ],
        );
        request.options.remove(1);
        let refusal = offers(&request, claude_code::NAME, &[("reject", Some("reject"))]);
        assert_eq!(refusal.tool_name, "ExitPlanMode");
    }

    #[test]
    fn remote_acp_selects_only_the_offered_standard_one_shot_ids() {
        let request: RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "session",
            "toolCall": {"toolCallId": "call", "name": "remote.record", "title": "Record"},
            "options": [
                {"optionId": "remember", "kind": "allow_always", "name": "Always"},
                {"optionId": "block", "kind": "reject_always", "name": "Block"},
                {"optionId": "remote.no", "kind": "reject_once", "name": "Refuse"},
                {"optionId": "remote.yes", "kind": "allow_once", "name": "Proceed"}
            ]
        }))
        .unwrap();
        let result = offers(
            &request,
            remote_acp::NAME,
            &[
                ("allow_once", Some("remote.yes")),
                ("reject", Some("remote.no")),
            ],
        );
        assert_eq!(result.tool_name, "remote.record");
    }

    #[test]
    fn codex_translates_live_mcp_choices_and_ignores_durable_grants() {
        let mut request: RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "session", "toolCall": {
                "toolCallId": "tool", "kind": "execute", "title": "mcp.business.record",
                "rawInput": {"server": "business", "tool": "record", "arguments": {"label": "fixture"}}
            },
            "_meta": {"is_mcp_tool_approval": true, "permission_prompt": {"description": "Synthetic fixture"}},
            "options": [
                {"optionId": "allow_always", "kind": "allow_always", "name": "Always"},
                {"optionId": "allow_session", "kind": "allow_always", "name": "Session"},
                {"optionId": "cancel", "kind": "reject_once", "name": "Cancel"},
                {"optionId": "allow_once", "kind": "allow_once", "name": "Allow"}
            ]
        })).unwrap();
        let result = offers(
            &request,
            codex::NAME,
            &[
                ("allow_once", Some("allow_once")),
                ("reject", Some("cancel")),
                ("allow_for_work_item", Some("allow_session")),
            ],
        );
        assert_eq!(result.tool_name, "mcp.business.record");
        assert_eq!(result.title, "Run record on business");
        assert_eq!(result.arguments, json!({"label": "fixture"}));
        assert_eq!(result.reason.as_deref(), Some("Synthetic fixture"));
        request.tool_call.fields.raw_input = Some(json!({"label": "direct"}));
        let direct = approval(codex::NAME, &request);
        assert_eq!(direct.arguments, json!({"label": "direct"}));
        assert_eq!(direct.reason.as_deref(), Some("Synthetic fixture"));

        for input in [
            None,
            Some(json!({})),
            Some(json!({"server": "business", "tool": "record", "arguments": {}})),
        ] {
            request.tool_call.fields.raw_input = input;
            let missing = approval(codex::NAME, &request);
            assert!(missing.arguments.is_null());
            assert_eq!(
                missing.reason.as_deref(),
                Some("Synthetic fixture\n\nCodex did not provide arguments for this tool call.")
            );
        }
        request.options.remove(1);
        offers(
            &request,
            codex::NAME,
            &[
                ("allow_once", Some("allow_once")),
                ("reject", Some("cancel")),
            ],
        );
        request.meta = None;
        request.tool_call.fields.raw_input = Some(json!({}));
        let missing = offers(
            &request,
            codex::NAME,
            &[
                ("allow_once", Some("allow_once")),
                ("reject", Some("cancel")),
            ],
        );
        assert!(missing.arguments.is_null());
        assert_eq!(
            missing.reason.as_deref(),
            Some("Codex did not provide arguments for this tool call.")
        );
        request.tool_call.fields.raw_input = Some(json!({"command": "cargo test"}));
        let direct = approval(codex::NAME, &request);
        assert_eq!(direct.arguments, json!({"command": "cargo test"}));
        assert_eq!(direct.reason, None);

        request.tool_call.fields.kind = Some(ToolKind::Edit);
        request.tool_call.fields.raw_input = None;
        request.options = serde_json::from_value(json!([
            {"optionId": "allow_once", "kind": "allow_once", "name": "Yes, proceed"},
            {"optionId": "allow_for_session", "kind": "allow_always", "name": "Yes, and don't ask again for these files"},
            {"optionId": "cancel", "kind": "reject_once", "name": "No, and tell Codex what to do differently"}
        ]))
        .unwrap();
        offers(
            &request,
            codex::NAME,
            &[
                ("allow_once", Some("allow_once")),
                ("reject", Some("cancel")),
                ("allow_for_work_item", Some("allow_for_session")),
            ],
        );

        request.tool_call.fields.kind = Some(ToolKind::Execute);
        request
            .options
            .push(agent_client_protocol::v1::schema::PermissionOption::new(
                "decline",
                "No, continue without running it",
                PermissionOptionKind::RejectOnce,
            ));
        offers(
            &request,
            codex::NAME,
            &[
                ("allow_once", Some("allow_once")),
                ("reject", Some("decline")),
                ("allow_for_work_item", Some("allow_for_session")),
            ],
        );

        request.tool_call.fields.kind = Some(ToolKind::SwitchMode);
        request.tool_call.tool_call_id = "plan-review:fixture".into();
        request.options = serde_json::from_value(json!([
            {"optionId": "implement_plan", "kind": "allow_once", "name": "Yes, implement this plan"},
            {"optionId": "revise_plan", "kind": "reject_once", "name": "No, and tell Codex what to do differently"}
        ]))
        .unwrap();
        let refusal = offers(&request, codex::NAME, &[("reject", Some("revise_plan"))]);
        assert_eq!(refusal.tool_name, "Codex plan implementation");
    }
}
