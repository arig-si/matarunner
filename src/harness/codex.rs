use std::{collections::BTreeMap, fmt::Write as _, fs, path::Path};

use agent_client_protocol::{AcpAgentConfig, Error, ErrorCode};
use serde::Deserialize;

use super::{Harness, SystemPromptRoute, Tools, Transport};
use crate::{
    config::{Codex, ModelProxy, RUNNER_TOKEN},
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
    mcp_servers: BTreeMap<String, McpServer>,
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
struct McpServer {
    url: Option<String>,
    command: Option<String>,
    args: Option<Vec<String>>,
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
    pub fn parse(v: &serde_json::Value) -> Result<Settings, String> {
        if v.is_null() {
            return Ok(Settings::default());
        }
        let invalid =
            |message: &str| format!("the profile's harness_settings for {NAME}: {message}");
        let settings: Self =
            serde_json::from_value(v.clone()).map_err(|e| invalid(&e.to_string()))?;
        for (name, server) in &settings.mcp_servers {
            let field = format!("mcp_servers.{name}");
            if name.is_empty() || server.tools.keys().any(String::is_empty) {
                return Err(invalid(&format!(
                    "{field} must have nonempty server and tool names"
                )));
            }
            match (&server.url, &server.command, &server.args) {
                (None, None, None) if name == TOOLS_SERVER => {}
                _ if name == TOOLS_SERVER => {
                    return Err(invalid(
                        "mcp_servers.matara must use the runner's transport",
                    ));
                }
                (Some(url), None, None) => {
                    if !reqwest::Url::parse(url)
                        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
                    {
                        return Err(invalid(&format!("{field}.url must be an HTTP(S) URL")));
                    }
                }
                (None, Some(command), _) if !command.trim().is_empty() => {}
                _ => {
                    return Err(invalid(&format!(
                        "{field} requires either url or command with optional args"
                    )));
                }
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
    mcp_url: &str,
) -> Result<Harness, String> {
    let proxy = proxy.ok_or(
        "MATARUNNER_MODEL_PROXY_URL and MATARUNNER_MODEL_PROXY_KEY are required to run Codex",
    )?;
    write_home(home, &proxy.url, skills, mcp_url, settings)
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
    mcp_url: &str,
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
        config_toml(proxy_url, mcp_url, settings),
    )
}

// TOML's basic strings share JSON escaping except for unescaped DEL.
fn quote(s: &str) -> String {
    serde_json::Value::from(s)
        .to_string()
        .replace('\u{7f}', "\\u007f")
}

fn config_toml(proxy_url: &str, mcp_url: &str, settings: &Settings) -> String {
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
    let mut servers = settings.mcp_servers.clone();
    let matara = servers.entry(TOOLS_SERVER.to_owned()).or_default();
    matara.url = Some(mcp_url.to_owned());
    matara
        .default_tools_approval_mode
        .get_or_insert(ApprovalMode::Approve);

    for (name, server) in servers {
        let table = format!("mcp_servers.{}", quote(&name));
        writeln!(config, "\n[{table}]").unwrap();
        if name == TOOLS_SERVER {
            writeln!(config, "bearer_token_env_var = {}", quote(RUNNER_TOKEN)).unwrap();
        }
        if let Some(url) = server.url {
            writeln!(config, "url = {}", quote(&url)).unwrap();
        }
        if let Some(command) = server.command {
            writeln!(config, "command = {}", quote(&command)).unwrap();
        }
        if let Some(args) = server.args {
            let args = args
                .iter()
                .map(|arg| quote(arg))
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(config, "args = [{args}]").unwrap();
        }
        if let Some(mode) = server.default_tools_approval_mode {
            writeln!(config, "default_tools_approval_mode = {}", quote(mode.id())).unwrap();
        }
        for (tool, setting) in server.tools {
            writeln!(
                config,
                "\n[{table}.tools.{}]\napproval_mode = {}",
                quote(&tool),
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

    #[test]
    fn points_codex_at_the_model_proxy_without_its_key() {
        let toml = config_toml(
            "http://proxy.example:8317",
            "http://matara.example/work_items/w/mcp",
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
                "http://matara.example/work_items/w/mcp",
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
        use serde_json::json;
        assert_eq!(Settings::parse(&json!(null)).unwrap(), Settings::default());
        assert_eq!(Settings::parse(&json!({})).unwrap(), Settings::default());
        assert!(Settings::parse(&json!({"fast": true})).unwrap().fast);
        assert!(Settings::parse(&json!({"fast": "yes"})).is_err());
        assert!(Settings::parse(&json!({"speed": 1})).is_err());
    }

    #[test]
    fn runs_commands_unasked_and_unsandboxed() {
        let toml = config_toml(
            "http://proxy.example:8317",
            "http://matara.example/work_items/w/mcp",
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
    fn defaults_matara_to_approve_and_preserves_explicit_tool_rules() {
        for mode in [
            "agent-full-access",
            "agent",
            "read-only",
            "workspace-write",
            CONTAINER,
        ] {
            for (matara, expected_default) in [
                (serde_json::json!({}), "approve"),
                (
                    serde_json::json!({
                        "tools": {"work_item": {"approval_mode": "prompt"}}
                    }),
                    "approve",
                ),
                (
                    serde_json::json!({
                        "default_tools_approval_mode": "prompt",
                        "tools": {"work_item": {"approval_mode": "prompt"}}
                    }),
                    "prompt",
                ),
            ] {
                let settings = Settings::parse(&serde_json::json!({
                    "mode": mode,
                    "mcp_servers": {
                        "matara": matara,
                        "business": {
                            "command": "fixture",
                            "default_tools_approval_mode": "prompt"
                        }
                    }
                }))
                .unwrap();
                let config = config_toml(
                    "http://proxy.example",
                    "http://matara.example/mcp",
                    &settings,
                );
                assert!(
                    config.contains(&format!(
                        concat!(
                            "[mcp_servers.\"matara\"]\n",
                            "bearer_token_env_var = \"MATARUNNER_RUNNER_TOKEN\"\n",
                            "url = \"http://matara.example/mcp\"\n",
                            "default_tools_approval_mode = \"{}\""
                        ),
                        expected_default
                    )),
                    "{config}"
                );
                assert_eq!(
                    config.contains(concat!(
                        "[mcp_servers.\"matara\".tools.\"work_item\"]\n",
                        "approval_mode = \"prompt\""
                    )),
                    matara.get("tools").is_some(),
                    "{config}"
                );
                assert!(
                    config.contains(concat!(
                        "[mcp_servers.\"business\"]\n",
                        "command = \"fixture\"\n",
                        "default_tools_approval_mode = \"prompt\""
                    )),
                    "{config}"
                );
            }
        }
    }

    #[test]
    fn writes_native_mcp_approval_settings_and_keeps_the_matara_transport() {
        let settings = Settings::parse(&serde_json::json!({
            "mode": "permission-profile:container",
            "mcp_servers": {
                "business": {
                    "url": "http://127.0.0.1:17631/mcp",
                    "default_tools_approval_mode": "auto",
                    "tools": {"record.item": {"approval_mode": "prompt"}}
                },
                "fixture": {"command": "python3", "args": ["mcp.py"]},
            }
        }))
        .unwrap();
        let config = config_toml(
            "http://proxy.example",
            "http://matara.example/mcp",
            &settings,
        );

        assert_eq!(settings.mode.id(), "permission-profile:container");
        for field in [
            "approval_policy = \"on-request\"",
            "approvals_reviewer = \"user\"",
            "default_permissions = \"container\"",
            "[permissions.container.filesystem]\n\":root\" = \"write\"",
            "[permissions.container.network]\nenabled = true",
            "[mcp_servers.\"business\"]\nurl = \"http://127.0.0.1:17631/mcp\"\ndefault_tools_approval_mode = \"auto\"",
            "[mcp_servers.\"business\".tools.\"record.item\"]\napproval_mode = \"prompt\"",
            "[mcp_servers.\"fixture\"]\ncommand = \"python3\"\nargs = [\"mcp.py\"]",
            "[mcp_servers.\"matara\"]\nbearer_token_env_var = \"MATARUNNER_RUNNER_TOKEN\"\nurl = \"http://matara.example/mcp\"\ndefault_tools_approval_mode = \"approve\"",
        ] {
            assert!(config.contains(field), "missing {field} in {config}");
        }
        assert!(
            Settings::parse(&serde_json::json!({
                "mcp_servers": {"matara": {"url": "http://other.example/mcp"}}
            }))
            .unwrap_err()
            .contains("mcp_servers.matara")
        );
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
            "http://matara.example/work_items/w/mcp",
            &Settings::default(),
        )
        .unwrap();
        write_home(
            &home,
            "http://proxy.example:8317",
            &skills,
            "http://matara.example/work_items/w/mcp",
            &Settings::default(),
        )
        .unwrap();
        assert!(home.join("skills/one/SKILL.md").exists());
        assert!(home.join("config.toml").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
