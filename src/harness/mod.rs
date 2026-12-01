mod approval;
pub use approval::{Approval, approval};
pub(crate) use approval::{codex_mcp_arguments, is_codex_mcp_approval};
mod claude_code;
pub mod codex;
mod remote_acp;

use std::path::Path;

use agent_client_protocol::{AcpAgent, AcpAgentConfig, Client, DynConnectTo, Error, ErrorCode};
use agent_client_protocol_http::HttpClient;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{
    config::{Config, Secret},
    matara::{McpServers, Profile},
    skills::Installed,
    spend::Spend,
};

pub enum Transport {
    Spawn(AcpAgentConfig),
    Dial { url: String, secret: Secret },
}

pub enum Tools {
    ClaudeHttp,
    ConfiguredHttp,
    OverAcp,
}

pub enum SystemPromptRoute {
    Session,
    SessionOrFirstTurn,
}

pub struct Harness {
    pub name: &'static str,
    pub transport: Transport,
    pub launch_config: Option<codex::LaunchConfig>,
    pub authenticate: Option<&'static str>,
    pub session_options: Vec<(&'static str, &'static str)>,
    /// Suffix of the model's key in the price table, when the session runs a dearer variant of it.
    pub price_variant: Option<&'static str>,
    /// `_meta` of `session/new`.
    pub session_meta: Option<Map<String, Value>>,
    /// Whether the harness reads the Skills the runner unpacked.
    pub takes_skills: bool,
    pub tools: Tools,
    pub system_prompt: SystemPromptRoute,
    pub spend: Spend,
}

pub fn setup_home(profile: &Profile) -> Result<Option<&str>, String> {
    match profile.harness.as_str() {
        claude_code::NAME | claude_code::MATARA_NAME => {
            claude_code::Settings::read(&profile.harness_settings)?;
            Ok(profile.harness_settings["settings_json"]["env"]["HOME"].as_str())
        }
        codex::NAME => Ok(None),
        _ => Err("Station setup requires a local harness.".to_owned()),
    }
}

pub fn for_profile(
    profile: &Profile,
    config: &Config,
    skills: &Installed,
    work_item_id: &str,
    mcp_servers: &McpServers,
    assignment_env: &[(&str, &str)],
) -> Result<Harness, String> {
    let settings = &profile.harness_settings;
    let mut harness = match profile.harness.as_str() {
        claude_code::NAME | claude_code::MATARA_NAME => claude_code::harness(
            &config.claude_code,
            config.model_proxy.as_ref(),
            settings,
            &config.home,
            &skills.dir,
            assignment_env,
        ),
        codex::NAME => {
            let settings = codex::Settings::parse(settings, mcp_servers)?;
            codex::harness(
                &config.codex,
                config.model_proxy.as_ref(),
                &settings,
                &config.home.join("codex").join(work_item_id),
                &skills.dir,
                mcp_servers,
                assignment_env,
            )
        }
        remote_acp::NAME => {
            no_settings(remote_acp::NAME, settings)?;
            remote_acp::harness(&config.remote_acp)
        }
        other => Err(format!(
            "the profile names the harness {other}; this runner drives {}, {} and {}",
            claude_code::MATARA_NAME,
            codex::NAME,
            remote_acp::NAME
        )),
    }?;
    if let Transport::Spawn(process) = &mut harness.transport {
        *process = git_environment(in_workdir(process, &config.workdir)?, config)
            .envs(assignment_env.iter().copied());
    }
    Ok(harness)
}

pub fn session_missing(harness: &str, error: &Error, id: &str) -> bool {
    if error.code == ErrorCode::RESOURCE_NOT_FOUND {
        return error
            .data
            .as_ref()
            .and_then(|data| data["sessionId"].as_str())
            == Some(id);
    }
    harness == codex::NAME && codex::session_missing(error, id)
}

fn in_workdir(process: &AcpAgentConfig, workdir: &Path) -> Result<AcpAgentConfig, String> {
    let command = process.command();
    // Keep an explicitly relative executable relative to the runner's original cwd.
    let command =
        if command.is_relative() && command.parent().is_some_and(|p| !p.as_os_str().is_empty()) {
            std::env::current_dir()
                .map_err(|e| format!("cannot resolve the harness command: {e}"))?
                .join(command)
        } else {
            command.to_owned()
        };
    // The ACP SDK manages process teardown but has no cwd option.
    Ok(AcpAgentConfig::new("/bin/sh")
        .args(["-c", "cd -- \"$1\" && shift && exec \"$@\"", "matarunner"])
        .arg(workdir.to_string_lossy())
        .arg(command.to_string_lossy())
        .args(process.arguments())
        .envs(process.environment()))
}

fn git_environment(process: AcpAgentConfig, config: &Config) -> AcpAgentConfig {
    // Git parses this environment value as shell-quoted key/value pairs. The name
    // also survives Codex's default filtering of variables whose names contain KEY.
    let mut parameters = std::env::var("GIT_CONFIG_PARAMETERS").unwrap_or_default();
    let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    let prefix = format!("http.{}/", config.matara_url);
    for (key, value) in [
        (
            "extraHeader",
            format!("Authorization: Bearer {}", config.runner_token.expose()),
        ),
        ("followRedirects", "false".to_owned()),
    ] {
        if !parameters.is_empty() {
            parameters.push(' ');
        }
        parameters.push_str(&quote(&format!("{prefix}.{key}")));
        parameters.push('=');
        parameters.push_str(&quote(&value));
    }
    process.env("GIT_CONFIG_PARAMETERS", parameters)
}

/// The `harness_settings` of a harness that takes none.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoSettings {}

fn no_settings(harness: &str, v: &Value) -> Result<(), String> {
    if v.is_null() {
        return Ok(());
    }
    serde_json::from_value::<NoSettings>(v.clone())
        .map(|_| ())
        .map_err(|e| format!("the profile's harness_settings for {harness}: {e}"))
}

impl Transport {
    pub fn connect(self) -> Result<DynConnectTo<Client>, String> {
        match self {
            Transport::Spawn(c) => Ok(DynConnectTo::new(AcpAgent::new(c))),
            Transport::Dial { url, secret } => {
                let mut auth =
                    reqwest::header::HeaderValue::from_str(&format!("Bearer {}", secret.expose()))
                        .map_err(|_| {
                            "the remote ACP secret is not a valid header value".to_owned()
                        })?;
                auth.set_sensitive(true);
                let headers =
                    reqwest::header::HeaderMap::from_iter([(reqwest::header::AUTHORIZATION, auth)]);
                let client = HttpClient::builder(&url)
                    .configure_http(|h| h.default_headers(headers))
                    .build()
                    .map_err(|e| format!("cannot dial the remote ACP agent at {url}: {e}"))?;
                Ok(DynConnectTo::new(client))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_harness_without_settings_takes_only_an_empty_object() {
        assert!(no_settings("codex", &Value::Null).is_ok());
        assert!(no_settings("codex", &serde_json::json!({})).is_ok());
        let e = no_settings("codex", &serde_json::json!({"subagents": false})).unwrap_err();
        assert!(e.contains("unknown field `subagents`"), "{e}");
    }
}
