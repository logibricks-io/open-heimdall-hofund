//! Which upstream failures another member may answer, and which rest nobody.
//!
//! The word lists match the reference's regular expressions one for one
//! (`reference: internal/gateway/fallback.go:1239-1527`,
//! `reference: internal/gateway/gateway.go:8230-8265`,
//! `reference: internal/gateway/routing.go:267`,
//! `reference: internal/catalog/catalog.go:1603-1679`). Each list is read on
//! the error's text and on the strings its JSON body escaped as `\u` (see
//! [`words_of`]). Text outside ASCII is written as `\u{..}` escapes; the
//! comment above each list says what it means.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use hofund_ir::{api_refused, too_long, words_of};
use hofund_plugin_api::{PluginError, PluginErrorKind};
use regex::Regex;

/// The words a model that generated nothing is told with.
const EMPTY_REPLY: &str = hofund_codec::EMPTY_REPLY_MESSAGE;

/// How far past a model's window an estimate must go to be taken as too long.
const UNSAID_MARGIN: f64 = 1.2;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a failover word list compiles")
}

/// Out of quota or slow down, said without the status for it. The last
/// words are balance, allowance, arrears, throttling, frequency, frequent,
/// pace, plan, usage, and ceiling.
static QUOTA_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        "(?i)quota|insufficient|balance|credit|billing|out of budget|budget (exceeded|exhausted)|exceeded|rate.?limit|usage.?limit|limit.?reached|hit your .*limit|limit.{0,24}resets|too many requests|overloaded|\u{4f59}\u{989d}|\u{989d}\u{5ea6}|\u{6b20}\u{8d39}|\u{9650}\u{6d41}|\u{9891}\u{7387}|\u{9891}\u{7e41}|\u{901f}\u{7387}|\u{5957}\u{9910}|\u{7528}\u{91cf}|\u{4e0a}\u{9650}",
    )
});

/// The account or key has no money left. The last words are balance,
/// arrears, top up, and account (short or stopped).
static CREDIT_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        "(?i)insufficient.?(balance|credit|fund)|balance|credit|billing|payment|arrear|overdue|suspended|\u{4f59}\u{989d}|\u{6b20}\u{8d39}|\u{5145}\u{503c}|\u{8d26}\u{6237}.*(\u{4e0d}\u{8db3}|\u{505c})",
    )
});

/// The model is not one this key serves. A model no provider behind a router
/// serves, and a deployment that does not exist, say so too. The last clause
/// is model, then absent, unsupported, unauthorized, or not enabled.
static UNSERVED_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        "(?i)model.{0,80}(not (supported|accessible|available|found|enabled|allowed)|unsupported|does ?n[o']t exist|unknown|invalid)|(no such|unknown|invalid|unsupported) model|model_not_found|has no provider supported|deployment[ _]?not[ _]?found|deployment.{0,60}does ?n[o']t exist|\u{6a21}\u{578b}.{0,12}(\u{4e0d}\u{5b58}\u{5728}|\u{4e0d}\u{652f}\u{6301}|\u{65e0}\u{6743}|\u{672a}\u{5f00}\u{901a})",
    )
});

/// A pooled upstream says only the requested model's credentials cooled down.
static MODEL_COOLING: LazyLock<Regex> =
    LazyLock::new(|| re("(?i)credentials for (?:the requested )?model .{0,200}?cooling down"));

/// The model is retired there, though a list may still name it.
static RETIRED_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        "(?i)\"ModelDeprecated\"|model_deprecated|model.{0,80}(has been|was|is now|is) (deprecated|retired|discontinued|decommissioned|sunset)",
    )
});

/// The vendor will not take requests from this client at all.
static REFUSED_WORDS: LazyLock<Regex> =
    LazyLock::new(|| re("(?i)unapproved channel|illegal api invocation"));

/// A member's per-image or image-payload size cap, not a request-shape,
/// image-format, image-count, or model-context refusal.
static IMAGE_SIZE_LIMIT_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)\b(?:images?|pictures?|photos?)\b[^.!?\r\n]{0,40}\b(?:larger than|too large|exceed(?:s|ed)?|over)\b[^.!?\r\n]{0,30}\b\d+(?:\.\d+)?\s*(?:bytes?|b|[kmgt]i?b|kilobytes?|megabytes?|gigabytes?)\b|\b(?:maximum|max)\b[^.!?\r\n]{0,30}\b(?:images?|pictures?|photos?)\b[^.!?\r\n]{0,25}\b(?:size|payload)\b|\b(?:images?|pictures?|photos?)\b[^.!?\r\n]{0,25}\b(?:size|payload|file size)\b[^.!?\r\n]{0,35}\b(?:limit|max(?:imum)?)\b|\b(?:images?|pictures?|photos?)\b[^.!?\r\n]{0,25}\b(?:size|payload)\b[^.!?\r\n]{0,25}\b(?:exceed(?:s|ed)?|over)\b[^.!?\r\n]{0,25}\b\d+(?:\.\d+)?\s*(?:bytes?|b|[kmgt]i?b|kilobytes?|megabytes?|gigabytes?)\b",
    )
});

