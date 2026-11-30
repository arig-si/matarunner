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

const VERSION: &str = "2025-11-25";
const SESSION: &str = "mcp-session-id";

#[derive(Clone)]
pub struct Relay {
    http: reqwest::Client,
    url: Arc<str>,
    next_id: Arc<AtomicU64>,
    session: Arc<tokio::sync::Mutex<Option<reqwest::header::HeaderValue>>>,
}

impl Relay {
    pub fn new(http: reqwest::Client, url: String) -> Self {
        Relay {
            http,
            url: url.into(),
            next_id: Arc::new(AtomicU64::new(1)),
            session: Arc::default(),
        }
    }

    fn post(&self, body: Value) -> reqwest::RequestBuilder {
        self.http
            .post(&*self.url)
            .timeout(Duration::from_secs(300))
            .header("accept", "application/json, text/event-stream")
            .json(&body)
    }

    async fn session_id(&self) -> Result<reqwest::header::HeaderValue, Error> {
        let mut session = self.session.lock().await;
        if let Some(id) = session.as_ref() {
            return Ok(id.clone());
        }
        let r = self
            .post(json!({
                "jsonrpc": "2.0", "id": 0, "method": "initialize",
                "params": {
                    "protocolVersion": VERSION, "capabilities": {},
                    "clientInfo": {"name": "matarunner", "version": env!("CARGO_PKG_VERSION")}
                }
            }))
            .send()
            .await
            .map_err(transport_error)?;
        let id = r.headers().get(SESSION).cloned();
        let reply = read_reply(r, 0).await?;
        if reply["result"]["protocolVersion"] != VERSION {
            return Err(failure(
                "the work item tools did not negotiate the requested MCP version".into(),
            ));
        }
        let id =
            id.ok_or_else(|| failure("the work item tools did not supply a session ID".into()))?;
        let r = self
            .post(json!({"jsonrpc":"2.0", "method":"notifications/initialized"}))
            .header(SESSION, &id)
            .header("mcp-protocol-version", VERSION)
            .send()
            .await
            .map_err(transport_error)?;
        if !r.status().is_success() {
            return Err(failure(format!(
                "the work item tools refused initialization: {}",
                r.status()
            )));
        }
        *session = Some(id.clone());
        Ok(id)
    }

    async fn call(
        &self,
        method: String,
        params: Option<Map<String, Value>>,
    ) -> Result<McpOutcome, Error> {
        let session_id = self.session_id().await?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut body = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(mut params) = params {
            // The downstream ACP connection uses per-request MCP negotiation.
            // The upstream session already negotiated its own version and capabilities.
            if let Some(meta) = params.get_mut("_meta").and_then(Value::as_object_mut) {
                meta.remove("io.modelcontextprotocol/protocolVersion");
                meta.remove("io.modelcontextprotocol/clientCapabilities");
            }
            body["params"] = Value::Object(params);
        }
        let r = self
            .post(body)
            .header(SESSION, &session_id)
            .header("mcp-protocol-version", VERSION)
            .send()
            .await
            .map_err(transport_error)?;
        if r.status() == reqwest::StatusCode::NOT_FOUND {
            let mut session = self.session.lock().await;
            if session.as_ref() == Some(&session_id) {
                *session = None;
            }
        }
        outcome(read_reply(r, id).await?)
    }
}

fn transport_error(e: reqwest::Error) -> Error {
    failure(format!("cannot reach the work item tools: {e}"))
}

async fn read_reply(r: reqwest::Response, id: u64) -> Result<Value, Error> {
    let status = r.status();
    if !status.is_success() {
        return Err(failure(format!("the work item tools answered {status}")));
    }
    let is_stream = r
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    if is_stream {
        read_stream(r, id).await
    } else {
        r.json()
            .await
            .map_err(|_| failure("the work item tools sent an invalid JSON-RPC reply".into()))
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

async fn read_stream(r: reqwest::Response, id: u64) -> Result<Value, Error> {
    use eventsource_stream::Eventsource;
    let mut events = r.bytes_stream().eventsource();
    while let Some(event) = events.next().await {
        let event = event.map_err(|e| failure(e.to_string()))?;
        if let Ok(v) = serde_json::from_str::<Value>(&event.data)
            && v.get("id").and_then(Value::as_u64) == Some(id)
        {
            return Ok(v);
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
