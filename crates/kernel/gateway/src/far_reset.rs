use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use futures_util::{StreamExt, stream};

use super::{
    GENERATIVE_UNARY, Inner,
    endpoints::{match_count, match_generate},
};
use hofund_codec::Codec;
use hofund_plugin_api::responses_ws as wire;

const FAR_WAIT: Duration = Duration::from_secs(300);
const BODY_MOST: usize = 64 * 1024;

pub(super) async fn guard(State(app): State<Arc<Inner>>, request: Request, next: Next) -> Response {
    let codec = codec_for_path(&app, request.uri().path());
    let response = next.run(request).await;
    match codec {
        Some(codec) => shape_at(response, codec.as_ref(), SystemTime::now()).await,
        None => response,
    }
}

fn codec_for_path(app: &Inner, path: &str) -> Option<Arc<dyn Codec>> {
    let path = match path {
        "/responses" => "/v1/responses",
        "/v1/messages/count_tokens" => "/v1/messages",
        path => path,
    };
    let key = if match_count(path).is_some() {
        GENERATIVE_UNARY
    } else {
        match_generate(path)
            .as_ref()
            .map(|route| route.key)
            .unwrap_or(path)
    };
    app.codecs.get(key).cloned()
}

async fn shape_at(response: Response, codec: &dyn Codec, now: SystemTime) -> Response {
    if response.status() != StatusCode::TOO_MANY_REQUESTS {
        return response;
    }
    let Some(wait) = far_wait(response.headers(), now) else {
        return response;
    };
    let resets_at = now
        .checked_add(wait)
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .and_then(|since| i64::try_from(since.as_secs()).ok())
        .unwrap_or(i64::MAX);
    let (mut parts, body) = response.into_parts();
    parts
        .headers
        .insert("x-should-retry", HeaderValue::from_static("false"));
    let mut body_stream = body.into_data_stream();
    let mut chunks = Vec::new();
    let mut length = 0usize;
    while let Some(chunk) = body_stream.next().await {
        match chunk {
            Ok(chunk) => {
                length = length.saturating_add(chunk.len());
                chunks.push(Ok(chunk));
            }
            Err(error) => chunks.push(Err(error)),
        }
        if length > BODY_MOST || chunks.last().is_some_and(Result::is_err) {
            let prefix = stream::iter(chunks);
            return Response::from_parts(parts, Body::from_stream(prefix.chain(body_stream)));
        }
    }
    let original =
        chunks
            .into_iter()
            .flatten()
            .fold(Vec::with_capacity(length), |mut body, chunk: Bytes| {
                body.extend_from_slice(&chunk);
                body
            });
    let rewritten = codec.terminal_error_body(&original, wait, resets_at);
    if rewritten.body != original {
        parts.headers.remove(header::CONTENT_LENGTH);
    }
    let has_client_header = parts
        .headers
        .keys()
        .any(|name| name.as_str().starts_with(wire::CLIENT_HEADER_PREFIX));
    if !has_client_header
        && let Some(message) = rewritten.promo_message
        && let Ok(value) = header::HeaderValue::from_str(&message)
    {
        parts.headers.insert(wire::PROMO_MESSAGE_HEADER, value);
    }
    Response::from_parts(parts, Body::from(rewritten.body))
}

fn far_wait(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let retry_after = headers
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let wait = if let Some(value) = retry_after {
        parse_delay(value, 1.0).or_else(|| {
            let at = httpdate::parse_http_date(value).ok()?;
            at.duration_since(now).ok()
        })
    } else if headers.contains_key(header::RETRY_AFTER) {
        None
    } else {
        headers
            .get("retry-after-ms")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .and_then(|value| parse_delay(value, 0.001))
    };
    wait.filter(|wait| *wait > FAR_WAIT)
}

