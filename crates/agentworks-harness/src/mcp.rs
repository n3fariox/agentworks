//! MCP servers a client gives a session (ACP `mcpServers`): stdio and
//! streamable HTTP. Their tools are offered to the model as
//! `mcp__<server>__<tool>`.
use crate::{provider::ToolSpec, tools::Output};
use rmcp::{
    RoleClient, ServiceExt,
    model::{CallToolRequestParams, Tool},
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::Value;
use std::{collections::HashMap, path::Path, time::Duration};

type Client = RunningService<RoleClient, ()>;
const CONNECT_WAIT: Duration = Duration::from_secs(30);
const CALL_WAIT: Duration = Duration::from_secs(300);
/// The longest tool name OpenAI accepts.
const MAX_NAME: usize = 64;
const MAX_RESULT: usize = 100_000;

struct Server {
    name: String,
    client: Client,
}

/// The connected servers of one session, and the tools they offer.
#[derive(Default)]
pub struct McpServers {
    servers: Vec<Server>,
    /// Model-facing name → (server, the server's own tool name).
    tools: HashMap<String, (usize, String)>,
    specs: Vec<ToolSpec>,
}

impl McpServers {
    /// Connect every server of `configs` (ACP `mcpServers`). A server that
    /// fails is left out; the returned messages say which and why.
    pub async fn connect(configs: &Value, cwd: &Path) -> (Self, Vec<String>) {
        let configs = configs.as_array().cloned().unwrap_or_default();
        let attempts = configs.iter().map(|config| async move {
            let name = config["name"].as_str().unwrap_or("unnamed").to_owned();
            let connected = tokio::time::timeout(CONNECT_WAIT, connect(config, cwd)).await;
            let result = match connected {
                Ok(Ok(client)) => {
                    match tokio::time::timeout(CONNECT_WAIT, client.list_all_tools()).await {
                        Ok(Ok(tools)) => Ok((client, tools)),
                        _ => Err("it did not list its tools".to_owned()),
                    }
                }
                Ok(Err(error)) => Err(error),
                Err(_) => Err(format!(
                    "it did not start within {}s",
                    CONNECT_WAIT.as_secs()
                )),
            };
            (name, result)
        });
        let mut servers = Self::default();
        let mut problems = Vec::new();
        for (name, result) in futures::future::join_all(attempts).await {
            match result {
                Ok((client, tools)) => servers.add(name, client, tools),
                Err(why) => problems.push(format!("MCP server {name} is unavailable: {why}.")),
            }
        }
        (servers, problems)
    }

    fn add(&mut self, name: String, client: Client, tools: Vec<Tool>) {
        let index = self.servers.len();
        for tool in tools {
            let exposed = exposed_name(&name, &tool.name, |n| self.tools.contains_key(n));
            let description = tool
                .description
                .as_deref()
                .or(tool.title.as_deref())
                .unwrap_or_default();
            self.specs.push(ToolSpec {
                name: exposed.clone(),
                description: format!("[MCP server {name}] {description}"),
                parameters: Value::Object((*tool.input_schema).clone()),
            });
            self.tools.insert(exposed, (index, tool.name.into_owned()));
        }
        self.servers.push(Server { name, client });
    }

    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    pub fn offers(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub async fn call(&self, name: &str, arguments: &Value) -> Output {
        let Some((index, tool)) = self.tools.get(name) else {
            return error(format!("unknown tool `{name}`"));
        };
        let server = &self.servers[*index];
        let mut params = CallToolRequestParams::new(tool.clone());
        match arguments {
            Value::Object(map) => params = params.with_arguments(map.clone()),
            Value::Null => {}
            _ => return error("MCP tool arguments must be an object"),
        }
        match tokio::time::timeout(CALL_WAIT, server.client.call_tool(params)).await {
            Err(_) => error(format!(
                "MCP server {} did not answer within {}s; the call's outcome is unknown",
                server.name,
                CALL_WAIT.as_secs()
            )),
            // The SDK's errors can quote URLs and headers; do not pass them on.
            Ok(Err(_)) => error(format!(
                "the call to MCP server {} failed; its outcome is unknown",
                server.name
            )),
            Ok(Ok(result)) => match serde_json::to_value(result) {
                Ok(value) => result_output(&value),
                Err(_) => error("the MCP result could not be read"),
            },
        }
    }
}

fn error(text: impl Into<String>) -> Output {
    Output {
        text: text.into(),
        is_error: true,
    }
}

/// `mcp__<server>__<tool>`, in the characters model APIs accept, at most
/// 64 long, and distinct from names already `taken`.
fn exposed_name(server: &str, tool: &str, taken: impl Fn(&str) -> bool) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let base: String = format!("mcp__{}__{}", clean(server), clean(tool))
        .chars()
        .take(MAX_NAME)
        .collect();
    if !taken(&base) {
        return base;
    }
    (2..)
        .map(|n| {
            let suffix = format!("_{n}");
            let head: String = base.chars().take(MAX_NAME - suffix.len()).collect();
            head + &suffix
        })
        .find(|name| !taken(name))
        .expect("some suffix is free")
}

/// A `CallToolResult` as text for the model.
fn result_output(value: &Value) -> Output {
    let mut parts = Vec::new();
    for block in value["content"].as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => parts.push(block["text"].as_str().unwrap_or_default().to_owned()),
            Some("resource") if block["resource"]["text"].is_string() => {
                parts.push(
                    block["resource"]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
            Some(kind) => parts.push(format!("[{kind} content omitted]")),
            None => {}
        }
    }
    if parts.is_empty()
        && let Some(structured) = value.get("structuredContent").filter(|v| !v.is_null())
    {
        parts.push(structured.to_string());
    }
    Output {
        text: crate::tools::truncate_middle(&parts.join("\n"), MAX_RESULT),
        is_error: value["isError"] == true,
    }
}

fn pairs(list: &Value) -> Vec<(String, String)> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|pair| {
            Some((
                pair["name"].as_str()?.to_owned(),
                pair["value"].as_str()?.to_owned(),
            ))
        })
        .collect()
}

