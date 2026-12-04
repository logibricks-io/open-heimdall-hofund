//! D-312: stream_off remains limited to kernel-built keyed providers.

mod support;

use std::fs;
use std::path::{Path, PathBuf};

use hofund_control_proto::{
    API_VERSION, ConfigResponse, ControlErrorKind, ProviderListResponse, ProviderPatchRequest,
    ProviderSummary, ProviderWriteResponse, Response, decode_error_envelope, decode_response,
};
use hofund_daemon::{ControlRuntime, Running, StartOptions, check, start_with_options};
use serde_json::json;

fn provider(id: &str, protocol: &str, base_url: &str, stream_off: bool) -> String {
    format!(
        "[[providers]]\nid = \"{id}\"\nprotocol = \"{protocol}\"\nbase_url = \"{base_url}\"\napi_key = \"test-key\"\nstream_off = {stream_off}\n[providers.models]\nrefresh = \"off\"\n"
    )
}

fn external_provider(stream_off: bool) -> String {
    format!(
        "[[providers]]\nid = \"external\"\npreset = \"azure\"\nprotocol = \"openai-chat\"\nbase_url = \"http://127.0.0.1:9/v1\"\napi_key = \"test-key\"\nstream_off = {stream_off}\n[providers.models]\nrefresh = \"off\"\n"
    )
}

fn config(providers: &str) -> String {
    format!("listen = \"127.0.0.1:0\"\n[catalog]\nrefresh = \"off\"\npoll = \"off\"\n{providers}")
}

fn write_config(dir: &Path, text: &str) -> PathBuf {
    let path = dir.join("hofund.toml");
    fs::write(&path, text).expect("config");
    path
}

async fn start_control(dir: &Path, text: &str) -> Running {
    let path = write_config(dir, text);
    support::within(
        "start daemon",
        support::REQUEST,
        start_with_options(
            &path,
            StartOptions {
                control_listen: Some("127.0.0.1:0".parse().expect("control address")),
                control_runtime: Some(ControlRuntime::new(None, dir.to_path_buf())),
                skip_config_watch: true,
                hofund_addr: Some(String::new()),
                ..StartOptions::default()
            },
        ),
    )
    .await
    .expect("daemon")
}

fn token(dir: &Path) -> String {
    fs::read_to_string(dir.join("hofund.token"))
        .expect("token")
        .trim()
        .to_owned()
}

fn control_url(running: &Running, route: &str) -> String {
    format!(
        "http://{}{route}",
        running.control_local_addr().expect("control address")
    )
}

async fn control_get<T: Response>(
    running: &Running,
    dir: &Path,
    route: &str,
) -> T {
    let response = support::client()
        .get(control_url(running, route))
        .bearer_auth(token(dir))
        .send()
        .await
        .expect("control response");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    decode_response(API_VERSION, &response.bytes().await.expect("control body"))
        .expect("control DTO")
}

async fn control_patch(
    running: &Running,
    dir: &Path,
    id: &str,
    expected_revision: &str,
) -> (reqwest::StatusCode, Vec<u8>) {
    let request: ProviderPatchRequest = serde_json::from_value(json!({
        "version": API_VERSION,
        "expected_revision": expected_revision,
        "stream_off": true,
    }))
    .expect("patch request");
    let response = support::client()
        .patch(control_url(running, &format!("/v1/hofund/providers/{id}")))
        .bearer_auth(token(dir))
        .json(&request)
        .send()
        .await
        .expect("patch response");
    let status = response.status();
    (status, response.bytes().await.expect("patch body").to_vec())
}

fn summary<'a>(list: &'a ProviderListResponse, id: &str) -> &'a ProviderSummary {
    list.providers
        .iter()
        .find(|provider| provider.id == id)
        .expect("provider summary")
}

#[tokio::test]
async fn d312_external_plugin_patch_rejects_stream_off_without_config_changes() {
    let dir = tempfile::tempdir().expect("temp dir");
    let original = config(&external_provider(false));
    let running = start_control(dir.path(), &original).await;
    let before: ConfigResponse = control_get(&running, dir.path(), "/v1/hofund/config").await;

    let (status, body) =
        control_patch(&running, dir.path(), "external", &before.disk_revision).await;
    assert_eq!(status, reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    let error = decode_error_envelope(API_VERSION, &body)
        .expect("error envelope")
        .error;
    assert_eq!(error.kind, ControlErrorKind::Unprocessable);
    assert_eq!(
        error.message,
        "external provider plugins do not take stream_off"
    );
    assert!(
        error
            .details
            .iter()
            .any(|issue| issue.field == "stream_off"),
        "missing stream_off field issue"
    );

    let after: ConfigResponse = control_get(&running, dir.path(), "/v1/hofund/config").await;
    assert_eq!(after.disk_revision, before.disk_revision);
    assert_eq!(after.runtime_revision, before.runtime_revision);
    assert_eq!(after.text, original);
    assert_eq!(
        fs::read_to_string(dir.path().join("hofund.toml")).expect("config after patch"),
        original
    );
    support::shutdown(running).await;
}

#[test]
fn d312_check_rejects_stream_off_for_external_plugin() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = write_config(dir.path(), &config(&external_provider(true)));
    let error = check(&path).expect_err("external plugin accepted stream_off");
    assert_eq!(
        error.to_string(),
        "provider `external` cannot use stream_off with an external provider plugin"
    );
}

#[tokio::test]
async fn d312_provider_list_distinguishes_keyed_factories_and_echoes_stream_off() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut providers = String::new();
    for (id, protocol, base_url) in [
        ("keyed-chat", "openai-chat", "http://127.0.0.1:9/v1"),
        ("keyed-messages", "anthropic-messages", "http://127.0.0.1:9"),
        (
            "keyed-generative",
            "generative-language",
            "http://127.0.0.1:9/v1beta",
        ),
    ] {
        providers.push_str(&provider(id, protocol, base_url, false));
    }
    providers.push_str(&external_provider(false));
    let running = start_control(dir.path(), &config(&providers)).await;

    let list: ProviderListResponse =
        control_get(&running, dir.path(), "/v1/hofund/providers").await;
    for id in ["keyed-chat", "keyed-messages", "keyed-generative"] {
        assert!(summary(&list, id).takes_stream_off, "{id}");
        assert!(!summary(&list, id).stream_off, "{id}");
    }
    assert!(!summary(&list, "external").takes_stream_off);

    let before: ConfigResponse = control_get(&running, dir.path(), "/v1/hofund/config").await;
    let (status, body) =
        control_patch(&running, dir.path(), "keyed-chat", &before.disk_revision).await;
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let patched: ProviderWriteResponse = decode_response(API_VERSION, &body).expect("patch DTO");
    assert!(patched.provider.stream_off);
    assert!(patched.provider.takes_stream_off);
    assert_ne!(patched.disk_revision, before.disk_revision);

    let list: ProviderListResponse =
        control_get(&running, dir.path(), "/v1/hofund/providers").await;
    assert!(summary(&list, "keyed-chat").stream_off);
    assert!(summary(&list, "keyed-chat").takes_stream_off);
    assert!(!summary(&list, "external").stream_off);
    assert!(!summary(&list, "external").takes_stream_off);
    support::shutdown(running).await;
}
