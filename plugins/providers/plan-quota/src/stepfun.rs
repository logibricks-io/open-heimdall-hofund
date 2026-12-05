use std::time::{Duration, SystemTime};

use hofund_plugin_api::{HostContext, PlanCard, PlanQuery, PlanWindow, PluginError, SecretString};
use hofund_plugin_sdk::json::Value;
use hofund_plugin_sdk::oauth::unverified_claims;

use crate::{Reader, fetch, json_body, number, time_value, vendor_error, vendor_said};

const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;
const USAGE_PATH: &str = "/step_plan/v1/usage";
const RATE_PATH: &str = "/api/step.openapi.devcenter.Dashboard/QueryStepPlanRateLimit";
const STATUS_PATH: &str = "/api/step.openapi.devcenter.Dashboard/GetStepPlanStatus";
const REFRESH_PATH: &str = "/passport/proto.api.passport.v1.PassportService/RefreshToken";

#[derive(Clone)]
pub(crate) struct Session {
    access: String,
    refresh: String,
    web_id: String,
    account: String,
}

struct KeyUsage {
    plan: String,
    until: Option<SystemTime>,
    windows: Vec<PlanWindow>,
    partial: bool,
    no_plan: bool,
}

pub(crate) async fn read(
    reader: &Reader,
    query: &PlanQuery,
    host: &HostContext,
    platform: &str,
    app: &str,
) -> Result<Vec<PlanCard>, PluginError> {
    let key_usage_url = key_usage_url(query);
    if key_usage_url.is_none()
        && query
            .provider_bases()
            .iter()
            .any(|base| base.contains("/step_plan"))
    {
        return Ok(Vec::new());
    }
    if let Some(url) = key_usage_url {
        let result = read_key_usage(query, host, &url).await;
        let can_fallback = !query.session_token().trim().is_empty() && !query.has_shared_plan();
        match result {
            Ok(usage) if !usage.partial || !can_fallback => return key_cards(query, usage),
            Err(error) if !can_fallback => {
                if matches!(error.status(), Some(404 | 405)) {
                    let message = if query.session_token().trim().is_empty() {
                        "StepFun didn't tell this key its Step Plan: sign in to StepFun in the provider's settings"
                    } else {
                        "StepFun didn't tell this key its Step Plan"
                    };
                    return Err(PluginError::status_error(
                        error.status().unwrap_or(404),
                        message,
                    ));
                }
                return Err(error);
            }
            _ if can_fallback => return read_session(reader, query, host, platform, app).await,
            _ => unreachable!(),
        }
    }
    read_session(reader, query, host, platform, app).await
}

fn key_usage_url(query: &PlanQuery) -> Option<String> {
    if query.api_key().is_empty() {
        return None;
    }
    query
        .bases()
        .iter()
        .find(|base| base.contains("/step_plan"))
        .map(|base| format!("{}{USAGE_PATH}", crate::origin(base)))
}

async fn read_key_usage(
    query: &PlanQuery,
    host: &HostContext,
    url: &str,
) -> Result<KeyUsage, PluginError> {
    let call = hofund_plugin_sdk::Call::get(url)
        .header("accept", "application/json")
        .sensitive_header("authorization", format!("Bearer {}", query.api_key()));
    let (status, body) = fetch(host, call).await?;
    if status == 401 {
        return Err(PluginError::auth(format!(
            "StepFun didn't take this key ({}): it was deleted, or is mistyped; paste a current one in the provider's settings",
            vendor_said(status, &body)
        )));
    }
    if status >= 300 {
        return Err(vendor_error(status, &body));
    }
    parse_key_usage(&body)
}

fn key_cards(query: &PlanQuery, usage: KeyUsage) -> Result<Vec<PlanCard>, PluginError> {
    if usage.no_plan {
        if query.has_sibling_keys() {
            return Ok(Vec::new());
        }
        return Ok(vec![
            PlanCard::new("").with_error("this StepFun account has no Step Plan"),
        ]);
    }
    let plan = if usage.plan.is_empty() {
        "Step Plan".to_owned()
    } else {
        usage.plan
    };
    let mut card = PlanCard::new(plan).with_windows(usage.windows);
    if let Some(at) = usage.until {
        card = card.with_term(at, "");
    }
    Ok(vec![card])
}