/// Whether an explicit image-size cap may be accepted by a sibling member.
pub(crate) fn image_size_limit_refused(error: &PluginError) -> bool {
    let Some(status) = error.status() else {
        return false;
    };
    let text = words_of(error.message());
    matches!(status, 400 | 413)
        && !too_long(status, &text)
        && IMAGE_SIZE_LIMIT_WORDS.is_match(&text)
}

/// The vendor's API cannot read the request's shape.
static SHAPE_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)failed to deserialize|unknown (item |content |input )?(type|variant|field|parameter)|unknown_parameter|unrecognized (request argument|field|parameter)|extra (inputs|fields) are not permitted|additional properties are not allowed|schema exceeds the maximum (nesting )?depth|schema[^"]{0,60}(?-u:\b)nesting depth(?-u:\b)|function_declarations\[[0-9]+\]\.parameters(?-u:\b)"#,
    )
});

/// A request turned away with nothing but a trace id.
static UNSAID_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?i)(^|"|\\"|: )invalid request error trace_id: [0-9a-f]{16,}(\\?"|\s*$)"#)
});

/// The vendor does not serve where the request comes from.
static REGION_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        "(?i)(?-u:\\b)user location is not supported for the api use(?-u:\\b)|unsupported_country_region_territory|country, region,? or territory not supported",
    )
});

/// The same history fails the same on every account of the backend.
static PROTECTION_WORDS: LazyLock<Regex> =
    LazyLock::new(|| re("(?i)response protection is unavailable"));

