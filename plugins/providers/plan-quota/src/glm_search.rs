//! GLM Coding Plan web search over its Streamable HTTP MCP server.

use hofund_plugin_api::{BodyStream, HostContext, PlanQuery, PluginError, SecretString};
use hofund_plugin_sdk::json::{Value, json};
use hofund_plugin_sdk::{Call, HeaderMap};

const CODING_PATH: &str = "/api/coding/paas/v4";
const SEARCH_PATH: &str = "/api/mcp/web_search_prime/mcp";
const SEARCH_TOOL: &str = "web_search_prime";
const PROTOCOL: &str = "2025-03-26";
const REPLY_CAP: usize = 8 << 20;
const ERROR_CAP: usize = 64 << 10;

/// One web result returned by the plan's search tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    title: String,
    url: String,
    text: String,
    age: String,
}

impl SearchHit {
    /// The result title, stripped of markup.
    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The result address.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The result summary, stripped of markup and bounded to 4096 characters.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The publication date when the tool supplied one.
    #[must_use]
    pub fn age(&self) -> &str {
        &self.age
    }
}

/// Derives the search MCP address from a Chat base and preset id.
///
/// Only a Coding Plan Chat base qualifies. The two official hosts are known
/// directly; a custom host must use the `zhipu` or `zai` preset so an unrelated
/// service with the same path is not given the key.
#[must_use]
pub fn glm_search_endpoint(chat_base: &str, preset: &str) -> Option<String> {
    let mut url = hofund_plugin_sdk::url::Url::parse(chat_base.trim()).ok()?;
    if url.path().trim_end_matches('/') != CODING_PATH {
        return None;
    }
    let official = matches!(url.host_str()?, "open.bigmodel.cn" | "api.z.ai");
    if !official && !matches!(preset, "zhipu" | "zai") {
        return None;
    }
    url.set_path(SEARCH_PATH);
    url.set_query(None);
    url.set_fragment(None);
    Some(url.into())
}

/// Searches with one GLM Coding Plan key and returns at most `limit` results.
///
/// The call initializes an MCP session, sends the initialized notification,
/// calls `web_search_prime` with `search_query`, and deletes the session. JSON
/// and event-stream replies are accepted. Errors and tool refusals never expose
/// the plan key.
///
/// # Errors
///
/// Returns [`PluginError`] when the plan endpoint is not eligible, the key or
/// query is empty, `limit` is zero, HTTP or MCP fails, or the tool returns no
/// readable results.
pub async fn glm_search(
    host: &HostContext,
    query: &PlanQuery,
    preset: &str,
    search_query: &str,
    limit: usize,
) -> Result<Vec<SearchHit>, PluginError> {
    let key = query.api_key();
    let result = search_inner(host, query, preset, search_query, limit).await;
    result.map_err(|error| {
        let message = if key.is_empty() {
            error.message().to_owned()
        } else {
            error.message().replace(key, "[redacted]")
        };
        error.with_message(message)
    })
}

async fn search_inner(
    host: &HostContext,
    query: &PlanQuery,
    preset: &str,
    search_query: &str,
    limit: usize,
) -> Result<Vec<SearchHit>, PluginError> {
    if query.api_key().is_empty() {
        return Err(PluginError::auth("a GLM Coding Plan key is required"));
    }
    if search_query.trim().is_empty() {
        return Err(PluginError::config("the search query is empty"));
    }
    if limit == 0 {
        return Err(PluginError::config("the search result limit is zero"));
    }
    let endpoint = query
        .bases()
        .iter()
        .find_map(|base| glm_search_endpoint(base, preset))
        .ok_or_else(|| {
            PluginError::unsupported("this provider has no GLM Coding Plan Chat base")
        })?;
    let secret = SecretString::from(query.api_key().to_owned());
    let mut session = McpSession {
        http: host.http(),
        endpoint,
        secret,
        session: String::new(),
    };
    session
        .call(
            1,
            "initialize",
            json!({
                "protocolVersion": PROTOCOL,
                "capabilities": {},
                "clientInfo": {"name": "hofund-search", "version": "1"}
            }),
        )
        .await?;
    session.note("notifications/initialized").await;
    let result = session
        .call(
            2,
            "tools/call",
            json!({
                "name": SEARCH_TOOL,
                "arguments": {"search_query": search_query}
            }),
        )
        .await
        .and_then(|result| read_tool_result(&result, limit));
    session.end().await;
    result
}

struct McpSession<'a> {
    http: &'a hofund_plugin_api::HttpHandle,
    endpoint: String,
    secret: SecretString,
    session: String,
}