fn parse_key_usage(body: &[u8]) -> Result<KeyUsage, PluginError> {
    let value = json_body(body)?;
    let plan = value
        .pointer("/plan/name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let until = time_value(value.pointer("/plan/subscription/expires_at_ms"));
    let quota = value.get("quota").unwrap_or(&Value::Null);
    let allowed = quota.get("allowed").and_then(Value::as_bool) != Some(false);
    let reason = quota
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let mut windows = Vec::new();
    let mut partial = false;
    if let Some(listed) = quota.get("windows").and_then(Value::as_array) {
        for window in listed {
            if let Some(window) = read_key_window(window, allowed) {
                windows.push(window);
            } else {
                partial = true;
            }
        }
    }

    let mut total = 0.0;
    let mut left = 0.0;
    let mut reset = None;
    let mut runs_out_at = None;
    let mut runs_out = 0.0;
    let mut read_bucket = false;
    if let Some(buckets) = quota.get("credit_buckets").and_then(Value::as_array) {
        for bucket in buckets {
            let mut bucket_total = number(bucket.get("total"));
            let mut remaining = number(bucket.get("remaining"));
            if bucket_total.is_none() || remaining.is_none() {
                let Some(used) = number(bucket.get("used_percent")) else {
                    continue;
                };
                bucket_total = Some(100.0);
                remaining = Some(100.0 - used.clamp(0.0, 100.0));
            }
            let bucket_total = bucket_total.unwrap_or(0.0);
            let remaining = remaining.unwrap_or(0.0).clamp(0.0, bucket_total.max(0.0));
            read_bucket = true;
            total += bucket_total;
            left += remaining;
            if let Some(at) = time_value(bucket.get("resets_at_ms"))
                && (bucket.get("type").and_then(Value::as_str) == Some("subscription")
                    || reset.is_none())
            {
                reset = Some(at);
            }
            if remaining > 0.0
                && let Some(at) = time_value(bucket.get("expires_at_ms"))
            {
                if runs_out_at.is_none_or(|current| at < current) {
                    runs_out_at = Some(at);
                    runs_out = remaining;
                } else if runs_out_at == Some(at) {
                    runs_out += remaining;
                }
            }
        }
    }
    if read_bucket {
        let used = if total > 0.0 {
            (total - left) / total * 100.0
        } else {
            100.0
        };
        let expires = runs_out_at.filter(|at| reset.is_none_or(|reset| *at < reset));
        windows.push(
            PlanWindow::new("Credits", if allowed { used } else { 100.0 })
                .with_count(total - left, total, "credits")
                .with_optional_reset(reset)
                .with_runs_out(expires, expires.map(|_| runs_out)),
        );
    }
    let no_plan = windows.is_empty()
        && (value.pointer("/plan/family").and_then(Value::as_str) == Some("none")
            || reason == "no_active_subscription");
    if !allowed && windows.is_empty() && !no_plan {
        return Err(PluginError::decode(format!(
            "StepFun refuses calls on this Step Plan now: {}",
            if reason.is_empty() {
                "no reason given"
            } else {
                reason
            }
        )));
    }
    Ok(KeyUsage {
        plan,
        until,
        windows,
        partial,
        no_plan,
    })
}

fn read_key_window(value: &Value, allowed: bool) -> Option<PlanWindow> {
    let used = if let Some(used) = number(value.get("used_percent")) {
        used.clamp(0.0, 100.0)
    } else {
        let total = number(value.get("total"))?;
        let remaining = number(value.get("remaining"))?;
        if total <= 0.0 {
            return None;
        }
        ((total - remaining) / total * 100.0).clamp(0.0, 100.0)
    };
    let mut name = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if let Some(named) = value.get("name").and_then(Value::as_str)
        && !named.is_empty()
    {
        name = named.to_owned();
    }
    let normalized = name.to_lowercase().replace(['-', ' '], "_");
    let (name, mut span) = if normalized.contains("five_hour")
        || normalized.contains("5_hour")
        || normalized == "5h"
    {
        ("5 hours".to_owned(), Some(Duration::from_secs(5 * HOUR)))
    } else if normalized.contains("week") || normalized == "7d" {
        ("7 days".to_owned(), Some(Duration::from_secs(7 * DAY)))
    } else {
        (
            if name.trim().is_empty() {
                "Window".to_owned()
            } else {
                name.trim().to_owned()
            },
            None,
        )
    };
    if span.is_none() {
        for (field, unit) in [
            ("window_ms", 0.001),
            ("duration_ms", 0.001),
            ("window_seconds", 1.0),
            ("duration_seconds", 1.0),
        ] {
            if let Some(seconds) = number(value.get(field)).filter(|seconds| *seconds > 0.0) {
                span = Duration::try_from_secs_f64(seconds * unit).ok();
                break;
            }
        }
    }
    let mut window = PlanWindow::new(name, if allowed { used } else { 100.0 })
        .with_optional_reset(time_value(value.get("resets_at_ms")));
    if let Some(span) = span {
        window = window.with_span(span);
    }
    Some(window)
}

async fn read_session(
    reader: &Reader,
    query: &PlanQuery,
    host: &HostContext,
    platform: &str,
    app: &str,
) -> Result<Vec<PlanCard>, PluginError> {
    ensure_session(reader, query)?;
    let rate = step_ask(reader, query, host, platform, app, RATE_PATH).await?;
    let value = json_body(&rate)?;
    let windows = read_rate(&value);
    let mut plan = String::new();
    let mut until = None;
    let mut renew = String::new();
    if let Ok(status) = step_ask(reader, query, host, platform, app, STATUS_PATH).await
        && let Ok(value) = json_body(&status)
        && let Some(subscription) = value.get("subscription")
    {
        plan = subscription
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        until = time_value(subscription.get("expired_at"));
        renew = match subscription.get("auto_renew") {
            Some(Value::Bool(true)) => "auto".to_owned(),
            Some(Value::Bool(false)) => "off".to_owned(),
            Some(Value::String(value)) => match value.parse::<bool>() {
                Ok(true) => "auto".to_owned(),
                Ok(false) => "off".to_owned(),
                _ => String::new(),
            },
            _ => String::new(),
        };
    }
    if windows.is_empty() && plan.is_empty() {
        return Err(PluginError::decode("this StepFun account has no Step Plan"));
    }
    let mut card = PlanCard::new(if plan.is_empty() {
        "Step Plan".to_owned()
    } else {
        plan
    })
    .with_windows(windows);
    if let Some(at) = until {
        card = card.with_term(at, renew);
    }
    Ok(vec![card])
}

fn ensure_session(reader: &Reader, query: &PlanQuery) -> Result<(), PluginError> {
    let mut sessions = reader
        .step_sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if sessions.contains_key(query.api_key()) {
        return Ok(());
    }
    let session = parse_session(query.session_token())?;
    sessions.insert(query.api_key().to_owned(), session);
    Ok(())
}

fn parse_session(text: &str) -> Result<Session, PluginError> {
    let text = text.trim().trim_start_matches("Oasis-Token=");
    let (access, refresh, supplied_web) = if text.starts_with('{') {
        let value: Value = hofund_plugin_sdk::json::from_str(text)
            .map_err(|_| PluginError::config("the platform session is not valid JSON"))?;
        (
            value
                .get("access")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            value
                .get("refresh")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            value
                .get("webId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        )
    } else {
        let (access, refresh) = text.split_once("...").ok_or_else(|| {
            PluginError::auth("this Step Plan needs a platform session in session_token")
        })?;
        (access.to_owned(), refresh.to_owned(), String::new())
    };
    let access_claims = claims(&access)?;
    if access_claims.get("activated").and_then(Value::as_bool) != Some(true) {
        return Err(PluginError::auth("not signed in to StepFun yet"));
    }
    let account = claim_id(access_claims.get("oasis_id"))
        .ok_or_else(|| PluginError::auth("the platform session has no account"))?;
    let refresh_claims = claims(&refresh)?;
    let web_id = claim_id(refresh_claims.get("device_id")).unwrap_or(supplied_web);
    if web_id.is_empty() {
        return Err(PluginError::auth("the sign-in gave no session to keep"));
    }
    Ok(Session {
        access,
        refresh,
        web_id,
        account,
    })
}

fn claims(token: &str) -> Result<hofund_plugin_sdk::json::Map<String, Value>, PluginError> {
    unverified_claims(&SecretString::from(token.to_owned()))
        .map_err(|error| PluginError::auth(format!("the platform session is unreadable: {error}")))
}

fn claim_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) if !value.is_empty() => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn expires(token: &str) -> Option<SystemTime> {
    let claims = claims(token).ok()?;
    time_value(claims.get("exp"))
}

async fn current_session(
    reader: &Reader,
    query: &PlanQuery,
    host: &HostContext,
    platform: &str,
    app: &str,
    force: bool,
) -> Result<Session, PluginError> {
    let session = reader
        .step_sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(query.api_key())
        .cloned()
        .ok_or_else(|| {
            PluginError::auth("signed out of StepFun: sign in again in the provider's settings")
        })?;
    if !force
        && expires(&session.access).is_some_and(|expires| {
            expires.duration_since(query.now()).unwrap_or_default() > Duration::from_secs(300)
        })
    {
        return Ok(session);
    }
    let (status, body) = step_call(host, platform, app, REFRESH_PATH, &session).await?;
    if status >= 300 {
        return Err(vendor_error(status, &body));
    }
    let value = json_body(&body)?;
    let access = value
        .pointer("/accessToken/raw")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let access_claims = claims(&access)?;
    if access_claims.get("activated").and_then(Value::as_bool) != Some(true)
        || claim_id(access_claims.get("oasis_id")).as_deref() != Some(&session.account)
    {
        return Err(PluginError::auth(
            "signed out of StepFun: sign in again in the provider's settings",
        ));
    }
    let mut renewed = session.clone();
    renewed.access = access;
    if let Some(refresh) = value
        .pointer("/refreshToken/raw")
        .and_then(Value::as_str)
        .filter(|refresh| !refresh.is_empty())
    {
        renewed.refresh = refresh.to_owned();
    }
    let mut sessions = reader
        .step_sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for current in sessions.values_mut() {
        if current.refresh == session.refresh && current.account == session.account {
            *current = renewed.clone();
        }
    }
    Ok(renewed)
}

async fn step_ask(
    reader: &Reader,
    query: &PlanQuery,
    host: &HostContext,
    platform: &str,
    app: &str,
    path: &str,
) -> Result<Vec<u8>, PluginError> {
    let session = current_session(reader, query, host, platform, app, false).await?;
    let (status, body) = step_call(host, platform, app, path, &session).await?;
    if status != 401 {
        if status >= 300 {
            return Err(vendor_error(status, &body));
        }
        return Ok(body);
    }
    let session = current_session(reader, query, host, platform, app, true).await?;
    let (status, body) = step_call(host, platform, app, path, &session).await?;
    if status >= 300 {
        return Err(vendor_error(status, &body));
    }
    Ok(body)
}

async fn step_call(
    host: &HostContext,
    platform: &str,
    app: &str,
    path: &str,
    session: &Session,
) -> Result<(u16, Vec<u8>), PluginError> {
    let cookie = format!("Oasis-Token={}...{}", session.access, session.refresh);
    let call = hofund_plugin_sdk::Call::post(format!("{platform}{path}"))
        .sensitive_header("cookie", cookie)
        .header("content-type", "application/json")
        .header("connect-protocol-version", "1")
        .header("oasis-appid", app)
        .header("oasis-platform", "web")
        .header("oasis-webid", &session.web_id)
        .json(b"{}");
    fetch(host, call).await
}

fn read_rate(value: &Value) -> Vec<PlanWindow> {
    let mut out = Vec::new();
    for (name, seconds, left, reset, resetless) in [
        (
            "5 hours",
            5 * HOUR,
            "five_hour_usage_left_rate",
            "five_hour_usage_reset_time",
            false,
        ),
        (
            "7 days",
            7 * DAY,
            "weekly_usage_left_rate",
            "weekly_usage_reset_time",
            false,
        ),
    ] {
        if let Some(window) = rate_window(value, name, seconds, left, reset, resetless) {
            out.push(window);
        }
    }
    if let Some(credit) = value.get("plan_credit_rate_limit") {
        let resetless = credit
            .get("credit_buckets")
            .and_then(Value::as_array)
            .is_some_and(|buckets| !buckets.is_empty());
        if let Some(window) = rate_window(
            credit,
            "Credits",
            0,
            "subscription_credit_left_rate",
            "subscription_credit_reset_time",
            resetless,
        ) {
            out.push(window);
        }
    }
    out
}

fn rate_window(
    value: &Value,
    name: &str,
    seconds: u64,
    left_field: &str,
    reset_field: &str,
    resetless: bool,
) -> Option<PlanWindow> {
    let reset = time_value(value.get(reset_field));
    if reset.is_none() && !resetless {
        return None;
    }
    let mut left = number(value.get(left_field))?;
    if left > 1.0 {
        left /= 100.0;
    }
    let left = left.clamp(0.0, 1.0);
    let mut window = PlanWindow::new(name, (1.0 - left) * 100.0);
    if seconds > 0 {
        window = window.with_span(Duration::from_secs(seconds));
    }
    Some(window.with_optional_reset(reset))
}
