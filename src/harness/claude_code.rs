use std::path::{Path, PathBuf};

use agent_client_protocol::AcpAgentConfig;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{Harness, SystemPromptRoute, Tools, Transport};
use crate::{
    config::{ClaudeCode, ModelProxy},
    prompt::TOOLS_SERVER,
    spend::Spend,
};

pub const NAME: &str = "claude-code";
/// The name Matara's Floors use for this harness.
pub const MATARA_NAME: &str = "claude_code";

/// A `claude_code` profile's `harness_settings`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    mode: Mode,
    /// Claude Code's settings.json for the Station's sessions.
    #[serde(default)]
    pub settings_json: Map<String, Value>,
    /// Whether the session may start subagents.
    #[serde(default = "yes")]
    pub subagents: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Mode {
    Default,
    AcceptEdits,
    Plan,
    Auto,
    #[default]
    BypassPermissions,
}

impl Mode {
    fn id(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Plan => "plan",
            Self::Auto => "auto",
            Self::BypassPermissions => "bypassPermissions",
        }
    }
}

fn yes() -> bool {
    true
}

impl Settings {
    pub fn read(v: &Value) -> Result<Self, String> {
        let v = if v.is_null() { json!({}) } else { v.clone() };
        let s: Settings = serde_json::from_value(v)
            .map_err(|e| format!("the profile's harness_settings for {MATARA_NAME}: {e}"))?;
        if s.settings_json.contains_key("apiKeyHelper") {
            return Err(format!(
                "the profile's harness_settings for {MATARA_NAME}: settings_json may not set apiKeyHelper; the runner gives Claude Code its model access"
            ));
        }
        if let Some(env) = s.settings_json.get("env").and_then(Value::as_object)
            && let Some(k) = env
                .keys()
                .find(|k| k.starts_with("ANTHROPIC_") || *k == "CLAUDE_CONFIG_DIR")
        {
            return Err(format!(
                "the profile's harness_settings for {MATARA_NAME}: settings_json may not set env.{k}; the runner gives Claude Code its model access"
            ));
        }
        Ok(s)
    }
}

fn native_settings(settings: &Settings) -> Value {
    let mut settings = Value::Object(settings.settings_json.clone());
    let wildcard = Value::String(format!("mcp__{TOOLS_SERVER}__*"));
    let permissions = &mut settings["permissions"];
    if !permissions.is_object() {
        *permissions = json!({});
    }
    let allow = &mut permissions["allow"];
    if !allow.is_array() {
        *allow = json!([]);
    }
    let allow = allow.as_array_mut().expect("allow is an array");
    if !allow.contains(&wildcard) {
        allow.push(wildcard);
    }
    settings
}

/// Claude Code's own folder: its settings.json and, as `skills`, the Station's Skills.
fn config_dir(home: &Path, skills: &Path, s: &Settings) -> Result<PathBuf, String> {
    let dir = home.join("claude");
    let fail = |e: std::io::Error| {
        format!(
            "cannot write Claude Code's config in {}: {e}",
            dir.display()
        )
    };
    std::fs::create_dir_all(&dir).map_err(fail)?;
    let text = serde_json::to_string_pretty(&native_settings(s)).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("settings.json"), text).map_err(fail)?;
    let link = dir.join("skills");
    if link.symlink_metadata().is_ok() {
        std::fs::remove_file(&link)
            .or_else(|_| std::fs::remove_dir_all(&link))
            .map_err(fail)?;
    }
    std::os::unix::fs::symlink(skills, &link).map_err(fail)?;
    Ok(dir)
}

pub fn harness(
    c: &ClaudeCode,
    proxy: Option<&ModelProxy>,
    settings: &Value,
    home: &Path,
    skills: &Path,
    assignment_env: &[(&str, &str)],
) -> Result<Harness, String> {
    let mut settings = Settings::read(settings)?;
    let profile_home = settings
        .settings_json
        .get_mut("env")
        .and_then(Value::as_object_mut)
        .and_then(|env| {
            for (name, _) in assignment_env {
                env.remove(*name);
            }
            env.get("HOME").and_then(Value::as_str).map(str::to_owned)
        });
    let proxy = proxy.ok_or(
        "MATARUNNER_MODEL_PROXY_URL and MATARUNNER_MODEL_PROXY_KEY are required to run Claude Code",
    )?;
    let dir = config_dir(home, skills, &settings)?;
    tracing::info!(config_dir = %dir.display(), subagents = settings.subagents, "Claude Code's config");
    Ok(Harness {
        name: NAME,
        transport: Transport::Spawn(
            AcpAgentConfig::new(&c.command)
                .env("ANTHROPIC_BASE_URL", &proxy.url)
                .env("ANTHROPIC_AUTH_TOKEN", proxy.key.expose())
                .env("CLAUDE_CONFIG_DIR", dir.display().to_string())
                .env("DISABLE_AUTOUPDATER", "1")
                .env("CLAUDE_AGENT_ACP_PROTOCOL", "v1")
                .env("MCP_PROTOCOL_NEGOTIATION", "legacy")
                .envs(profile_home.map(|home| ("HOME", home))),
        ),
        launch_config: None,
        authenticate: None,
        session_options: vec![("mode", settings.mode.id())],
        price_variant: None,
        session_meta: session_meta(&settings),
        takes_skills: true,
        tools: Tools::ClaudeHttp,
        system_prompt: SystemPromptRoute::Session,
        spend: Spend::Reported,
    })
}

