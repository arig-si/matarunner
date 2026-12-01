use std::{collections::BTreeMap, fmt::Write as _, fs, path::Path};

use agent_client_protocol::{AcpAgentConfig, Error, ErrorCode};
use serde::Deserialize;

use super::{Harness, SystemPromptRoute, Tools, Transport};
use crate::{
    config::{Codex, ModelProxy, RUNNER_TOKEN},
    matara::McpServers,
    prompt::TOOLS_SERVER,
    spend::Spend,
};

pub const NAME: &str = "codex";
const PROVIDER: &str = "matara";
const KEY_VAR: &str = "MODEL_PROXY_KEY";
const FULL_ACCESS: &str = "agent-full-access";
const CONTAINER: &str = "permission-profile:container";
const BUILTIN_PERMISSIONS: &str =
    "approval_policy = \"never\"\nsandbox_mode = \"danger-full-access\"\n";
const CONTAINER_PERMISSIONS: &str = r#"approval_policy = "on-request"
approvals_reviewer = "user"
default_permissions = "container"

[permissions.container.filesystem]
":root" = "write"

[permissions.container.network]
enabled = true
"#;

/// codex-acp's session option for Codex's fast variant, and the value that turns it on. The option
/// is offered only for a model that has a fast variant.
pub const FAST_OPTION: &str = "fast-mode";
const FAST_ON: &str = "on";
/// What the table of prices calls the fast variant of a model: `<model>:fast`.
const FAST_PRICE: &str = "fast";

/// A `codex` profile's `harness_settings`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Whether the session runs the model's fast variant: faster, and dearer per token.
    #[serde(default)]
    pub fast: bool,
    #[serde(default)]
    mode: Mode,
    #[serde(default)]
    mcp_approvals: BTreeMap<String, McpApprovals>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Mode {
    #[default]
    AgentFullAccess,
    Agent,
    ReadOnly,
    WorkspaceWrite,
    #[serde(rename = "permission-profile:container")]
    Container,
}