async fn connect(config: &Value, cwd: &Path) -> Result<Client, String> {
    match config["type"].as_str().unwrap_or("stdio") {
        "stdio" => {
            let command = config["command"]
                .as_str()
                .filter(|c| !c.is_empty())
                .ok_or("it has no command")?;
            let mut process = tokio::process::Command::new(command);
            process
                .args(
                    config["args"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str),
                )
                .envs(pairs(&config["env"]))
                .current_dir(cwd)
                .kill_on_drop(true);
            let transport = TokioChildProcess::new(process)
                .map_err(|_| format!("{command} could not be started"))?;
            ().serve(transport)
                .await
                .map_err(|_| "it did not complete the MCP handshake".to_owned())
        }
        "http" => {
            let url = config["url"].as_str().ok_or("it has no url")?;
            let mut transport = StreamableHttpClientTransportConfig::with_uri(url.to_owned());
            transport.reinit_on_expired_session = false;
            for (name, value) in pairs(&config["headers"]) {
                let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| "it has an invalid header name")?;
                let value = reqwest::header::HeaderValue::from_str(&value)
                    .map_err(|_| "it has an invalid header value")?;
                transport.custom_headers.insert(name, value);
            }
            let http = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| "no HTTP client could be built")?;
            ().serve(StreamableHttpClientTransport::with_client(http, transport))
                .await
                .map_err(|_| "it did not complete the MCP handshake".to_owned())
        }
        other => Err(format!("{other} servers are not supported")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exposed_names_are_valid_short_and_distinct() {
        let taken = |n: &str| n == "mcp__agentworks__send_message";
        assert_eq!(
            exposed_name("agent works", "read.file", |_| false),
            "mcp__agent_works__read_file"
        );
        assert_eq!(
            exposed_name("agentworks", "send_message", taken),
            "mcp__agentworks__send_message_2"
        );
        let long = exposed_name("server", &"t".repeat(100), |_| false);
        assert_eq!(long.chars().count(), 64);
    }

    #[test]
    fn results_keep_text_and_mark_the_rest() {
        let out = result_output(&json!({"content": [
            {"type": "text", "text": "hello"},
            {"type": "image", "data": "AAAA", "mimeType": "image/png"},
            {"type": "resource", "resource": {"uri": "file:///a", "text": "body"}},
        ], "isError": true}));
        assert_eq!(out.text, "hello\n[image content omitted]\nbody");
        assert!(out.is_error);
        let structured = result_output(&json!({"content": [], "structuredContent": {"n": 1}}));
        assert_eq!(structured.text, "{\"n\":1}");
        assert!(!structured.is_error);
    }

    #[tokio::test]
    async fn unavailable_servers_are_reported_not_fatal() {
        let configs = json!([
            {"name": "missing", "command": "/nonexistent/mcp-server", "args": [], "env": []},
            {"name": "old", "type": "sse", "url": "http://127.0.0.1:9/sse", "headers": []},
        ]);
        let (servers, problems) = McpServers::connect(&configs, Path::new("/")).await;
        assert!(servers.specs().is_empty());
        assert_eq!(problems.len(), 2);
        assert!(problems[0].contains("missing") && problems[0].contains("could not be started"));
        assert!(problems[1].contains("sse servers are not supported"));
    }
}
