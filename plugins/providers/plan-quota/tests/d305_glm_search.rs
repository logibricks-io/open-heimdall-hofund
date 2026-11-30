//! D-305: GLM Coding Plan search MCP behavior against a recording host.

use hofund_kit_upstream::{TestHost, block_on};
use hofund_plugin_api::{PlanQuery, PluginId};
use hofund_plugin_plan_quota::{glm_search, glm_search_endpoint};
use hofund_plugin_sdk::json::{Value, json};

const KEY: &str = "sk-glm-test-key";
const BASE: &str = "http://127.0.0.1:43210/api/coding/paas/v4";

fn query() -> PlanQuery {
    PlanQuery::new(vec![BASE.to_owned()], KEY)
}

fn host() -> (tempfile::TempDir, TestHost) {
    let root = tempfile::tempdir().expect("temporary host");
    let host = TestHost::open(PluginId::from_static("plan-quota"), root.path());
    (root, host)
}

fn queue_session(host: &TestHost, result: Value, event_stream: bool) {
    host.http().enqueue_response(
        200,
        &[("mcp-session-id", "sess-1"), ("content-type", "application/json")],
        json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"web_search_prime","version":"1"}}})
            .to_string(),
    );
    host.http().enqueue_response(202, &[], Vec::new());
    let reply = json!({"jsonrpc":"2.0","id":2,"result":result});
    if event_stream {
        let progress = json!({"jsonrpc":"2.0","method":"notifications/progress"});
        host.http().enqueue_response(
            200,
            &[("content-type", "text/event-stream")],
            format!("event: message\ndata: {progress}\n\nevent: message\ndata: {reply}\n\n"),
        );
    } else {
        host.http().enqueue_response(
            200,
            &[("content-type", "application/json")],
            reply.to_string(),
        );
    }
    host.http().enqueue_response(200, &[], Vec::new());
}

#[test]
fn d305_search_endpoint_accepts_only_coding_plan_chat_bases() {
    for (base, preset, expected) in [
        (
            "https://open.bigmodel.cn/api/coding/paas/v4",
            "",
            Some("https://open.bigmodel.cn/api/mcp/web_search_prime/mcp"),
        ),
        (
            "https://api.z.ai/api/coding/paas/v4/",
            "",
            Some("https://api.z.ai/api/mcp/web_search_prime/mcp"),
        ),
        (
            BASE,
            "zhipu",
            Some("http://127.0.0.1:43210/api/mcp/web_search_prime/mcp"),
        ),
        (
            BASE,
            "zai",
            Some("http://127.0.0.1:43210/api/mcp/web_search_prime/mcp"),
        ),
        ("https://open.bigmodel.cn/api/paas/v4", "", None),
        ("https://open.bigmodel.cn/api/anthropic", "", None),
        (BASE, "", None),
        (BASE, "kimi-code-cn", None),
    ] {
        assert_eq!(
            glm_search_endpoint(base, preset).as_deref(),
            expected,
            "base {base}, preset {preset}"
        );
    }
}