impl Mode {
    fn id(self) -> &'static str {
        match self {
            Self::AgentFullAccess => FULL_ACCESS,
            Self::Agent => "agent",
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::Container => CONTAINER,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct McpApprovals {
    default_tools_approval_mode: Option<ApprovalMode>,
    tools: BTreeMap<String, McpTool>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct McpTool {
    approval_mode: ApprovalMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ApprovalMode {
    Auto,
    Writes,
    Prompt,
    Approve,
}

impl ApprovalMode {
    fn id(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Writes => "writes",
            Self::Prompt => "prompt",
            Self::Approve => "approve",
        }
    }
}

impl Settings {
    pub fn parse(v: &serde_json::Value, servers: &McpServers) -> Result<Settings, String> {
        if v.is_null() {
            return Ok(Settings::default());
        }
        let invalid =
            |message: &str| format!("the profile's harness_settings for {NAME}: {message}");
        let settings: Self =
            serde_json::from_value(v.clone()).map_err(|e| invalid(&e.to_string()))?;
        for (name, approvals) in &settings.mcp_approvals {
            let field = format!("mcp_approvals.{name}");
            if !servers.external.contains_key(name) {
                return Err(invalid(&format!(
                    "{field} must name a declared external MCP server"
                )));
            }
            if approvals.tools.keys().any(String::is_empty) {
                return Err(invalid(&format!("{field} must have nonempty tool names")));
            }
        }
        Ok(settings)
    }
}

pub fn harness(
    c: &Codex,
    proxy: Option<&ModelProxy>,
    settings: &Settings,
    home: &Path,
    skills: &Path,
    servers: &McpServers,
) -> Result<Harness, String> {
    let proxy = proxy.ok_or(
        "MATARUNNER_MODEL_PROXY_URL and MATARUNNER_MODEL_PROXY_KEY are required to run Codex",
    )?;
    write_home(home, &proxy.url, skills, servers, settings)
        .map_err(|e| format!("cannot write Codex's config in {}: {e}", home.display()))?;
    Ok(Harness {
        name: NAME,
        transport: Transport::Spawn(
            AcpAgentConfig::new(&c.command)
                .env("CODEX_HOME", home.display().to_string())
                .env(KEY_VAR, proxy.key.expose())
                .env("NO_BROWSER", "1")
                .env("INITIAL_AGENT_MODE", settings.mode.id()),
        ),
        authenticate: None,
        session_options: [("mode", settings.mode.id())]
            .into_iter()
            .chain(settings.fast.then_some((FAST_OPTION, FAST_ON)))
            .collect(),
        price_variant: settings.fast.then_some(FAST_PRICE),
        session_meta: None,
        takes_skills: true,
        tools: Tools::ConfiguredHttp,
        system_prompt: SystemPromptRoute::Session,
        spend: Spend::Priced(c.prices.clone()),
    })
}

pub fn session_missing(error: &Error, id: &str) -> bool {
    // Codex ACP v1 can pass the app-server's lookup failure through as an internal error.
    error.code == ErrorCode::INTERNAL_ERROR
        && error
            .data
            .as_ref()
            .and_then(|data| data["details"].as_str())
            .is_some_and(|detail| {
                detail == format!("thread not loaded: {id}")
                    || detail == format!("no rollout found for thread id {id}")
            })
}

fn write_home(
    home: &Path,
    proxy_url: &str,
    skills: &Path,
    servers: &McpServers,
    settings: &Settings,
) -> std::io::Result<()> {
    fs::create_dir_all(home)?;
    // Codex reads the Skills of `$CODEX_HOME/skills` natively.
    let link = home.join("skills");
    if link.symlink_metadata().is_ok() {
        fs::remove_file(&link).or_else(|_| fs::remove_dir_all(&link))?;
    }
    std::os::unix::fs::symlink(skills, &link)?;
    fs::write(
        home.join("config.toml"),
        config_toml(proxy_url, servers, settings),
    )
}

// TOML's basic strings share JSON escaping except for unescaped DEL.
fn quote(s: &str) -> String {
    serde_json::Value::from(s)
        .to_string()
        .replace('\u{7f}', "\\u007f")
}

fn config_toml(proxy_url: &str, servers: &McpServers, settings: &Settings) -> String {
    let permissions = if matches!(settings.mode, Mode::Container) {
        CONTAINER_PERMISSIONS
    } else {
        BUILTIN_PERMISSIONS
    };
    let mut config = format!(
        "model_provider = {p}\n{permissions}\n[model_providers.{PROVIDER}]\nname = {p}\nbase_url = {u}\nenv_key = {k}\nwire_api = \"responses\"\n",
        p = quote(PROVIDER),
        u = quote(&format!("{proxy_url}/v1")),
        k = quote(KEY_VAR),
    );
    let matara = McpApprovals {
        default_tools_approval_mode: Some(ApprovalMode::Approve),
        ..McpApprovals::default()
    };

    for (name, url) in servers.iter() {
        let table = format!("mcp_servers.{}", quote(name));
        writeln!(
            config,
            "\n[{table}]\nbearer_token_env_var = {}\nurl = {}",
            quote(RUNNER_TOKEN),
            quote(url)
        )
        .unwrap();
        let approvals = if name == TOOLS_SERVER {
            Some(&matara)
        } else {
            settings.mcp_approvals.get(name)
        };
        let Some(approvals) = approvals else { continue };
        if let Some(mode) = approvals.default_tools_approval_mode {
            writeln!(config, "default_tools_approval_mode = {}", quote(mode.id())).unwrap();
        }
        for (tool, setting) in &approvals.tools {
            writeln!(
                config,
                "\n[{table}.tools.{}]\napproval_mode = {}",
                quote(tool),
                quote(setting.approval_mode.id())
            )
            .unwrap();
        }
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn servers() -> McpServers {
        McpServers {
            matara: "http://matara.example/work_items/w/mcp".into(),
            external: BTreeMap::new(),
        }
    }

    #[test]
    fn points_codex_at_the_model_proxy_without_its_key() {
        let toml = config_toml(
            "http://proxy.example:8317",
            &servers(),
            &Settings::default(),
        );
        assert!(toml.starts_with("model_provider = \"matara\"\n"), "{toml}");
        assert!(toml.contains("[model_providers.matara]\n"), "{toml}");
        assert!(
            toml.contains("base_url = \"http://proxy.example:8317/v1\"\n"),
            "{toml}"
        );
        assert!(toml.contains("env_key = \"MODEL_PROXY_KEY\"\n"), "{toml}");
        assert!(toml.contains("wire_api = \"responses\"\n"), "{toml}");
    }

    #[test]
    fn asks_for_the_fast_variant_only_when_the_profile_does() {
        let c = Codex {
            command: "codex-acp".into(),
            prices: Default::default(),
        };
        let proxy = ModelProxy {
            url: "http://proxy.example:8317".into(),
            key: crate::config::Secret("k".into()),
        };
        let home =
            std::env::temp_dir().join(format!("matarunner-codex-fast-{}", std::process::id()));
        let build = |settings: &Settings| {
            harness(
                &c,
                Some(&proxy),
                settings,
                &home,
                &home.join("skills-src"),
                &servers(),
            )
            .unwrap()
        };
        let plain = build(&Settings::default());
        assert_eq!(plain.session_options, vec![("mode", FULL_ACCESS)]);
        assert_eq!(plain.price_variant, None);
        let fast = build(&Settings {
            fast: true,
            ..Settings::default()
        });
        assert_eq!(
            fast.session_options,
            vec![("mode", FULL_ACCESS), ("fast-mode", "on")]
        );
        assert_eq!(fast.price_variant, Some("fast"));
    }

    #[test]
    fn reads_the_profile_settings_and_refuses_unknown_ones() {
        assert_eq!(
            Settings::parse(&json!(null), &servers()).unwrap(),
            Settings::default()
        );
        assert_eq!(
            Settings::parse(&json!({}), &servers()).unwrap(),
            Settings::default()
        );
        assert!(
            Settings::parse(&json!({"fast": true}), &servers())
                .unwrap()
                .fast
        );
        assert!(Settings::parse(&json!({"fast": "yes"}), &servers()).is_err());
        assert!(Settings::parse(&json!({"speed": 1}), &servers()).is_err());
    }

    #[test]
    fn runs_commands_unasked_and_unsandboxed() {
        let toml = config_toml(
            "http://proxy.example:8317",
            &servers(),
            &Settings::default(),
        );
        assert!(toml.contains("approval_policy = \"never\"\n"), "{toml}");
        assert!(
            toml.contains("sandbox_mode = \"danger-full-access\"\n"),
            "{toml}"
        );
        assert!(!toml.contains("auto_review"), "{toml}");
    }

    #[test]
    fn always_approves_matara_and_preserves_container_permissions() {
        const MATARA: &str = concat!(
            "[mcp_servers.\"matara\"]\n",
            "bearer_token_env_var = \"MATARUNNER_RUNNER_TOKEN\"\n",
            "url = \"http://matara.example/work_items/w/mcp\"\n",
            "default_tools_approval_mode = \"approve\"\n",
        );
        let servers = servers();
        for mode in [
            "agent-full-access",
            "agent",
            "read-only",
            "workspace-write",
            CONTAINER,
        ] {
            let settings = Settings::parse(&json!({"mode": mode}), &servers).unwrap();
            let config = config_toml("http://proxy.example", &servers, &settings);
            assert!(config.contains(MATARA), "{config}");
            if mode == CONTAINER {
                assert_eq!(settings.mode.id(), CONTAINER);
                for field in [
                    "approval_policy = \"on-request\"",
                    "approvals_reviewer = \"user\"",
                    "default_permissions = \"container\"",
                    "[permissions.container.filesystem]\n\":root\" = \"write\"",
                    "[permissions.container.network]\nenabled = true",
                ] {
                    assert!(config.contains(field), "missing {field} in {config}");
                }
            }
        }
    }

    #[test]
    fn only_accepts_native_approvals_for_declared_external_servers() {
        let mut servers = servers();
        servers
            .external
            .insert("crm".into(), format!("{}/crm", servers.matara));
        for (setting, field) in [
            (
                json!({"mcp_servers": {"crm": {"command": "fixture"}}}),
                "mcp_servers",
            ),
            (
                json!({"mcp_approvals": {"crm": {"url": "http://other.example/mcp"}}}),
                "url",
            ),
            (
                json!({"mcp_approvals": {"unknown": {}}}),
                "mcp_approvals.unknown",
            ),
            (
                json!({"mcp_approvals": {"matara": {"default_tools_approval_mode": "prompt"}}}),
                "mcp_approvals.matara",
            ),
        ] {
            let error = Settings::parse(&setting, &servers).unwrap_err();
            assert!(error.contains(field), "{error}");
        }
    }

    #[test]
    fn links_the_station_skills_into_codex_home() {
        let dir =
            std::env::temp_dir().join(format!("matarunner-codex-test-{}", std::process::id()));
        let skills = dir.join("skills-src");
        fs::create_dir_all(skills.join("one")).unwrap();
        fs::write(skills.join("one/SKILL.md"), "x").unwrap();
        let home = dir.join("home");
        write_home(
            &home,
            "http://proxy.example:8317",
            &skills,
            &servers(),
            &Settings::default(),
        )
        .unwrap();
        write_home(
            &home,
            "http://proxy.example:8317",
            &skills,
            &servers(),
            &Settings::default(),
        )
        .unwrap();
        assert!(home.join("skills/one/SKILL.md").exists());
        assert!(home.join("config.toml").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