/// No zero-data-retention upstream serves the model.
static ZDR_CODED: LazyLock<Regex> =
    LazyLock::new(|| re(r#"\\?"(type|code)\\?"\s*:\s*\\?"cmd_zdr_no_providers\\?""#));

/// The vendor does not take custom tools.
static CUSTOM_TOOL_REFUSAL: LazyLock<Regex> = LazyLock::new(|| {
    re(
        "(?i)unsupported custom tool|custom tools? (?:is |are )?not (?:supported|allowed)|(?:unsupported|unknown|invalid) tool type[^\\n{}]{0,20}?['\"`]custom['\"`]|tool type ['\"`]custom['\"`] (?:is )?(?:not supported|unsupported)",
    )
});

/// A firewall's block page rather than the vendor's API answering.
static EDGE_BLOCKED: LazyLock<Regex> = LazyLock::new(|| {
    re(
        "(?i)request has been blocked|errors\\.aliyun\\.com|you have been blocked|used cloudflare to restrict access|error code: 10(0[5-9]|1[0-2]|20)(?-u:\\b)",
    )
});

/// A firewall block, already said in plain words.
const BLOCKED_HINT: &str = "the provider's network firewall blocked requests from this IP; wait a while, or switch to another network or proxy";

/// A vendor usage-policy code.
static POLICY_CODE: LazyLock<Regex> = LazyLock::new(|| re("^[a-z]+_policy$"));

/// A provider's input, output, image, or video sensitive-content code.
static SENSITIVE_CODE: LazyLock<Regex> = LazyLock::new(|| re("SensitiveContentDetected$"));

/// Words that hold a prompt to a usage policy.
static FLAGGED_WORDS: LazyLock<Regex> = LazyLock::new(|| re("(?i)flagged|usage polic"));

/// Safety-filter codes that refuse the request, not the account.
const FILTER_CODES: &[&str] = &[
    "refusal",
    "content_filter",
    "content_policy_violation",
    "content_policy_rejected",
    "sensitive",
    "data_inspection_failed",
    "DataInspectionFailed",
    "SAFETY",
    "PROHIBITED_CONTENT",
    "BLOCKLIST",
    "SPII",
    "IMAGE_SAFETY",
];

/// A refusal's whole message when no code comes with it.
const HIGH_RISK_REFUSAL: &str = "The request was rejected because it was considered high risk";

/// The model is served on another API of this vendor. The last two phrases
/// say the model is not served on Chat, and to use Responses instead.
const WRONG_ENDPOINT: &[&str] = &[
    "not a chat model",
    "not supported in the v1/chat/completions",
    "not supported in /v1/chat/completions",
    "not supported in the v1/responses",
    "not supported in /v1/responses",
    "only supported in v1/responses",
    "only supported in /v1/responses",
    "use v1/completions",
    "use /v1/completions",
    "use v1/responses",
    "use /v1/responses",
    "use v1/chat/completions",
    "use /v1/chat/completions",
    "not accessible via the",
    "unsupported_api_for_model",
    "no model endpoints available given user constraints",
    "is not supported for format",
    "does not support this protocol",
    "requires responses",
    "\u{4e0d}\u{652f}\u{6301} /v1/chat/completions \u{63a5}\u{53e3}",
    "\u{6539}\u{7528} /v1/responses",
];

/// Whether `error`, before any byte reached the client, may go to the next
/// member (`reference: internal/gateway/fallback.go:1487-1517`). A transport
/// failure answers as a 502 does; overflow is ruled out before the status.
pub(crate) fn allows(error: &PluginError, connect_errors: bool, statuses: &BTreeSet<u16>) -> bool {
    match error.kind() {
        PluginErrorKind::Connect
        | PluginErrorKind::Timeout
        | PluginErrorKind::Transport
        | PluginErrorKind::Interrupted => return connect_errors,
        PluginErrorKind::Status | PluginErrorKind::Quota => {}
        _ => return false,
    }
    let Some(status) = error.status() else {
        return false;
    };
    // The plugin already decided this account was restricted, or that a 400
    // should still move on as an ordinary failure. Other accounts of the
    // provider are still asked. The router does not match the sentences.
    if error.is_account_restricted() || error.is_ordinary_failure() {
        return true;
    }
    let text = words_of(error.message());
    if overflowed(status, &text) {
        return false;
    }
    if status == 451
        || image_size_limit_refused(error)
        || safety_refused(error)
        || statuses.contains(&status)
        || api_refused(status, &text)
        || model_retired(status, error.message(), &text)
        || status >= 400 && edge_blocked(&text)
        || error.is_credit() && (400..500).contains(&status)
    {
        return true;
    }
    matches!(status, 400 | 422)
        && (QUOTA_WORDS.is_match(&text)
            || UNSERVED_WORDS.is_match(&text)
            || REFUSED_WORDS.is_match(&text)
            || SHAPE_WORDS.is_match(&text)
            || upstream_shape_refusal(&text)
            || UNSAID_WORDS.is_match(&text)
            || REGION_WORDS.is_match(&text)
            || wrong_endpoint(status, &text)
            || reasoning_back_refused(error.message()))
}

/// Whether the request was too long for this member's model, said by the
/// vendor (an overflow, or a 413 byte cap). Another member, not known to be
/// too small, may still hold it; nobody rests.
pub(crate) fn outgrown(error: &PluginError) -> bool {
    error
        .status()
        .is_some_and(|status| status == 413 || overflowed(status, &words_of(error.message())))
}

/// Whether a safety filter refused the request rather than the account.
pub(crate) fn safety_refused(error: &PluginError) -> bool {
    legal_refused(error) || policy_refusal(error.message())
}

fn legal_refused(error: &PluginError) -> bool {
    error.status() == Some(451) && !region_refused(error)
}

/// Whether the vendor refused the request's content. An allowance failure is
/// not a refusal: those members can still be the reason a too-small member is
/// asked last.
pub(crate) fn content_refused(error: &PluginError) -> bool {
    let message = error.message();
    skips_provider(error) || REFUSED_WORDS.is_match(message) || safety_refused(error)
}

/// Whether `error` says the vendor refuses the request's content on every
/// account of its provider, so none of them is asked it again
/// (`reference: internal/gateway/fallback.go:1425`). A plugin-marked account
/// restriction does not: that provider's other accounts are still asked.
pub(crate) fn skips_provider(error: &PluginError) -> bool {
    // The plugin already decided this account was restricted. Other accounts
    // of the provider are still asked, even when the text also matches the
    // protection words. The router does not match the sentences.
    if error.is_account_restricted() {
        return false;
    }
    error
        .status()
        .is_some_and(|status| status >= 400 && PROTECTION_WORDS.is_match(error.message()))
}

/// Whether the vendor refused the request for where it came from.
pub(crate) fn region_refused(error: &PluginError) -> bool {
    error
        .status()
        .is_some_and(|status| status >= 400 && REGION_WORDS.is_match(&words_of(error.message())))
}

/// Agent-facing text beside a regional model refusal (`reference:
/// internal/gateway/fallback.go:regionNote`), without naming a vendor.
#[must_use]
pub fn region_agent_note(model: &str) -> String {
    format!(
        "The vendor doesn't serve {model} to requests from the region this one left from: a regional restriction on the model, not on the account, so no account rests for it and the provider's other models may still answer. Use another provider for {model}, or give the provider a proxy in a region the vendor serves (its Proxy setting)"
    )
}

/// Appends [`region_agent_note`] when `error` is a regional refusal.
#[must_use]
pub fn with_region_agent_note(error: PluginError, model: &str) -> PluginError {
    if !region_refused(&error) {
        return error;
    }
    let message = format!("{} — {}", error.message(), region_agent_note(model));
    error.with_message(message)
}

/// Whether `error` is a request this vendor's API cannot read, which another
/// vendor may, so the next member is asked whatever `failover.statuses` says
/// (`reference: internal/gateway/gateway.go:3542`).
pub(crate) fn asks_next(error: &PluginError) -> bool {
    error
        .status()
        .is_some_and(|status| shape_refused(status, error.message()))
}

/// Whether a failure rests the member. A reply that broke off after it began
/// rests only for the vendor's faults (`reference:
/// internal/gateway/fallback.go:1525-1527`); before a byte, a request the
/// vendor could not read, one too long for it, or one it refused for its
/// content rests nobody either (`reference: internal/gateway/gateway.go:3475-3600`).
pub(crate) fn rests(error: &PluginError) -> bool {
    let message = error.message();
    if error
        .status()
        .is_some_and(|status| status == 451 || api_refused(status, message))
        || too_long(400, message)
        || image_size_limit_refused(error)
        || REFUSED_WORDS.is_match(message)
        || PROTECTION_WORDS.is_match(message)
        || safety_refused(error)
        || message.contains(EMPTY_REPLY)
        || region_refused(error)
    {
        return false;
    }
    error
        .status()
        .is_none_or(|status| status != 413 && !shape_refused(status, message) && !outgrown(error))
}

/// Whether a refusal says only the requested model's pooled credentials
/// cooled. The caller scopes it to the model only when the refusal is a rate
/// limit, exhausted quota, or credit refusal (`reference:
/// internal/gateway/routing.go:1475-1477`, `modelCooledDown`); a bare
/// `model_cooldown` code without the sentence rests the member.
pub(crate) fn model_cooling(error: &PluginError) -> bool {
    MODEL_COOLING.is_match(&words_of(error.message()))
}

/// Whether the member does not serve this model, rather than being out of
/// quota or refused for the request's content (`reference:
/// internal/gateway/fallback.go:1281-1299`).
pub(crate) fn model_unserved(error: &PluginError) -> bool {
    let Some(status) = error.status() else {
        return false;
    };
    if !matches!(status, 400 | 403 | 404 | 422) {
        return false;
    }
    let text = words_of(error.message());
    UNSERVED_WORDS.is_match(&text)
        && !QUOTA_WORDS.is_match(&text)
        && !REFUSED_WORDS.is_match(&text)
        && !ZDR_CODED.is_match(&text)
}

/// Tells a vague failure as the request being too long for the model, when
/// the request's estimate is past `window` by the margin (`reference:
/// internal/gateway/fallback.go:1533-1575`). The returned error does not cool.
pub(crate) fn too_long_unsaid(
    error: &PluginError,
    tokens: u64,
    window: Option<u64>,
    model: &str,
    provider: &str,
) -> Option<PluginError> {
    if error.is_account_restricted() || error.is_ordinary_failure() {
        return None;
    }
    let status = error.status()?;
    if !matches!(status, 400 | 413 | 422 | 500 | 502 | 503 | 504) {
        return None;
    }
    let text = words_of(error.message());
    if overflowed(status, &text)
        || image_size_limit_refused(error)
        || error.is_credit()
        || error.kind() == PluginErrorKind::Quota
        || QUOTA_WORDS.is_match(&text)
        || UNSERVED_WORDS.is_match(&text)
        || REFUSED_WORDS.is_match(&text)
        || edge_blocked(&text)
        || status >= 400 && REGION_WORDS.is_match(&text)
        || matches!(status, 400 | 422) && ZDR_CODED.is_match(&text)
    {
        return None;
    }
    let window = window.filter(|window| *window > 0)?;
    #[allow(clippy::cast_precision_loss)]
    if (tokens as f64) < (window as f64) * UNSAID_MARGIN {
        return None;
    }
    let message = format!(
        "prompt is too long: about {tokens} tokens, more than {model}'s context window of {window}"
    );
    let mut said = error.message().trim().to_owned();
    if said.len() > 200 {
        let mut end = 200;
        while !said.is_char_boundary(end) {
            end -= 1;
        }
        said.truncate(end);
        said.push('\u{2026}');
    }
    let full = format!("{message} ({provider} answered {status}: {said})");
    let message = if !said.is_empty() && too_long(400, &full) {
        full
    } else {
        format!("{message} ({provider} answered {status})")
    };
    Some(PluginError::status_error(400, message).without_cooldown())
}

fn overflowed(status: u16, text: &str) -> bool {
    matches!(status, 400 | 413 | 422) && too_long(status, text)
}

/// Whether an upstream refusal should be remembered as a context overflow for
/// later ordering. Payload-too-large responses are excluded; `too_long`
/// already rejects statuses outside 4xx and 429.
pub(crate) fn context_overflow_memory(error: &PluginError) -> bool {
    error
        .status()
        .is_some_and(|status| status != 413 && too_long(status, &words_of(error.message())))
}

fn shape_refused(status: u16, message: &str) -> bool {
    let text = words_of(message);
    matches!(status, 400 | 422)
        && (SHAPE_WORDS.is_match(&text)
            || upstream_shape_refusal(&text)
            || UNSAID_WORDS.is_match(&text)
            || CUSTOM_TOOL_REFUSAL.is_match(&text)
            || wrong_endpoint(status, &text)
            || reasoning_back_refused(message))
        && !QUOTA_WORDS.is_match(&text)
        && !CREDIT_WORDS.is_match(&text)
        && !UNSERVED_WORDS.is_match(&text)
        && !REFUSED_WORDS.is_match(&text)
}

fn upstream_shape_refusal(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("upstream request failed") && lower.contains("upstream_error")
}

fn model_retired(status: u16, raw: &str, text: &str) -> bool {
    matches!(status, 400 | 404 | 410 | 422)
        && !policy_refusal(raw)
        && RETIRED_WORDS.is_match(text)
        && !QUOTA_WORDS.is_match(text)
}

fn edge_blocked(text: &str) -> bool {
    EDGE_BLOCKED.is_match(text) || text.contains(BLOCKED_HINT)
}

fn wrong_endpoint(status: u16, text: &str) -> bool {
    if !(400..500).contains(&status) {
        return false;
    }
    let lower = text.to_lowercase();
    WRONG_ENDPOINT.iter().any(|phrase| lower.contains(phrase)) || api_refused(status, text)
}

fn reasoning_back_refused(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    if lower.contains("must be passed back")
        && (lower.contains("content[].thinking") || lower.contains("reasoning_content"))
    {
        return true;
    }
    if !lower.contains("reasoning_content") {
        return false;
    }
    if lower.contains("missing required parameter")
        && (lower.contains("'messages'") || lower.contains("\"messages\""))
    {
        return false;
    }
    if lower.contains("missing") && lower.contains("reasoning_content") {
        return true;
    }
    if lower.contains("required") && lower.contains("reasoning_content") {
        return true;
    }
    if let Some(at) = lower.find("reasoning_content") {
        let window = &lower[at..lower.len().min(at + 80)];
        if window.contains("is missing")
            || window.contains("is required")
            || window.contains("must be passed")
            || window.contains("must be provided")
            || window.contains("must be included")
        {
            return true;
        }
    }
    false
}

static REMOTE_REFUSAL: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?:^|\n)[a-z][a-z0-9_-]*: [^\n]* refused this request \(safety filter: [^)\s]+\) via ")
});