#[test]
fn d305_search_calls_web_search_prime_and_closes_the_session() {
    let (_root, host) = host();
    let list = json!([{
        "title":"Go <b>downloads</b>",
        "link":"https://go.dev/dl/",
        "content":"go1.27.1 is the latest release.",
        "media":"Go",
        "publish_date":"2026-09-30"
    }]);
    queue_session(
        &host,
        json!({"content":[{"type":"text","text":list.to_string()}]}),
        true,
    );
    let hits = block_on(glm_search(
        host.context(),
        &query(),
        "zhipu",
        "latest go",
        5,
    ))
    .expect("search succeeds");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title(), "Go downloads");
    assert_eq!(hits[0].url(), "https://go.dev/dl/");
    assert_eq!(hits[0].text(), "go1.27.1 is the latest release.");
    assert_eq!(hits[0].age(), "2026-09-30");

    let calls = host.http().calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].method(), "POST");
    assert_eq!(calls[1].method(), "POST");
    assert_eq!(calls[2].method(), "POST");
    assert_eq!(calls[3].method(), "DELETE");
    for call in &calls {
        assert_eq!(
            call.uri(),
            "http://127.0.0.1:43210/api/mcp/web_search_prime/mcp"
        );
        assert_eq!(call.sensitive_headers(), ["authorization"]);
    }
    let initialize: Value =
        hofund_plugin_sdk::json::from_slice(calls[0].body()).expect("initialize");
    assert_eq!(initialize["method"], "initialize");
    assert_eq!(initialize["params"]["protocolVersion"], "2025-03-26");
    assert_eq!(initialize["params"]["clientInfo"]["name"], "hofund-search");
    assert_eq!(calls[0].header("mcp-session-id"), None);
    let notification: Value =
        hofund_plugin_sdk::json::from_slice(calls[1].body()).expect("notification");
    assert_eq!(notification["method"], "notifications/initialized");
    assert!(notification.get("id").is_none());
    let call: Value = hofund_plugin_sdk::json::from_slice(calls[2].body()).expect("tools call");
    assert_eq!(call["method"], "tools/call");
    assert_eq!(call["params"]["name"], "web_search_prime");
    assert_eq!(
        call["params"]["arguments"],
        json!({"search_query":"latest go"})
    );
    for request in &calls[1..] {
        assert_eq!(request.header("mcp-session-id"), Some("sess-1"));
    }
    for request in &calls[1..3] {
        assert_eq!(request.header("mcp-protocol-version"), Some("2025-03-26"));
        assert_eq!(
            request.header("accept"),
            Some("application/json, text/event-stream")
        );
    }
}

#[test]
fn d305_search_reads_nested_json_and_alternate_result_fields() {
    let (_root, host) = host();
    let list = json!({"results":[
        {"name":"","url":"https://go.dev/dl/","summary":"go1.27.1 is out.","website":"Go downloads","date":"2026-09-30"},
        {"title":"second","href":"https://example.test/two","description":"second result"}
    ]});
    let quoted = json!(list.to_string()).to_string();
    queue_session(
        &host,
        json!({"content":[{"type":"text","text":quoted}]}),
        false,
    );
    let hits = block_on(glm_search(
        host.context(),
        &query(),
        "zhipu",
        "latest go",
        1,
    ))
    .expect("nested results");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title(), "Go downloads");
    assert_eq!(hits[0].url(), "https://go.dev/dl/");
    assert_eq!(hits[0].text(), "go1.27.1 is out.");
    assert_eq!(hits[0].age(), "2026-09-30");
}

#[test]
fn d305_tool_refusal_is_redacted_and_still_closes_the_session() {
    let (_root, host) = host();
    queue_session(
        &host,
        json!({"content":[{"type":"text","text":format!("{KEY}: search quota used up")}],"isError":true}),
        true,
    );
    let error = block_on(glm_search(
        host.context(),
        &query(),
        "zhipu",
        "latest go",
        5,
    ))
    .expect_err("tool refusal");
    assert!(error.message().contains("search quota used up"));
    assert!(!error.message().contains(KEY));
    assert!(error.message().contains("[redacted]"));
    let calls = host.http().calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[3].method(), "DELETE");
}

#[test]
fn d305_words_without_results_are_an_error() {
    let (_root, host) = host();
    queue_session(
        &host,
        json!({"content":[{"type":"text","text":"Search quota exhausted"}]}),
        false,
    );
    let error = block_on(glm_search(
        host.context(),
        &query(),
        "zhipu",
        "latest go",
        5,
    ))
    .expect_err("no results");
    assert_eq!(error.message(), "Search quota exhausted");
}

#[test]
fn d305_pay_as_you_go_base_never_calls_the_search_server() {
    let (_root, host) = host();
    let query = PlanQuery::new(vec!["http://127.0.0.1:43210/api/paas/v4".to_owned()], KEY);
    let error = block_on(glm_search(host.context(), &query, "zhipu", "latest go", 5))
        .expect_err("not a Coding Plan");
    assert!(error.message().contains("no GLM Coding Plan Chat base"));
    assert!(host.http().calls().is_empty());
}