fn session_meta(s: &Settings) -> Option<Map<String, Value>> {
    if s.subagents {
        return None;
    }
    // Claude Code names its subagent tool Agent, and Task before that.
    json!({"claudeCode": {"options": {"disallowedTools": ["Agent", "Task"]}}})
        .as_object()
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_settings_json_and_subagents() {
        let s = Settings::read(&json!({"settings_json": {"model": "m", "permissions": {"deny": ["WebFetch"]}}, "subagents": false})).unwrap();
        assert_eq!(s.settings_json["model"], "m");
        assert!(!s.subagents);
        let s = Settings::read(&json!({})).unwrap();
        assert!(s.settings_json.is_empty() && s.subagents);
        assert_eq!(s.mode.id(), "bypassPermissions");
        assert_eq!(
            Settings::read(&json!({"mode": "default"}))
                .unwrap()
                .mode
                .id(),
            "default"
        );
        assert_eq!(Settings::read(&Value::Null).unwrap(), s);
        assert!(session_meta(&s).is_none());
    }

    #[test]
    fn refuses_what_it_does_not_know_and_rerouting_the_model() {
        let e = Settings::read(&json!({"builtin_skills": ["loop"]})).unwrap_err();
        assert!(e.contains("unknown field `builtin_skills`"), "{e}");
        assert!(Settings::read(&json!({"subagents": "no"})).is_err());
        assert!(Settings::read(&json!({"settings_json": []})).is_err());
        let e = Settings::read(&json!({"settings_json": {"apiKeyHelper": "x"}})).unwrap_err();
        assert!(e.contains("apiKeyHelper"), "{e}");
        let e = Settings::read(
            &json!({"settings_json": {"env": {"ANTHROPIC_BASE_URL": "http://proxy.example"}}}),
        )
        .unwrap_err();
        assert!(e.contains("env.ANTHROPIC_BASE_URL"), "{e}");
        assert!(Settings::read(&json!({"settings_json": {"env": {"FOO": "1"}}})).is_ok());
    }

    #[test]
    fn adds_native_matara_allow_without_removing_explicit_rules() {
        for mode in [
            "default",
            "acceptEdits",
            "plan",
            "auto",
            "bypassPermissions",
        ] {
            let settings = Settings::read(&json!({
                "mode": mode,
                "settings_json": {"permissions": {
                    "allow": ["Read"],
                    "ask": ["mcp__matara", "mcp__matara__*", "mcp__business__record", "mcp__*"],
                    "deny": ["mcp__matara__work_item", "mcp__matara-other__*", "WebFetch"]
                }}
            }))
            .unwrap();
            assert_eq!(
                native_settings(&settings)["permissions"],
                json!({
                    "allow": ["Read", "mcp__matara__*"],
                    "ask": ["mcp__matara", "mcp__matara__*", "mcp__business__record", "mcp__*"],
                    "deny": ["mcp__matara__work_item", "mcp__matara-other__*", "WebFetch"]
                })
            );
        }
    }

    #[test]
    fn writes_settings_json_and_links_the_skills_in_its_config_dir() {
        let home = std::env::temp_dir().join(format!("matarunner-cc-{}", std::process::id()));
        let skills = home.join("skills");
        std::fs::create_dir_all(skills.join("deploy")).unwrap();
        let s =
            Settings::read(&json!({"settings_json": {"model": "m"}, "subagents": false})).unwrap();
        for _ in 0..2 {
            let dir = config_dir(&home, &skills, &s).unwrap();
            assert_eq!(dir, home.join("claude"));
            let written: Value =
                serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap())
                    .unwrap();
            assert_eq!(
                written,
                json!({"model": "m", "permissions": {"allow": ["mcp__matara__*"]}})
            );
            assert_eq!(std::fs::read_link(dir.join("skills")).unwrap(), skills);
            assert!(dir.join("skills/deploy").is_dir());
        }
        assert_eq!(
            Value::Object(session_meta(&s).unwrap()),
            json!({"claudeCode": {"options": {"disallowedTools": ["Agent", "Task"]}}})
        );
        std::fs::remove_dir_all(&home).unwrap();
    }
}