/// Whether an error body or its extracted message is the vendor's safety
/// filter refusing the request (`reference: internal/gateway/fallback.go:3381-3425`).
fn policy_refusal(raw: &str) -> bool {
    if REMOTE_REFUSAL.is_match(raw) {
        return true;
    }
    let Ok(serde_json::Value::Object(body)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    let error = match body.get("error") {
        Some(serde_json::Value::Object(error)) => error,
        _ => &body,
    };
    let field = |name: &str| error.get(name).and_then(serde_json::Value::as_str);
    let message = field("message").unwrap_or_default();
    let code = field("code")
        .filter(|code| !code.is_empty())
        .or_else(|| field("type"))
        .unwrap_or_default();
    FILTER_CODES.contains(&code)
        || POLICY_CODE.is_match(code)
        || SENSITIVE_CODE.is_match(code)
        || code == "1301" && message.contains("\u{654f}\u{611f}")
        || code == "invalid_prompt" && FLAGGED_WORDS.is_match(message)
        || message.trim() == HIGH_RISK_REFUSAL
        || REMOTE_REFUSAL.is_match(message)
}

/// Tells an exhausted legal refusal not already worded as a policy refusal
/// as this gateway's own safety refusal.
pub(crate) fn refusal_told(error: PluginError, model: &str, upstream: &str) -> PluginError {
    if !legal_refused(&error) || policy_refusal(error.message()) {
        return error;
    }
    let billed = error.billed().cloned();
    let mut said = error_message(error.message())
        .unwrap_or_else(|| error.message().trim().to_owned())
        .trim()
        .to_owned();
    if said.is_empty() {
        said = "Unavailable For Legal Reasons".to_owned();
    }
    if said.len() > 1000 {
        let mut end = 1000;
        while !said.is_char_boundary(end) {
            end -= 1;
        }
        said.truncate(end);
        said.push_str("...");
    }
    let message = format!(
        "{said} (HTTP 451)\nhofund: {model} refused this request (safety filter: 451) via {upstream}"
    );
    let mut told = PluginError::status_error(400, message).without_cooldown();
    if let Some(billed) = billed {
        told = told.with_billed(billed);
    }
    told
}

fn error_message(raw: &str) -> Option<String> {
    let serde_json::Value::Object(body) = serde_json::from_str(raw).ok()? else {
        return None;
    };
    let error = match body.get("error") {
        Some(serde_json::Value::Object(error)) => error,
        _ => &body,
    };
    error
        .get("message")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn none() -> BTreeSet<u16> {
        BTreeSet::new()
    }

    #[test]
    fn r4_71_region_refusal_does_not_rest_the_member() {
        let error =
            PluginError::status_error(400, "User location is not supported for the API use.");
        assert!(!rests(&error));
        assert!(region_refused(&error));
        let noted = with_region_agent_note(error, "demo");
        assert!(
            noted
                .message()
                .contains("regional restriction on the model")
        );
    }

    #[test]
    fn r4_region_note_keeps_retry_after() {
        let error =
            PluginError::status_error(400, "User location is not supported for the API use.")
                .with_retry_after(Duration::from_secs(20));
        let noted = with_region_agent_note(error, "demo");
        assert_eq!(noted.retry_after(), Some(Duration::from_secs(20)));
    }

    #[test]
    fn d32_4_upstream_request_failed_on_400_is_shape_and_failover() {
        let body = r#"{"error":{"message":"Upstream request failed","type":"upstream_error","code":"bad_response_status_code"}}"#;
        let error = PluginError::status_error(400, body);
        assert!(asks_next(&error));
        assert!(allows(&error, false, &none()));
        assert!(!rests(&error));
    }

    #[test]
    fn d250_api_refusal_fails_over_without_a_listed_status_and_rests_nobody() {
        let message = r#"{"type":"error","error":{"type":"permission_error","message":"This group does not allow /v1/messages dispatch"}}"#;
        let error = PluginError::status_error(403, message);
        assert!(allows(&error, false, &none()));
        assert!(!rests(&error));
        let other = PluginError::status_error(403, "the key is not permitted");
        assert!(!allows(&other, false, &none()));
        assert!(rests(&other));
    }

    #[test]
    fn d32_5_upstream_request_failed_on_401_is_not_shape() {
        let body = r#"{"error":{"message":"Upstream request failed","type":"upstream_error"}}"#;
        let error = PluginError::status_error(401, body);
        assert!(!asks_next(&error));
    }

    #[test]
    fn d32_6_insufficient_quota_stays_quota_not_shape() {
        let error = PluginError::status_error(
            400,
            r#"{"error":{"message":"Upstream request failed insufficient_quota","type":"upstream_error"}}"#,
        );
        assert!(!asks_next(&error));
        assert!(allows(&error, false, &none()));
    }

    #[test]
    fn d32_7_upstream_request_failed_alone_is_not_shape() {
        let error = PluginError::status_error(400, "Upstream request failed");
        assert!(!asks_next(&error));
        assert!(!allows(&error, false, &none()));
    }

    #[test]
    fn d32_8_upstream_error_type_alone_is_not_shape() {
        let error = PluginError::status_error(
            400,
            r#"{"error":{"message":"bad gateway","type":"upstream_error"}}"#,
        );
        assert!(!asks_next(&error));
        assert!(!allows(&error, false, &none()));
    }

    #[test]
    fn d65_7_missing_reasoning_content_failsover_as_shape() {
        let error = PluginError::status_error(
            400,
            r#"Missing required parameter: 'messages[1].reasoning_content'"#,
        );
        assert!(asks_next(&error));
        assert!(allows(&error, false, &none()));
    }

    #[test]
    fn d65_8_missing_messages_parameter_is_not_shape() {
        let error = PluginError::status_error(400, "Missing required parameter: 'messages'");
        assert!(!asks_next(&error));
    }

    #[test]
    fn body_word_classes_fail_over_without_a_listed_status() {
        for (status, message) in [
            (400, "Unknown parameter: tools"),
            (400, "Unrecognized request argument supplied: foo"),
            (422, "invalid request error trace_id: 0123456789abcdef01"),
            (
                400,
                "This model is only supported in v1/responses and not in v1/chat/completions.",
            ),
        ] {
            let error = PluginError::status_error(status, message);
            assert!(allows(&error, false, &none()), "{status} {message}");
        }
        let overflow = PluginError::status_error(400, "prompt is too long: 300 tokens");
        assert!(!allows(&overflow, false, &[400].into_iter().collect()));
    }

    #[test]
    fn d24_unserved_wordings_rest_the_model_and_are_no_shape() {
        for message in [
            r#"{"error":{"message":"Model id : lab/demo-flash , has no provider supported"}}"#,
            r#"Router: {"error":{"message":"Model id : lab/demo-flash , has no provider supported","type":"invalid_request_error"}}"#,
            r#"{"error":{"code":"DeploymentNotFound","message":"The API deployment for this resource does not exist."}}"#,
            r#"{"error":{"code":"deployment_not_found","message":"gone"}}"#,
            r#"{"error":{"message":"The API deployment for this resource does not exist."}}"#,
            r#"{"error":{"message":"Deployment not found for ModelName: demo-4o"}}"#,
            r#"{"error":{"message":"The model demo-x does not exist","code":"model_not_found"}}"#,
        ] {
            let error = PluginError::status_error(400, message);
            assert!(allows(&error, false, &none()), "{message}");
            assert!(!asks_next(&error), "{message}");
            assert!(model_unserved(&error), "{message}");
        }
        for message in [
            r#"{"error":{"message":"Invalid parameter: messages.3.content"}}"#,
            r#"{"error":{"message":"messages: field required"}}"#,
        ] {
            let error = PluginError::status_error(400, message);
            assert!(!allows(&error, false, &none()), "{message}");
            assert!(!model_unserved(&error), "{message}");
        }
    }

    #[test]
    fn a_custom_tool_refusal_asks_the_next_member() {
        let error = PluginError::status_error(400, "custom tools are not allowed");
        assert!(asks_next(&error));
        assert!(!allows(&error, false, &none()));
    }

    fn unsaid(status: u16, message: &str, tokens: u64) -> Option<PluginError> {
        too_long_unsaid(
            &PluginError::status_error(status, message),
            tokens,
            Some(100),
            "demo",
            "primary",
        )
    }

    #[test]
    fn d38_13_only_worded_4xx_overflows_other_than_413_are_remembered() {
        let worded = "prompt is too long";
        for (status, message, remembered) in [
            (400, worded, true),
            (422, worded, true),
            (413, worded, false),
            (429, worded, false),
            (500, worded, false),
            (400, "invalid tool schema", false),
        ] {
            assert_eq!(
                super::context_overflow_memory(&PluginError::status_error(status, message)),
                remembered,
                "{status} {message}"
            );
        }
        assert!(!super::context_overflow_memory(&PluginError::transport(
            worded
        )));
    }

    #[test]
    fn too_long_unsaid_needs_the_whole_margin() {
        assert!(unsaid(502, "capacity issues", 119).is_none());
        assert!(unsaid(502, "capacity issues", 110).is_none());
        assert!(unsaid(502, "capacity issues", 120).is_some());
        assert!(unsaid(504, "gateway timeout", 120).is_some());
        assert!(unsaid(501, "not implemented", 120).is_none());
    }

    #[test]
    fn too_long_unsaid_leaves_a_failure_that_says_its_cause() {
        for message in [
            "You exceeded your current quota, please check your plan",
            "unapproved channel",
            "User location is not supported for the API use.",
            "prompt is too long: 300 tokens > 200 maximum",
        ] {
            assert!(unsaid(400, message, 1000).is_none(), "{message}");
        }
    }

    #[test]
    fn too_long_unsaid_cuts_the_vendor_text() {
        let said = format!("prompt is too long {}", "x".repeat(300));
        let error = unsaid(502, &said, 1000).expect("inferred");
        let quoted = error
            .message()
            .split("answered 502: ")
            .nth(1)
            .expect("quoted");
        assert_eq!(quoted.chars().count(), 202);
        assert!(quoted.ends_with("\u{2026})"));
    }

    #[test]
    fn v4_google_schema_400_failover_classification() {
        let schema = r#"{"error":{"code":400,"message":"* GenerateContentRequest.tools[0].function_declarations[17].parameters.properties[batch].items: missing field.\n* GenerateContentRequest.tools[0].function_declarations[18].parameters.properties[items].items: missing field.\n","status":"INVALID_ARGUMENT"}}"#;
        let error = PluginError::status_error(400, schema);
        assert!(allows(&error, false, &none()));
        assert!(asks_next(&error));
        assert!(!rests(&error));
        let name = PluginError::status_error(
            400,
            r#"{"error":{"code":400,"message":"* GenerateContentRequest.tools[0].function_declarations[2].name: Invalid function name.","status":"INVALID_ARGUMENT"}}"#,
        );
        assert!(!asks_next(&name));
        let contents = PluginError::status_error(
            400,
            r#"{"error":{"code":400,"message":"* GenerateContentRequest.contents: contents is not specified\n","status":"INVALID_ARGUMENT"}}"#,
        );
        assert!(!asks_next(&contents));
        let server = PluginError::status_error(500, schema);
        assert!(!asks_next(&server));
    }

    #[test]
    fn b9_sensitive_refusals_do_not_rest_the_member() {
        for body in [
            r#"{"error":{"code":"1301","message":"\u654f\u611f content"}}"#,
            r#"{"error":{"code":"data_inspection_failed"}}"#,
            r#"{"code":"DataInspectionFailed"}"#,
            r#"{"error":{"code":"OutputTextSensitiveContentDetected"}}"#,
        ] {
            let error = PluginError::status_error(400, body);
            assert!(policy_refusal(body), "{body}");
            assert!(!rests(&error), "{body}");
        }
        assert!(!policy_refusal(
            r#"{"error":{"code":"1301","message":"rate limited"}}"#
        ));
    }

    #[test]
    fn d274_legal_refusals_fail_over_and_rest_nobody() {
        for body in [
            "",
            "Unavailable For Legal Reasons",
            r#"{"error":{"message":"The request was blocked.","type":"invalid_request_error"}}"#,
            r#"{"error":{"type":"censorship_blocked","message":"The content was blocked."}}"#,
        ] {
            let error = PluginError::status_error(451, body);
            assert!(allows(&error, false, &none()), "{body}");
            assert!(content_refused(&error), "{body}");
            assert!(!rests(&error), "{body}");
        }
    }

    #[test]
    fn d274_regional_legal_refusal_is_not_a_content_refusal() {
        let error = PluginError::status_error(
            451,
            r#"{"error":{"code":"unsupported_country_region_territory","message":"Country, region, or territory not supported"}}"#,
        );
        assert!(allows(&error, false, &none()));
        assert!(!content_refused(&error));
        assert!(!rests(&error));
    }

    #[test]
    fn d274_remote_gateway_refusal_is_an_error_not_answer_text() {
        let body = r#"{"error":{"code":null,"message":"first: The request was blocked. (HTTP 451)\ngateway: m refused this request (safety filter: 451) via first","type":"invalid_request_error"}}"#;
        let error = PluginError::status_error(400, body);
        assert!(policy_refusal(body));
        assert!(allows(&error, false, &none()));
        assert!(content_refused(&error));
        assert!(!rests(&error));
        assert!(!policy_refusal(
            r#"{"choices":[{"message":{"content":"gateway: m refused this request (safety filter: 451) via first"}}]}"#
        ));
    }

    #[test]
    fn d274_r1_extracted_remote_refusal_text_is_recognized() {
        let text = "first: The request was blocked. (HTTP 451)\ngateway: m refused this request (safety filter: 451) via first";
        let error = PluginError::status_error(400, text);
        assert!(policy_refusal(text));
        assert!(allows(&error, false, &none()));
        assert!(content_refused(&error));
        assert!(!rests(&error));
        assert!(!policy_refusal(
            r#"{"choices":[{"message":{"content":"gateway: m refused this request (safety filter: 451) via first"}}]}"#
        ));
    }

    #[test]
    fn d274_r1_recognized_legal_policy_refusal_is_not_rewritten() {
        let body = r#"{"error":{"code":"content_filter","message":"The request was blocked."}}"#;
        let error = PluginError::status_error(451, body);
        let told = refusal_told(error, "demo", "first");
        assert_eq!(told.status(), Some(451));
        assert_eq!(told.message(), body);
    }

    #[test]
    fn d306_image_size_refusal_retry_classification() {
        for (status, body) in [
            (
                400,
                r#"{"error":{"message":"model rejects images larger than 1048576 bytes"}}"#,
            ),
            (413, r#"{"error":{"message":"Maximum image size is 1 MB"}}"#),
            (400, r#"{"error":{"message":"Image size exceeds 2 MiB"}}"#),
        ] {
            let error = PluginError::status_error(status, body);
            assert!(image_size_limit_refused(&error), "{status} {body}");
            assert!(allows(&error, false, &none()), "{status} {body}");
            assert!(!rests(&error), "{status} {body}");
            assert!(
                too_long_unsaid(&error, 2_000, Some(1_000), "demo", "first").is_none(),
                "{status} {body}"
            );
        }

        for (status, body) in [
            (400, "messages: field required"),
            (400, "unsupported image format"),
            (
                400,
                "unsupported image format. Request exceeds the maximum size",
            ),
            (400, "Maximum images per request is 4"),
            (400, "images exceed maximum count of 4"),
            (400, "images exceeded request rate limit"),
            (
                413,
                "Image size is 2 MiB. Request exceeds the model context length",
            ),
            (413, "Request exceeds the maximum size"),
            (413, "request exceeds the model context length"),
            (401, "images larger than 1048576 bytes"),
            (403, "images larger than 1048576 bytes"),
            (429, "images larger than 1048576 bytes"),
            (422, "images larger than 1048576 bytes"),
        ] {
            let error = PluginError::status_error(status, body);
            assert!(!image_size_limit_refused(&error), "{status} {body}");
        }

        let rate = PluginError::status_error(400, "images exceeded request rate limit");
        assert!(allows(&rate, false, &none()));
        for body in [
            "messages: field required",
            "unsupported image format",
            "Maximum images per request is 4",
            "images exceed maximum count of 4",
        ] {
            assert!(!allows(
                &PluginError::status_error(400, body),
                false,
                &none()
            ));
        }
    }

    #[test]
    fn every_list_compiles() {
        for list in [
            &QUOTA_WORDS,
            &CREDIT_WORDS,
            &UNSERVED_WORDS,
            &RETIRED_WORDS,
            &REFUSED_WORDS,
            &SHAPE_WORDS,
            &UNSAID_WORDS,
            &REGION_WORDS,
            &PROTECTION_WORDS,
            &ZDR_CODED,
            &CUSTOM_TOOL_REFUSAL,
            &EDGE_BLOCKED,
            &POLICY_CODE,
            &SENSITIVE_CODE,
            &FLAGGED_WORDS,
            &REMOTE_REFUSAL,
        ] {
            assert!(!list.as_str().is_empty());
        }
    }

    #[test]
    fn escaped_words_are_read_decoded() {
        let body = r#"{"error":{"message":"\u4e0a\u4e0b\u6587\u8fc7\u957f"}}"#;
        assert!(words_of(body).ends_with("\n\u{4e0a}\u{4e0b}\u{6587}\u{8fc7}\u{957f}"));
        assert!(too_long(400, &words_of(body)));
        assert!(!too_long(400, body));
    }

    #[test]
    fn a_rate_limit_counted_in_tokens_is_not_an_overflow() {
        assert!(!too_long(400, "Too many tokens, please wait"));
        assert!(!too_long(400, "context exceeded: 90000 tokens per minute"));
        assert!(too_long(
            400,
            "This model's maximum context length is 8192 tokens"
        ));
        assert!(!too_long(
            400,
            "max_tokens is too large: exceeds the context"
        ));
        assert!(!too_long(429, "prompt is too long"));
    }

    #[test]
    fn overloaded_wording_beside_context_is_not_an_overflow() {
        assert!(!too_long(400, "server overloaded; context saved"));
    }

    #[test]
    fn a_safety_refusal_is_not_a_retired_model() {
        let body = r#"{"error":{"code":"content_filter","message":"the model is deprecated"}}"#;
        assert!(!model_retired(400, body, body));
        assert!(model_retired(
            410,
            "Model exo has been deprecated.",
            "Model exo has been deprecated."
        ));
    }

    #[test]
    fn an_edge_block_code_needs_a_boundary() {
        assert!(edge_blocked("error code: 1020"));
        assert!(!edge_blocked("error code: 10200"));
        assert!(!edge_blocked("error code: 1004"));
    }
}
