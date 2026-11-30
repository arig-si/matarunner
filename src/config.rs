use std::{collections::BTreeMap, fmt, net::SocketAddr, path::PathBuf, time::Duration};

use serde::Deserialize;

#[derive(Clone, PartialEq, Eq)]
pub struct Secret(pub(crate) String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    #[serde(default)]
    pub cached_input: Option<f64>,
    #[serde(default)]
    pub cache_write: Option<f64>,
    pub output: f64,
}

pub type Prices = BTreeMap<String, Price>;

/// The prices of the OpenAI models in use, in force when `MATARUNNER_CODEX_PRICES` is not set (which
/// replaces them whole). Prices are public, so every deployment gets the same table with the image.
/// `<model>:fast` prices the fast variant of a model: twice its credits, as OpenAI lists it.
const DEFAULT_CODEX_PRICES: &str = include_str!("codex-prices.json");

#[derive(Debug, Clone)]
pub struct ModelProxy {
    pub url: String,
    pub key: Secret,
}

#[derive(Debug, Clone)]
pub struct ClaudeCode {
    pub command: String,
}

#[derive(Debug, Clone)]
pub struct Codex {
    pub command: String,
    pub prices: Prices,
}

#[derive(Debug, Clone)]
pub struct RemoteAcp {
    pub url: Option<String>,
    pub secret: Option<Secret>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub engine_url: String,
    pub runner_token: Secret,
    pub run: Option<i64>,
    pub station_id: String,
    pub work_item_id: Option<String>,
    pub listen: Option<SocketAddr>,
    /// Agent Substrate's assignment file, read on a readiness probe.
    pub work_item_from: Option<PathBuf>,
    pub home: PathBuf,
    pub workdir: PathBuf,
    pub log_format: String,
    pub poll: Duration,
    /// How often the runner sends its direct heartbeat.
    pub heartbeat: Duration,
    /// How a turn the harness failed is retried.
    pub retry: crate::retry::Policy,
    pub model_proxy: Option<ModelProxy>,
    pub claude_code: ClaudeCode,
    pub codex: Codex,
    pub remote_acp: RemoteAcp,
}

pub const RUNNER_TOKEN: &str = "MATARUNNER_RUNNER_TOKEN";

const RUNNER_TOKEN_FILE: &str = "MATARUNNER_RUNNER_TOKEN_FILE";

pub const CREDENTIALS: [&str; 10] = [
    RUNNER_TOKEN,
    RUNNER_TOKEN_FILE,
    "MATARUNNER_MODEL_PROXY_KEY",
    "MATARUNNER_REMOTE_ACP_SECRET",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "MODEL_PROXY_KEY",
];

pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Config, Vec<String>> {
    let var = |name: &str| var(name).filter(|v| !v.trim().is_empty());
    let mut errors = Vec::new();
    let mut required = |name: &str, what: &str| {
        var(name).unwrap_or_else(|| {
            errors.push(format!("{name} is required: {what}"));
            String::new()
        })
    };
    let engine_url = required("MATARUNNER_ENGINE_URL", "the HTTP(S) origin of the engine");
    let station_id = required("MATARUNNER_STATION_ID", "the Station this runner works for");
    let token_file = required(RUNNER_TOKEN_FILE, "a file containing the Work Item bearer");
    let mut runner_token = Secret(String::new());
    if !token_file.is_empty() {
        match std::fs::read_to_string(token_file) {
            Ok(token) if !token.trim().is_empty() => runner_token = Secret(token.trim().to_owned()),
            _ => errors.push(format!(
                "{RUNNER_TOKEN_FILE} must name a readable, nonempty token file"
            )),
        }
    }
    let work_item_id = var("MATARUNNER_WORK_ITEM_ID");
    let raw_run = var("MATARUNNER_RUN");
    let run = raw_run
        .as_deref()
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|run| *run >= 0);
    if run.is_none()
        && (raw_run.is_some() || work_item_id.is_some() || var("MATARUNNER_LISTEN").is_none())
    {
        errors.push("MATARUNNER_RUN must be the nonnegative run assigned at launch".into());
    }
    let listen = var("MATARUNNER_LISTEN").and_then(|v| {
        v.parse::<SocketAddr>()
            .map_err(|_| {
                errors.push("MATARUNNER_LISTEN must be a socket address like 0.0.0.0:8080".into())
            })
            .ok()
    });
    let work_item_from = var("MATARUNNER_WORK_ITEM_FROM").map(PathBuf::from);
    if work_item_from.is_some() && listen.is_none() {
        errors.push(
            "MATARUNNER_WORK_ITEM_FROM needs MATARUNNER_LISTEN, where Substrate probes /readyz"
                .into(),
        );
    }
    if work_item_id.is_none() && listen.is_none() {
        errors.push(
            "MATARUNNER_WORK_ITEM_ID or MATARUNNER_LISTEN is required: the Work Item, or where to be given it".into(),
        );
    }
    let home = match var("MATARUNNER_HOME") {
        Some(d) => PathBuf::from(d),
        None => match var("HOME") {
            Some(h) => PathBuf::from(h).join(".matarunner"),
            None => std::env::temp_dir().join("matarunner"),
        },
    };
    if !home.is_absolute() {
        errors.push("MATARUNNER_HOME must be an absolute path".into());
    }
    let engine_url = match reqwest::Url::parse(&engine_url) {
        Ok(url)
            if matches!(url.scheme(), "http" | "https")
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none() =>
        {
            url.origin().ascii_serialization()
        }
        _ => {
            if !engine_url.is_empty() {
                errors.push("MATARUNNER_ENGINE_URL must be an HTTP(S) origin".into());
            }
            engine_url
        }
    };
    let workdir = match var("MATARUNNER_WORKDIR") {
        Some(d) => PathBuf::from(d),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
    };
    if !workdir.is_absolute() {
        errors.push("MATARUNNER_WORKDIR must be an absolute path".into());
    }
    let log_format = var("MATARUNNER_LOG_FORMAT").unwrap_or_else(|| "text".into());
    if !matches!(log_format.as_str(), "text" | "json") {
        errors.push("MATARUNNER_LOG_FORMAT must be text or json".into());
    }
    let poll = match var("MATARUNNER_POLL_SECONDS") {
        Some(v) => match v.trim().parse::<u64>() {
            Ok(n) if n > 0 => Duration::from_secs(n),
            _ => {
                errors.push(
                    "MATARUNNER_POLL_SECONDS must be a whole number of seconds above 0".into(),
                );
                Duration::ZERO
            }
        },
        None => Duration::from_secs(60),
    };
    let heartbeat = match var("MATARUNNER_HEARTBEAT_SECONDS") {
        Some(v) => match v.trim().parse::<u64>() {
            Ok(n) if n > 0 => Duration::from_secs(n),
            _ => {
                errors.push(
                    "MATARUNNER_HEARTBEAT_SECONDS must be a whole number of seconds, at least 1"
                        .into(),
                );
                Duration::ZERO
            }
        },
        None => Duration::from_secs(5),
    };
    let mut whole = |name: &str, default: u64| match var(name) {
        Some(v) => v.trim().parse::<u64>().unwrap_or_else(|_| {
            errors.push(format!("{name} must be a whole number"));
            default
        }),
        None => default,
    };
    let d = crate::retry::Policy::default();
    let retry = crate::retry::Policy {
        turn_retries: whole("MATARUNNER_TURN_RETRIES", d.turn_retries.into())
            .try_into()
            .unwrap_or(u32::MAX),
        first_backoff: Duration::from_secs(whole(
            "MATARUNNER_RETRY_SECONDS",
            d.first_backoff.as_secs(),
        )),
        limit_retries: whole("MATARUNNER_LIMIT_RETRIES", d.limit_retries.into())
            .try_into()
            .unwrap_or(u32::MAX),
        limit_wait: Duration::from_secs(whole(
            "MATARUNNER_LIMIT_WAIT_SECONDS",
            d.limit_wait.as_secs(),
        )),
    };
    let prices = match var("MATARUNNER_CODEX_PRICES") {
        Some(t) => serde_json::from_str::<Prices>(&t).unwrap_or_else(|e| {
            errors.push(format!(
                "MATARUNNER_CODEX_PRICES must be a JSON object of model to {{input, cached_input, cache_write, output}} in USD per million tokens: {e}"
            ));
            Prices::new()
        }),
        None => serde_json::from_str(DEFAULT_CODEX_PRICES).expect("src/codex-prices.json is valid"),
    };
    let remote_url = var("MATARUNNER_REMOTE_ACP_URL");
    if let Some(u) = &remote_url
        && !["http://", "https://", "ws://", "wss://"]
            .iter()
            .any(|s| u.starts_with(s))
    {
        errors.push("MATARUNNER_REMOTE_ACP_URL must be an http, https, ws or wss URL".into());
    }
    let model_proxy = match (
        var("MATARUNNER_MODEL_PROXY_URL"),
        var("MATARUNNER_MODEL_PROXY_KEY"),
    ) {
        (Some(url), Some(key)) => {
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                errors.push("MATARUNNER_MODEL_PROXY_URL must be an http or https URL".into());
            }
            Some(ModelProxy {
                url: url.trim_end_matches('/').to_owned(),
                key: Secret(key),
            })
        }
        (None, None) => None,
        _ => {
            errors.push(
                "MATARUNNER_MODEL_PROXY_URL and MATARUNNER_MODEL_PROXY_KEY go together".into(),
            );
            None
        }
    };
    let config = Config {
        engine_url,
        runner_token,
        run,
        station_id,
        work_item_id,
        listen,
        work_item_from,
        home,
        workdir,
        log_format,
        poll,
        heartbeat,
        retry,
        model_proxy,
        claude_code: ClaudeCode {
            command: var("MATARUNNER_CLAUDE_CODE_COMMAND")
                .unwrap_or_else(|| "claude-agent-acp".into()),
        },
        codex: Codex {
            command: var("MATARUNNER_CODEX_COMMAND").unwrap_or_else(|| "codex-acp".into()),
            prices,
        },
        remote_acp: RemoteAcp {
            url: remote_url,
            secret: var("MATARUNNER_REMOTE_ACP_SECRET").map(Secret),
        },
    };
    if errors.is_empty() {
        Ok(config)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        static TOKEN_FILE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        let token_file = TOKEN_FILE.get_or_init(|| {
            let path =
                std::env::temp_dir().join(format!("matarunner-config-{}", std::process::id()));
            std::fs::write(&path, "test-token\n").unwrap();
            path
        });
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| {
            map.get(k).cloned().or_else(|| match k {
                RUNNER_TOKEN_FILE => Some(token_file.to_str().unwrap().into()),
                "MATARUNNER_RUN" => Some("0".into()),
                _ => None,
            })
        }
    }

    #[test]
    fn requires_engine_the_station_and_a_way_to_its_work_item() {
        let errors = from_vars(|_| None).unwrap_err();
        for name in [
            "MATARUNNER_ENGINE_URL",
            RUNNER_TOKEN_FILE,
            "MATARUNNER_RUN",
            "MATARUNNER_STATION_ID",
            "MATARUNNER_WORK_ITEM_ID or MATARUNNER_LISTEN",
        ] {
            assert!(
                errors.iter().any(|e| e.starts_with(name)),
                "{name}: {errors:?}"
            );
        }
        let c = from_vars(vars(&[
            ("MATARUNNER_ENGINE_URL", "http://engine.example"),
            ("MATARUNNER_STATION_ID", "s1"),
            ("MATARUNNER_LISTEN", "127.0.0.1:8080"),
            ("HOME", "/home/node"),
        ]))
        .unwrap();
        assert_eq!(c.work_item_id, None);
        assert_eq!(c.listen, Some("127.0.0.1:8080".parse().unwrap()));
        assert_eq!(c.home, PathBuf::from("/home/node/.matarunner"));
        let errors = from_vars(vars(&[
            ("MATARUNNER_ENGINE_URL", "http://engine.example"),
            ("MATARUNNER_STATION_ID", "s1"),
            ("MATARUNNER_LISTEN", "8080"),
        ]))
        .unwrap_err();
        assert!(errors[0].starts_with("MATARUNNER_LISTEN"), "{errors:?}");
    }

    #[test]
    fn reads_credentials_and_prices_without_showing_secrets() {
        let c = from_vars(vars(&[
            ("MATARUNNER_ENGINE_URL", "http://engine.example/"),
            ("MATARUNNER_WORK_ITEM_ID", "w1"),
            ("MATARUNNER_STATION_ID", "s1"),
            ("MATARUNNER_WORKDIR", "/work"),
            ("MATARUNNER_MODEL_PROXY_URL", "http://proxy.example:8317/"),
            ("MATARUNNER_MODEL_PROXY_KEY", "cpk-key"),
            ("MATARUNNER_REMOTE_ACP_SECRET", "s3cret"),
            (
                "MATARUNNER_CODEX_PRICES",
                r#"{"m": {"input": 1.25, "cached_input": 0.125, "output": 10}}"#,
            ),
        ]))
        .unwrap();
        assert_eq!(c.engine_url, "http://engine.example");
        assert_eq!(c.runner_token.expose(), "test-token");
        assert_eq!(c.codex.prices["m"].cached_input, Some(0.125));
        let proxy = c.model_proxy.as_ref().unwrap();
        assert_eq!(proxy.url, "http://proxy.example:8317");
        assert_eq!(proxy.key.expose(), "cpk-key");
        let shown = format!("{c:?}");
        assert!(
            !shown.contains("cpk-key") && !shown.contains("s3cret"),
            "{shown}"
        );
    }

    #[test]
    fn wants_both_halves_of_the_model_proxy() {
        let errors = from_vars(vars(&[
            ("MATARUNNER_ENGINE_URL", "http://engine.example"),
            ("MATARUNNER_WORK_ITEM_ID", "w1"),
            ("MATARUNNER_STATION_ID", "s1"),
            ("MATARUNNER_MODEL_PROXY_URL", "http://proxy.example"),
        ]))
        .unwrap_err();
        assert!(errors[0].contains("go together"), "{errors:?}");
    }

    #[test]
    fn polls_every_minute_unless_told_otherwise() {
        let base = [
            ("MATARUNNER_ENGINE_URL", "http://engine.example"),
            ("MATARUNNER_WORK_ITEM_ID", "w1"),
            ("MATARUNNER_STATION_ID", "s1"),
        ];
        assert_eq!(
            from_vars(vars(&base)).unwrap().poll,
            Duration::from_secs(60)
        );
        let with = |v: &'static str| {
            let mut pairs = base.to_vec();
            pairs.push(("MATARUNNER_POLL_SECONDS", v));
            from_vars(vars(&pairs))
        };
        assert_eq!(with("5").unwrap().poll, Duration::from_secs(5));
        for bad in ["0", "-1", "1.5", "soon"] {
            let errors = with(bad).unwrap_err();
            assert!(
                errors[0].starts_with("MATARUNNER_POLL_SECONDS"),
                "{bad}: {errors:?}"
            );
        }
    }

    #[test]
    fn beats_every_five_seconds_unless_told_otherwise() {
        let base = [
            ("MATARUNNER_ENGINE_URL", "http://engine.example"),
            ("MATARUNNER_WORK_ITEM_ID", "w1"),
            ("MATARUNNER_STATION_ID", "s1"),
        ];
        assert_eq!(
            from_vars(vars(&base)).unwrap().heartbeat,
            Duration::from_secs(5)
        );
        let with = |v: &'static str| {
            let mut pairs = base.to_vec();
            pairs.push(("MATARUNNER_HEARTBEAT_SECONDS", v));
            from_vars(vars(&pairs))
        };
        assert_eq!(with("1").unwrap().heartbeat, Duration::from_secs(1));
        for bad in ["0", "-1", "1.5", "often"] {
            let errors = with(bad).unwrap_err();
            assert!(
                errors[0].starts_with("MATARUNNER_HEARTBEAT_SECONDS"),
                "{bad}: {errors:?}"
            );
        }
    }

    #[test]
    fn retries_failed_turns_by_default_and_as_told() {
        let base = [
            ("MATARUNNER_ENGINE_URL", "http://engine.example"),
            ("MATARUNNER_WORK_ITEM_ID", "w1"),
            ("MATARUNNER_STATION_ID", "s1"),
        ];
        let r = from_vars(vars(&base)).unwrap().retry;
        assert_eq!(r, crate::retry::Policy::default());
        assert_eq!(
            (
                r.turn_retries,
                r.first_backoff,
                r.limit_retries,
                r.limit_wait
            ),
            (2, Duration::from_secs(15), 10, Duration::from_secs(21_600))
        );
        let mut pairs = base.to_vec();
        pairs.extend([
            ("MATARUNNER_TURN_RETRIES", "0"),
            ("MATARUNNER_RETRY_SECONDS", "0"),
            ("MATARUNNER_LIMIT_RETRIES", "3"),
            ("MATARUNNER_LIMIT_WAIT_SECONDS", "60"),
        ]);
        let r = from_vars(vars(&pairs)).unwrap().retry;
        assert_eq!(
            (
                r.turn_retries,
                r.first_backoff,
                r.limit_retries,
                r.limit_wait
            ),
            (0, Duration::ZERO, 3, Duration::from_secs(60))
        );
        let mut pairs = base.to_vec();
        pairs.push(("MATARUNNER_TURN_RETRIES", "a few"));
        let errors = from_vars(vars(&pairs)).unwrap_err();
        assert!(
            errors[0].starts_with("MATARUNNER_TURN_RETRIES"),
            "{errors:?}"
        );
    }

    #[test]
    fn prices_the_codex_models_without_any_setting() {
        let c = from_vars(vars(&[
            ("MATARUNNER_ENGINE_URL", "http://engine.example"),
            ("MATARUNNER_WORK_ITEM_ID", "w1"),
            ("MATARUNNER_STATION_ID", "s1"),
        ]))
        .unwrap();
        assert!(c.codex.prices["gpt-5.5"].output > 0.0);
        assert!(c.codex.prices.contains_key("gpt-5.4-mini"));
        let (sol, fast) = (
            &c.codex.prices["gpt-6.2-sol"],
            &c.codex.prices["gpt-6.2-sol:fast"],
        );
        assert_eq!(fast.input, sol.input * 2.0);
        assert_eq!(fast.output, sol.output * 2.0);
    }

    #[test]
    fn refuses_a_bad_price_table() {
        let errors = from_vars(vars(&[
            ("MATARUNNER_ENGINE_URL", "http://engine.example"),
            ("MATARUNNER_WORK_ITEM_ID", "w1"),
            ("MATARUNNER_STATION_ID", "s1"),
            ("MATARUNNER_CODEX_PRICES", r#"{"m": {"input": 1}}"#),
        ]))
        .unwrap_err();
        assert!(
            errors[0].starts_with("MATARUNNER_CODEX_PRICES"),
            "{errors:?}"
        );
    }
}