impl McpSession<'_> {
    fn call_builder(&self, body: Vec<u8>) -> Result<Call, PluginError> {
        let mut call = Call::post(&self.endpoint)
            .bearer(&self.secret)?
            .header("accept", "application/json, text/event-stream")
            .header("user-agent", "hofund-search/1")
            .json(body);
        if !self.session.is_empty() {
            call = call
                .header("mcp-session-id", &self.session)
                .header("mcp-protocol-version", PROTOCOL);
        }
        Ok(call)
    }

    async fn post(
        &mut self,
        body: Value,
        cap: usize,
    ) -> Result<(u16, HeaderMap, Vec<u8>), PluginError> {
        let body = serde_json_bytes(&body)?;
        let call = self.call_builder(body)?;
        let response = call.open_raw(self.http, 1).await?;
        if let Some(session) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            && !session.is_empty()
        {
            self.session = session.to_owned();
        }
        let (parts, body) = response.into_parts();
        let bytes = read_capped(body, cap).await?;
        Ok((parts.status.as_u16(), parts.headers, bytes))
    }

    async fn call(&mut self, id: u64, method: &str, params: Value) -> Result<Value, PluginError> {
        let (status, headers, body) = self
            .post(
                json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
                REPLY_CAP,
            )
            .await?;
        if status >= 300 {
            return Err(PluginError::status_error(
                status,
                format!(
                    "the search MCP server answered HTTP {status}: {}",
                    clip(&body, 500)
                ),
            ));
        }
        let content_type = headers
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let message = decode_reply(&body, content_type, id)?;
        if let Some(error) = message.get("error").filter(|error| !error.is_null()) {
            let text = error
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| clip(&error.to_string().into_bytes(), 500), str::to_owned);
            return Err(PluginError::decode(format!(
                "the search MCP server refused {method}: {text}"
            )));
        }
        Ok(message.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn note(&mut self, method: &str) {
        let _ = self
            .post(json!({"jsonrpc": "2.0", "method": method}), ERROR_CAP)
            .await;
    }

    async fn end(&mut self) {
        if self.session.is_empty() {
            return;
        }
        let Ok(call) = Call::delete(&self.endpoint)
            .bearer(&self.secret)
            .map(|call| {
                call.header("mcp-session-id", &self.session)
                    .header("user-agent", "hofund-search/1")
            })
        else {
            return;
        };
        let _ = call.open_raw(self.http, 1).await;
    }
}

fn serde_json_bytes(value: &Value) -> Result<Vec<u8>, PluginError> {
    hofund_plugin_sdk::json::to_vec(value)
        .map_err(|error| PluginError::internal(format!("cannot encode the MCP request: {error}")))
}

async fn read_capped(mut body: BodyStream, cap: usize) -> Result<Vec<u8>, PluginError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next_chunk().await {
        let chunk = chunk?;
        if bytes.len().saturating_add(chunk.len()) > cap {
            return Err(PluginError::decode("the search MCP reply is too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn decode_reply(body: &[u8], content_type: &str, id: u64) -> Result<Value, PluginError> {
    if !content_type.starts_with("text/event-stream") {
        return hofund_plugin_sdk::json::from_slice(body).map_err(|_| {
            PluginError::decode(format!(
                "the search MCP reply is not JSON: {}",
                clip(body, 300)
            ))
        });
    }
    let text = String::from_utf8_lossy(body);
    let mut data = Vec::new();
    for line in text.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if !data.is_empty()
                && let Ok(message) = hofund_plugin_sdk::json::from_str::<Value>(&data.join("\n"))
                && reply_id_matches(&message, id)
            {
                return Ok(message);
            }
            data.clear();
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    Err(PluginError::decode(
        "the search event stream ended without the requested reply",
    ))
}

fn reply_id_matches(message: &Value, id: u64) -> bool {
    message
        .get("id")
        .is_some_and(|value| value.as_u64() == Some(id) || value.as_str() == Some(&id.to_string()))
}

fn read_tool_result(result: &Value, limit: usize) -> Result<Vec<SearchHit>, PluginError> {
    let texts = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>();
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let said = if texts.is_empty() {
            "the search tool failed".to_owned()
        } else {
            texts.join(" ")
        };
        return Err(PluginError::decode(clip(said.as_bytes(), 500)));
    }
    let mut hits = Vec::new();
    for text in &texts {
        hits.extend(read_results(text));
        if hits.len() >= limit {
            hits.truncate(limit);
            break;
        }
    }
    if hits.is_empty() {
        if let Some(text) = texts.first()
            && !text.trim_start().starts_with(['[', '{', '"'])
        {
            return Err(PluginError::decode(clip(text.as_bytes(), 500)));
        }
        return Err(PluginError::decode("the search tool returned no results"));
    }
    Ok(hits)
}

fn read_results(text: &str) -> Vec<SearchHit> {
    let mut value = Value::String(text.to_owned());
    for _ in 0..3 {
        let Value::String(encoded) = &value else {
            break;
        };
        let Ok(decoded) = hofund_plugin_sdk::json::from_str(encoded) else {
            return Vec::new();
        };
        value = decoded;
    }
    if let Value::Object(object) = value {
        value = ["search_result", "results", "items", "data"]
            .into_iter()
            .find_map(|key| object.get(key).filter(|value| value.is_array()).cloned())
            .unwrap_or(Value::Null);
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|row| {
            let url = string_field(row, &["link", "url", "href"])?;
            let title = string_field(row, &["title", "name"])
                .or_else(|| string_field(row, &["media", "website", "site_name"]))
                .unwrap_or_else(|| url.clone());
            Some(SearchHit {
                title: plain(&title),
                url,
                text: clip(
                    plain(
                        &string_field(row, &["content", "summary", "snippet", "description"])
                            .unwrap_or_default(),
                    )
                    .as_bytes(),
                    4096,
                ),
                age: string_field(row, &["publish_date", "date"]).unwrap_or_default(),
            })
        })
        .collect()
}

fn string_field(
    row: &hofund_plugin_sdk::json::Map<String, Value>,
    names: &[&str],
) -> Option<String> {
    names.iter().find_map(|name| {
        row.get(*name)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
    })
}

fn plain(text: &str) -> String {
    let mut output = String::new();
    let mut tag = false;
    for character in text.chars() {
        match character {
            '<' => tag = true,
            '>' if tag => {
                tag = false;
                output.push(' ');
            }
            _ if !tag => output.push(character),
            _ => {}
        }
    }
    output.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(body: &[u8], cap: usize) -> String {
    let text = String::from_utf8_lossy(body);
    let mut clipped = text.chars().take(cap).collect::<String>();
    if text.chars().count() > cap {
        clipped.push_str("...");
    }
    clipped
}
