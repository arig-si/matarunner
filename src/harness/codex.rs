use std::{fs, io::Write, path::Path};

use agent_client_protocol::{AcpAgentConfig, Error, ErrorCode};
use serde::Deserialize;

use super::{Harness, SystemPromptRoute, Tools, Transport};
use crate::{
    config::{Codex, ModelProxy, RUNNER_TOKEN},
    spend::Spend,
};

pub const NAME: &str = "codex";
const PROVIDER: &str = "matara";
const KEY_VAR: &str = "MODEL_PROXY_KEY";
/// codex-acp's mode with approval policy `never` and no sandbox. The container is the sandbox and
/// nobody approves: its default, `agent`, runs Codex's own `bwrap` sandbox and asks a reviewer model
/// before commands.
const FULL_ACCESS: &str = "agent-full-access";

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
}

impl Settings {
    pub fn parse(v: &serde_json::Value) -> Result<Settings, String> {
        if v.is_null() {
            return Ok(Settings::default());
        }
        serde_json::from_value(v.clone())
            .map_err(|e| format!("the profile's harness_settings for {NAME}: {e}"))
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
    write_home(home, &proxy.url, skills, mcp_url)
        .map_err(|e| format!("cannot write Codex's config in {}: {e}", home.display()))?;
    Ok(Harness {
        name: NAME,
        transport: Transport::Spawn(
            AcpAgentConfig::new(&c.command)
                .env("CODEX_HOME", home.display().to_string())
                .env(KEY_VAR, proxy.key.expose())
                .env("NO_BROWSER", "1")
                .env("INITIAL_AGENT_MODE", FULL_ACCESS),
        ),
        authenticate: None,
        session_options: [("mode", FULL_ACCESS)]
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

fn write_home(home: &Path, proxy_url: &str, skills: &Path, mcp_url: &str) -> std::io::Result<()> {
    fs::create_dir_all(home)?;
    // Codex reads the Skills of `$CODEX_HOME/skills` natively.
    let link = home.join("skills");
    if link.symlink_metadata().is_ok() {
        fs::remove_file(&link).or_else(|_| fs::remove_dir_all(&link))?;
    }
    std::os::unix::fs::symlink(skills, &link)?;
    let mut f = fs::File::create(home.join("config.toml"))?;
    f.write_all(config_toml(proxy_url, mcp_url).as_bytes())
}

fn config_toml(proxy_url: &str, mcp_url: &str) -> String {
    let quote = |s: &str| serde_json::Value::from(s).to_string();
    format!(
        "model_provider = {p}\napproval_policy = \"never\"\nsandbox_mode = \"danger-full-access\"\n\n[model_providers.{PROVIDER}]\nname = {p}\nbase_url = {u}\nenv_key = {k}\nwire_api = \"responses\"\n\n[mcp_servers.matara]\nurl = {mcp}\nbearer_token_env_var = \"{RUNNER_TOKEN}\"\n",
        mcp = quote(mcp_url),
        p = quote(PROVIDER),
        u = quote(&format!("{proxy_url}/v1")),
        k = quote(KEY_VAR),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn points_codex_at_the_model_proxy_without_its_key() {
        let toml = config_toml(
            "http://proxy.example:8317",
            "http://matara.example/work_items/w/mcp",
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
        let fast = build(&Settings { fast: true });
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
        );
        assert!(toml.contains("approval_policy = \"never\"\n"), "{toml}");
        assert!(
            toml.contains("sandbox_mode = \"danger-full-access\"\n"),
            "{toml}"
        );
        assert!(!toml.contains("auto_review"), "{toml}");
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
        )
        .unwrap();
        write_home(
            &home,
            "http://proxy.example:8317",
            &skills,
            "http://matara.example/work_items/w/mcp",
        )
        .unwrap();
        assert!(home.join("skills/one/SKILL.md").exists());
        assert!(home.join("config.toml").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
