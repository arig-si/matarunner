use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use agent_client_protocol::{
    BoxFuture, Error, Role,
    mcp_server::{McpOutcome, McpRequest, McpRequestContext, McpService},
    v1::schema::McpError,
};
use futures::StreamExt;
use serde_json::{Map, Value, json};

const PROTOCOL_VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";

#[derive(Clone)]
pub struct Relay {
    http: reqwest::Client,
    url: Arc<str>,
    next_id: Arc<AtomicU64>,
}

impl Relay {
    pub fn new(http: reqwest::Client, url: String) -> Self {
        Relay {
            http,
            url: url.into(),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub async fn call(
        &self,
        method: String,
        params: Option<Map<String, Value>>,
    ) -> Result<McpOutcome, Error> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let version = params
            .as_ref()
            .and_then(|p| p.get("_meta"))
            .and_then(|m| m.get(PROTOCOL_VERSION_KEY))
            .and_then(Value::as_str)
            .unwrap_or("2026-07-28")
            .to_owned();
        let mut body = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(p) = &params {
            body["params"] = Value::Object(p.clone());
        }
        let mut req = self
            .http
            .post(&*self.url)
            .timeout(Duration::from_secs(300))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", version)
            .header("mcp-method", &method);
        if let Some(name) = header_name(&method, params.as_ref()) {
            req = req.header("mcp-name", name);
        }
        let r = req
            .json(&body)
            .send()
            .await
            .map_err(|e| failure(format!("cannot reach the work item tools: {e}")))?;
        let status = r.status();
        let is_stream = r
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));
        let reply = if is_stream {
            read_stream(r, id).await?
        } else {
            let text = r.text().await.map_err(|e| failure(e.to_string()))?;
            serde_json::from_str::<Value>(&text).map_err(|_| {
                failure(format!(
                    "the work item tools answered {status} without a JSON-RPC reply"
                ))
            })?
        };
        outcome(reply)
    }
}

impl<R: Role> McpService<R> for Relay {
    fn execute(
        &self,
        request: McpRequest,
        _context: McpRequestContext<R>,
    ) -> BoxFuture<'static, Result<McpOutcome, Error>> {
        let this = self.clone();
        Box::pin(async move {
            let method = request.method.clone();
            let result = this.call(request.method, request.params).await;
            match &result {
                Ok(McpOutcome::Error(e)) => {
                    tracing::info!(%method, code = e.code, message = %e.message, "work item tools answered with an error")
                }
                Ok(McpOutcome::Result(_)) => {
                    tracing::debug!(%method, "relayed to the work item tools")
                }
                Err(e) => {
                    tracing::warn!(%method, error = %e, "could not relay to the work item tools")
                }
            }
            result
        })
    }
}

fn failure(message: String) -> Error {
    Error::internal_error().data(json!(message))
}

fn header_name(method: &str, params: Option<&Map<String, Value>>) -> Option<String> {
    let key = match method {
        "tools/call" | "prompts/get" => "name",
        "resources/read" | "resources/subscribe" | "resources/unsubscribe" => "uri",
        _ => return None,
    };
    params?
        .get(key)?
        .as_str()
        .filter(|v| v.bytes().all(|b| (0x20..0x7f).contains(&b)))
        .map(str::to_owned)
}

async fn read_stream(r: reqwest::Response, id: u64) -> Result<Value, Error> {
    let mut body = r.bytes_stream();
    let mut buf = String::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| failure(e.to_string()))?;
        buf.push_str(&String::from_utf8_lossy(&chunk).replace('\r', ""));
        while let Some(i) = buf.find("\n\n") {
            let event: String = buf.drain(..i + 2).collect();
            let data: String = event
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(str::trim_start)
                .collect::<Vec<_>>()
                .join("\n");
            if data.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(&data)
                && v.get("id").and_then(Value::as_u64) == Some(id)
            {
                return Ok(v);
            }
        }
    }
    Err(failure(
        "the work item tools closed the stream without a reply".into(),
    ))
}

fn outcome(reply: Value) -> Result<McpOutcome, Error> {
    if let Some(result) = reply.get("result") {
        return Ok(McpOutcome::Result(result.clone()));
    }
    let Some(e) = reply.get("error") else {
        return Err(failure(
            "the work item tools sent a reply with neither result nor error".into(),
        ));
    };
    let code = e
        .get("code")
        .and_then(Value::as_i64)
        .and_then(|c| i32::try_from(c).ok())
        .unwrap_or(-32603);
    let message = e
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("error")
        .to_owned();
    let mut err = McpError::new(code, message);
    if let Some(d) = e.get("data") {
        err = err.data(d.clone());
    }
    Ok(McpOutcome::Error(err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_called_tool_in_its_header() {
        let p = json!({"name": "inbox", "arguments": {}});
        assert_eq!(
            header_name("tools/call", p.as_object()).as_deref(),
            Some("inbox")
        );
        assert_eq!(header_name("tools/list", p.as_object()), None);
    }

    #[test]
    fn keeps_inner_errors_apart_from_results() {
        assert!(matches!(
            outcome(json!({"id": 1, "result": {"content": []}})).unwrap(),
            McpOutcome::Result(_)
        ));
        let McpOutcome::Error(e) =
            outcome(json!({"id": 1, "error": {"code": -32601, "message": "no"}})).unwrap()
        else {
            panic!()
        };
        assert_eq!((e.code, e.message.as_str()), (-32601, "no"));
        assert!(outcome(json!({"id": 1})).is_err());
    }
}