fn parse_delay(value: &str, scale: f64) -> Option<Duration> {
    let seconds = value.parse::<f64>().ok()? * scale;
    Duration::try_from_secs_f64(seconds).ok()
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;
    use hofund_codec::{AnthropicMessages, OpenAiResponses};
    use serde_json::Value;

    use super::*;

    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_800_000_000)
    }

    fn far_response(body: Vec<u8>) -> Response {
        Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header(header::RETRY_AFTER, "20000")
            .body(Body::from(body))
            .expect("response")
    }

    async fn body(response: Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body")
            .to_vec()
    }

    #[test]
    fn d303_wait_reads_seconds_dates_and_milliseconds_at_an_injected_clock() {
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("300"));
        assert_eq!(far_wait(&headers, now()), None);
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("300.001"));
        assert_eq!(
            far_wait(&headers, now()),
            Some(Duration::from_millis(300_001))
        );
        headers.insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&httpdate::fmt_http_date(now() + Duration::from_secs(301)))
                .expect("date"),
        );
        assert_eq!(far_wait(&headers, now()), Some(Duration::from_secs(301)));
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("not-a-date"));
        headers.insert("retry-after-ms", HeaderValue::from_static("900000"));
        assert_eq!(far_wait(&headers, now()), None);
        headers.remove(header::RETRY_AFTER);
        assert_eq!(far_wait(&headers, now()), Some(Duration::from_secs(900)));
    }

    #[tokio::test]
    async fn d303_spend_cap_uses_the_terminal_responses_shape() {
        let response = crate::spend_cap_response(&OpenAiResponses, Some(10_800));
        let response = shape_at(response, &OpenAiResponses, now()).await;
        assert_eq!(
            response.headers().get("x-should-retry"),
            Some(&HeaderValue::from_static("false"))
        );
        assert_eq!(
            response.headers().get(header::RETRY_AFTER),
            Some(&HeaderValue::from_static("10800"))
        );
        let body: Value = serde_json::from_slice(&body(response).await).expect("json");
        assert_eq!(body["error"]["type"], "usage_limit_reached");
        assert_eq!(body["error"]["code"], "insufficient_quota");
        assert_eq!(body["error"]["message"], "spend cap reached");
        assert_eq!(body["error"]["resets_at"], 1_800_000_000i64 + 10_800);
    }

    #[tokio::test]
    async fn d303_special_and_oversized_bodies_are_preserved() {
        let own = br#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","plan_type":"plus","resets_at":1900000000}}
"#
        .to_vec();
        let mut response = far_response(own.clone());
        response
            .headers_mut()
            .insert(wire::PLAN_TYPE_HEADER, HeaderValue::from_static("plus"));
        let response = shape_at(response, &OpenAiResponses, now()).await;
        assert!(response.headers().get(wire::PROMO_MESSAGE_HEADER).is_none());
        assert_eq!(body(response).await, own);

        let long = format!(
            "{{\"error\":{{\"message\":\"{}\"}}}}",
            "x".repeat(BODY_MOST)
        )
        .into_bytes();
        let response = shape_at(far_response(long.clone()), &OpenAiResponses, now()).await;
        assert_eq!(body(response).await, long);

        let messages = br#"{"type":"error","error":{"type":"rate_limit_error","message":"wait"}}
"#
        .to_vec();
        let response = shape_at(far_response(messages.clone()), &AnthropicMessages, now()).await;
        assert_eq!(
            response.headers().get("x-should-retry"),
            Some(&HeaderValue::from_static("false"))
        );
        assert_eq!(body(response).await, messages);
    }

    #[tokio::test]
    async fn d303_existing_codes_and_client_headers_are_not_replaced() {
        let original =
            br#"{"error":{"type":"rate_limit_error","code":"account_window","message":"held"}}"#
                .to_vec();
        let response = shape_at(far_response(original), &OpenAiResponses, now()).await;
        let body: Value = serde_json::from_slice(&body(response).await).expect("json");
        assert_eq!(body["error"]["code"], "account_window");

        let original = r#"{"error":{"type":"rate_limit_error","message":"held — back at 5 pm… "}}"#
            .as_bytes()
            .to_vec();
        let mut response = far_response(original);
        response
            .headers_mut()
            .insert(wire::PLAN_TYPE_HEADER, HeaderValue::from_static("plus"));
        let response = shape_at(response, &OpenAiResponses, now()).await;
        assert!(response.headers().get(wire::PROMO_MESSAGE_HEADER).is_none());
    }

    #[tokio::test]
    async fn d303_promo_message_is_visible_ascii_and_bounded() {
        let message = format!("held — back at 5 pm… {}", "word ".repeat(200));
        let original = serde_json::to_vec(&serde_json::json!({
            "error": {"type": "rate_limit_error", "message": message}
        }))
        .expect("json");
        let response = shape_at(far_response(original), &OpenAiResponses, now()).await;
        let promo = response
            .headers()
            .get(wire::PROMO_MESSAGE_HEADER)
            .and_then(|value| value.to_str().ok())
            .expect("promo");
        assert!(promo.starts_with("held - back at 5 pm..."));
        assert!(promo.len() <= 600);
        assert!(promo.is_ascii());
        assert!(!promo.ends_with('.'));
    }
}