#[test]
fn d305_http_error_is_redacted() {
    let (_root, host) = host();
    host.http().enqueue_response(
        401,
        &[("content-type", "application/json")],
        json!({"error":{"message":format!("bad key {KEY}")}}).to_string(),
    );
    let error = block_on(glm_search(
        host.context(),
        &query(),
        "zhipu",
        "latest go",
        5,
    ))
    .expect_err("bad key");
    assert_eq!(error.status(), Some(401));
    assert!(!error.message().contains(KEY));
    assert!(error.message().contains("[redacted]"));
    assert_eq!(host.http().calls().len(), 1);
}

#[test]
fn d305_redacts_a_key_straddling_the_error_clip_boundary() {
    let (_root, host) = host();
    let said = format!("{}{KEY} trailing text", "x".repeat(494));
    queue_session(
        &host,
        json!({"content":[{"type":"text","text":said}],"isError":true}),
        false,
    );
    let error = block_on(glm_search(
        host.context(),
        &query(),
        "zhipu",
        "latest go",
        5,
    ))
    .expect_err("tool refusal");
    assert!(!error.message().contains("sk-glm"));
    assert!(error.message().contains("[redac"));
}

#[test]
fn d305_markup_normalization_preserves_unclosed_text_and_falls_back() {
    let (_root, host) = host();
    let list = json!([{
        "title":"<b></b>",
        "media":"AT&amp;T",
        "link":"https://example.test/result",
        "content":"score < 10 &amp; rising"
    }]);
    queue_session(
        &host,
        json!({"content":[{"type":"text","text":list.to_string()}]}),
        false,
    );
    let hits = block_on(glm_search(
        host.context(),
        &query(),
        "zhipu",
        "latest go",
        5,
    ))
    .expect("search succeeds");
    assert_eq!(hits[0].title(), "AT&T");
    assert_eq!(hits[0].text(), "score < 10 & rising");
}

#[test]
fn d305_json_rpc_tool_not_found_is_an_error_and_closes_the_session() {
    let (_root, host) = host();
    host.http().enqueue_response(
        200,
        &[
            ("mcp-session-id", "sess-1"),
            ("content-type", "application/json"),
        ],
        json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26"}}).to_string(),
    );
    host.http().enqueue_response(202, &[], Vec::new());
    host.http().enqueue_response(
        200,
        &[("content-type", "application/json")],
        json!({"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"Tool not found"}})
            .to_string(),
    );
    host.http().enqueue_response(200, &[], Vec::new());
    let error = block_on(glm_search(
        host.context(),
        &query(),
        "zhipu",
        "latest go",
        5,
    ))
    .expect_err("JSON-RPC refusal");
    assert!(error.message().contains("Tool not found"));
    assert!(!error.message().contains("no results"));
    let calls = host.http().calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[3].method(), "DELETE");
}

#[test]
fn d305_initialize_failure_closes_a_stored_session() {
    let (_root, host) = host();
    host.http().enqueue_response(
        500,
        &[
            ("mcp-session-id", "sess-1"),
            ("content-type", "application/json"),
        ],
        json!({"error":{"message":"initialize failed"}}).to_string(),
    );
    host.http().enqueue_response(200, &[], Vec::new());
    let error = block_on(glm_search(
        host.context(),
        &query(),
        "zhipu",
        "latest go",
        5,
    ))
    .expect_err("initialize refusal");
    assert_eq!(error.status(), Some(500));
    let calls = host.http().calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].method(), "DELETE");
    assert_eq!(calls[1].header("mcp-session-id"), Some("sess-1"));
}

#[test]
fn d305_search_endpoint_strips_url_userinfo() {
    let endpoint = glm_search_endpoint(
        "http://user:proxy-secret@127.0.0.1:43210/api/coding/paas/v4",
        "zhipu",
    )
    .expect("eligible custom-host base");
    assert!(!endpoint.contains("user"));
    assert!(!endpoint.contains("proxy-secret"));
    assert_eq!(
        endpoint,
        "http://127.0.0.1:43210/api/mcp/web_search_prime/mcp"
    );
}
