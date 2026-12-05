//! Running `claude` for one stored account.
//!
//! Each account has `<state>/accounts/<id>` (0700). Before a run the stored
//! credentials file is written there (0600); afterwards it is read back and
//! removed, so the tokens rest only in the account store. A file Claude Code
//! rotated is committed under the account lease, which is held for the run.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hofund_plugin_api::{AccountId, AccountLease, HostContext, PluginError, SpawnRequest};

use crate::COMMAND;
use crate::launcher;
use hofund_plugin_sdk::oauth::SecretObject;

use crate::creds::{self, Profile};
use crate::keychain::{self, ReadContext};

/// How long a refresh waits for another holder of the account lease.
const LEASE_WAIT: Duration = Duration::from_secs(30);

#[cfg(test)]
const WARMUP_DRAIN: Duration = Duration::from_secs(2);
#[cfg(not(test))]
const WARMUP_DRAIN: Duration = Duration::from_secs(60);

/// `<state>/accounts/<id>`. An account id is kebab case.
pub(crate) fn account_dir(host: &HostContext, account: &AccountId) -> Result<PathBuf, PluginError> {
    Ok(host
        .dirs()
        .state_dir()?
        .join("accounts")
        .join(account.as_str()))
}

/// Deletes `<state>/accounts/<id>` when an account is removed.
pub(crate) fn remove_tree(host: &HostContext, account: &AccountId) -> Result<(), PluginError> {
    let dir = account_dir(host, account)?;
    if dir.is_dir() {
        std::fs::remove_dir_all(&dir)
            .map_err(|_| PluginError::io("cannot remove the Claude account directory"))?;
    }
    Ok(())
}

pub(crate) fn run_env(blob: &SecretObject) -> Vec<(OsString, OsString)> {
    let Some(token) = crate::setup_token::token_from_blob(blob) else {
        return Vec::new();
    };
    vec![(
        OsString::from(crate::cli::OAUTH_TOKEN_VAR),
        OsString::from(token),
    )]
}

/// Asks Claude Code for the account's status, which refreshes its tokens
/// when they are due, and keeps what it wrote.
pub(crate) async fn refresh(
    host: &HostContext,
    configured: Option<&PathBuf>,
    account: &AccountId,
) -> Result<(), PluginError> {
    let lease = host.accounts().lease(account, LEASE_WAIT).await?;
    let blob = SecretObject::parse(lease.secret())?;
    if crate::setup_token::is_setup_token(&blob) {
        return Ok(());
    }
    let _run = crate::run_lock::mark(account, host)?;
    if blob.flag(creds::LAPSED) {
        return Err(PluginError::auth(creds::LAPSED_REASON));
    }
    let Some(stored) = blob.text(creds::CREDENTIALS) else {
        return Err(PluginError::auth(
            "the stored Claude Code sign-in has no credentials",
        ));
    };
    let stored = stored.to_owned();
    let profile = Profile::parse(blob.text(creds::PROFILE).unwrap_or_default());
    let command = launcher::ClaudeCommand::resolve(host, configured, COMMAND).await?;
    let dir = account_dir(host, account)?;
    creds::private_dir(&dir)?;
    let lease = ensure_config_dir_sign_in(host, &dir, lease, &blob).await?;
    let file = dir.join(creds::CREDENTIALS_FILE);
    let ran = run_command(host, &command, &dir, &file, &stored, &profile, &blob).await;
    let read_back = read_back_credentials(host, &dir).await;
    let _ = std::fs::remove_file(&file);
    let read_back = read_back?;
    let status = ran?;
    if crate::creds::logged_in_says_no(status.as_ref()) {
        let lapsed = blob.with_flag(creds::LAPSED, true);
        lease.commit(None, lapsed.to_secret()).await?;
        return Err(PluginError::auth(creds::LAPSED_REASON));
    }
    // A file Claude Code rotated is kept even when it then failed to report.
    if let Some(rotated) = read_back.filter(|rotated| rotated.text != stored) {
        let updated = blob.with_text(creds::CREDENTIALS, &rotated.text);
        lease.commit(None, updated.to_secret()).await?;
    }
    if status.is_none() {
        return Err(PluginError::io(
            "Claude Code did not report the account status; the stored sign-in is kept",
        ));
    }
    Ok(())
}

/// Reads subscription quota via `claude -p /usage`, with the same lease, run
/// mark, credential materialization, rotation read-back, and file cleanup as
/// [`refresh`].
pub(crate) async fn read_usage(
    host: &HostContext,
    configured: Option<&PathBuf>,
    account: &AccountId,
    egress: &crate::egress::Egress,
) -> Result<Vec<hofund_plugin_api::QuotaWindow>, PluginError> {
    crate::egress::guard(egress, host, account).await?;
    let lease = host.accounts().lease(account, LEASE_WAIT).await?;
    let blob = SecretObject::parse(lease.secret())?;
    if crate::setup_token::is_setup_token(&blob) {
        return Err(PluginError::unsupported(crate::usage::SETUP_TOKEN_QUOTA));
    }
    let _run = crate::run_lock::mark(account, host)?;
    if blob.flag(creds::LAPSED) {
        return Err(PluginError::auth(creds::LAPSED_REASON));
    }
    let Some(stored) = blob.text(creds::CREDENTIALS) else {
        return Err(PluginError::auth(
            "the stored Claude Code sign-in has no credentials",
        ));
    };
    let stored = stored.to_owned();
    let profile = Profile::parse(blob.text(creds::PROFILE).unwrap_or_default());
    let command = launcher::ClaudeCommand::resolve(host, configured, COMMAND).await?;
    let dir = account_dir(host, account)?;
    creds::private_dir(&dir)?;
    let lease = ensure_config_dir_sign_in(host, &dir, lease, &blob).await?;
    let file = dir.join(creds::CREDENTIALS_FILE);
    let now = host.clock().now();
    let _cleanup = CredentialFileCleanup(&file);
    let parsed = async {
        creds::write_private(&file, &stored)?;
        let settings = dir.join(creds::PROFILE_FILE);
        if !settings.exists() {
            creds::write_private(&settings, &profile.settings_text())?;
        }
        let proxy = blob.text(crate::proxy::PROXY_KEY);
        let extra = command.proxied_extra(proxy, &run_env(&blob))?;
        let output = crate::usage::run_usage_command(host, &command, &dir, &extra).await?;
        let setup = crate::setup_token::token_from_blob(&blob);
        let secrets = crate::usage::usage_secrets(&stored, setup.as_deref(), &extra);
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        crate::usage::windows_from_output(&output.stdout, &output.stderr, &refs, now, &dir)
    }
    .await;
    let read_back = read_back_credentials(host, &dir).await;
    let _ = std::fs::remove_file(&file);
    let read_back = read_back?;
    if let Some(rotated) = read_back.filter(|rotated| rotated.text != stored) {
        let updated = blob.with_text(creds::CREDENTIALS, &rotated.text);
        lease.commit(None, updated.to_secret()).await?;
    }
    parsed
}

async fn ensure_config_dir_sign_in(
    host: &HostContext,
    dir: &Path,
    lease: AccountLease,
    blob: &SecretObject,
) -> Result<AccountLease, PluginError> {
    let read = keychain::read_config_dir_sign_in(host, dir, false).await?;
    if matches!(
        &read,
        keychain::ConfigDirSignIn::Empty | keychain::ConfigDirSignIn::FileEmpty
    ) {
        let lapsed = blob.clone().with_flag(creds::LAPSED, true);
        lease.commit(None, lapsed.to_secret()).await?;
        if matches!(&read, keychain::ConfigDirSignIn::FileEmpty) {
            let _ = std::fs::remove_file(dir.join(creds::CREDENTIALS_FILE));
        }
        return Err(PluginError::auth(creds::LAPSED_REASON));
    }
    Ok(lease)
}

async fn read_back_credentials(
    host: &HostContext,
    dir: &Path,
) -> Result<Option<creds::Credentials>, PluginError> {
    Ok(
        keychain::read_sign_in_result(host, dir, ReadContext::ConfigDir, false)
            .await?
            .map(|(credentials, _)| credentials),
    )
}

/// Keeps headless Claude Code from registering the `claude-cli://` handler.
const DISABLE_DEEP_LINK_SETTINGS: &str = r#"{"disableDeepLinkRegistration":"disable"}"#;

/// Argument values for one warm-up or model probe at `model`, matching the reference gateway send.
pub(crate) fn warm_arg_values(model: &str) -> Vec<String> {
    vec![
        "-p".to_owned(),
        "--output-format".to_owned(),
        "json".to_owned(),
        "--model".to_owned(),
        model.to_owned(),
        "--tools".to_owned(),
        String::new(),
        "--strict-mcp-config".to_owned(),
        "--setting-sources".to_owned(),
        String::new(),
        "--settings".to_owned(),
        DISABLE_DEEP_LINK_SETTINGS.to_owned(),
        "--no-session-persistence".to_owned(),
    ]
}

/// Removes the landed credentials file even when the usage read is cancelled.
struct CredentialFileCleanup<'a>(&'a Path);

impl Drop for CredentialFileCleanup<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

struct WarmupCleanup<'a> {
    file: &'a Path,
    work: &'a Path,
}

impl Drop for WarmupCleanup<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.file);
        let _ = std::fs::remove_dir_all(self.work);
    }
}

/// Sends one "hi" through Claude Code for `account` at `model`.
pub(crate) async fn ask(
    host: &HostContext,
    configured: Option<&PathBuf>,
    account: &AccountId,
    model: &str,
    egress: &crate::egress::Egress,
) -> Result<(), PluginError> {
    crate::egress::guard(egress, host, account).await?;
    let lease = host.accounts().lease(account, LEASE_WAIT).await?;
    let _run = crate::run_lock::mark(account, host)?;
    let blob = SecretObject::parse(lease.secret())?;
    if crate::setup_token::is_setup_token(&blob) {
        return Ok(());
    }
    if blob.flag(creds::LAPSED) {
        return Err(PluginError::auth(creds::LAPSED_REASON));
    }
    let Some(stored) = blob.text(creds::CREDENTIALS) else {
        return Err(PluginError::auth(
            "the stored Claude Code sign-in has no credentials",
        ));
    };
    let stored = stored.to_owned();
    let profile = Profile::parse(blob.text(creds::PROFILE).unwrap_or_default());
    let command = launcher::ClaudeCommand::resolve(host, configured, COMMAND).await?;
    let dir = account_dir(host, account)?;
    creds::private_dir(&dir)?;
    let lease = ensure_config_dir_sign_in(host, &dir, lease, &blob).await?;
    let file = dir.join(creds::CREDENTIALS_FILE);
    let work = dir.join("warmup-run");
    // Armed before the first write so every early return removes both.
    let _cleanup = WarmupCleanup {
        file: &file,
        work: &work,
    };
    creds::write_private(&file, &stored)?;
    let settings = dir.join(creds::PROFILE_FILE);
    if !settings.exists() {
        creds::write_private(&settings, &profile.settings_text())?;
    }
    let _ = std::fs::remove_dir_all(&work);
    creds::private_dir(&work)?;

    let mut last = String::new();
    let proxy = blob.text(crate::proxy::PROXY_KEY);
    let run_result = run_warmup_command(host, &command, &dir, &work, model, proxy, &mut last).await;

    let read_back = read_back_credentials(host, &dir).await?;
    if let Some(rotated) = read_back.filter(|rotated| rotated.text != stored) {
        let updated = blob.with_text(creds::CREDENTIALS, &rotated.text);
        lease.commit(None, updated.to_secret()).await?;
    }

    if let Err(error) = &run_result {
        let now = host.clock().now();
        crate::said_out::note_text(host, account, &last, now);
        crate::said_out::note_text(host, account, error.message(), now);
    }
    run_result?;
    match finish_warmup_output(&last) {
        Ok(()) => Ok(()),
        Err(error) => {
            let now = host.clock().now();
            crate::said_out::note_text(host, account, &last, now);
            crate::said_out::note_text(host, account, error.message(), now);
            Err(error)
        }
    }
}

async fn run_warmup_command(
    host: &HostContext,
    command: &crate::launcher::ClaudeCommand,
    dir: &Path,
    work: &Path,
    model: &str,
    proxy: Option<&str>,
    last: &mut String,
) -> Result<(), PluginError> {
    let arg_values = warm_arg_values(model);
    let args: Vec<&str> = arg_values.iter().map(String::as_str).collect();
    let extra = command.proxied_extra(proxy, &[])?;
    let request = command.spawn_request_in(&args, dir, work, &extra)?;
    let child = host.spawn_process().spawn_piped(&request).await?;
    child.write_stdin(b"hi\n".to_vec().into()).await?;
    let mut stdout = child.stdout()?;
    let finished =
        hofund_plugin_sdk::timeout(WARMUP_DRAIN, crate::cli::drain(&mut stdout, last)).await;
    drop(child);
    if finished.is_none() {
        return Err(PluginError::timeout(
            "Claude Code did not finish the warm-up in time",
        ));
    }
    Ok(())
}

fn finish_warmup_output(last: &str) -> Result<(), PluginError> {
    if last.trim().is_empty() {
        return Err(PluginError::transport(
            "Claude Code warm-up produced no output",
        ));
    }
    if let Some(result) = warmup_result(last)
        && result.get("is_error").and_then(|v| v.as_bool()) == Some(true)
    {
        let message = result
            .get("result")
            .and_then(|v| v.as_str())
            .unwrap_or("Claude Code refused the warm-up");
        return Err(PluginError::transport(message));
    }
    if warmup_result(last).is_none() {
        return Err(PluginError::transport(format!(
            "Claude Code warm-up ended without a result; {}",
            crate::cli::said(last)
        )));
    }
    Ok(())
}

fn warmup_result(text: &str) -> Option<hofund_plugin_sdk::json::Value> {
    use hofund_plugin_sdk::json::Value;
    text.lines()
        .filter_map(|line| hofund_plugin_sdk::json::from_str::<Value>(line).ok())
        .find(|value| value.get("type").and_then(|v| v.as_str()) == Some("result"))
}

async fn run_command(
    host: &HostContext,
    command: &crate::launcher::ClaudeCommand,
    dir: &Path,
    file: &Path,
    stored: &str,
    profile: &Profile,
    blob: &SecretObject,
) -> Result<Option<hofund_plugin_sdk::json::Value>, PluginError> {
    if crate::setup_token::is_setup_token(blob) {
        creds::write_onboarded(dir)?;
    } else {
        creds::write_private(file, stored)?;
        let settings = dir.join(creds::PROFILE_FILE);
        if !settings.exists() {
            creds::write_private(&settings, &profile.settings_text())?;
        }
    }
    Ok(status_command(host, command, dir, blob).await)
}

pub(crate) async fn status_command(
    host: &HostContext,
    command: &crate::launcher::ClaudeCommand,
    dir: &Path,
    blob: &SecretObject,
) -> Option<hofund_plugin_sdk::json::Value> {
    let proxy = blob.text(crate::proxy::PROXY_KEY);
    let extra = command.proxied_extra(proxy, &run_env(blob)).ok()?;
    let request = command
        .spawn_request(&crate::cli::STATUS_ARGS, dir, &extra)
        .ok()?;
    spawn_status(host, request).await
}

#[allow(dead_code)]
pub(crate) async fn status(
    host: &HostContext,
    program: &Path,
    dir: &Path,
    blob: &SecretObject,
) -> Option<hofund_plugin_sdk::json::Value> {
    let request =
        crate::cli::request_with_extra(program, &crate::cli::STATUS_ARGS, dir, &run_env(blob))
            .ok()?;
    spawn_status(host, request).await
}

async fn spawn_status(
    host: &HostContext,
    request: SpawnRequest,
) -> Option<hofund_plugin_sdk::json::Value> {
    let child = host.spawn_process().spawn_piped(&request).await.ok()?;
    let mut stdout = child.stdout().ok()?;
    let text =
        hofund_plugin_sdk::timeout(crate::STATUS_WAIT, crate::cli::collect(&mut stdout)).await?;
    drop(child);
    creds::parse_status(&text)
}

#[cfg(test)]
mod warmup_tests {
    use super::{finish_warmup_output, warmup_result};

    #[test]
    fn a3a_10_claude_warmup_reads_result_line() {
        let text = "not json\n{\"type\":\"result\",\"is_error\":false,\"result\":\"Hi\"}\n";
        let result = warmup_result(text).expect("result");
        assert_eq!(result["is_error"], false);
    }

    #[test]
    fn a3a_20_claude_warmup_empty_output_fails() {
        assert!(finish_warmup_output("").is_err());
        assert!(finish_warmup_output("   \n").is_err());
    }

    #[test]
    fn a3a_28_warm_arg_values_match_reference_gateway_send() {
        use super::{DISABLE_DEEP_LINK_SETTINGS, warm_arg_values};
        let args = warm_arg_values("haiku");
        assert_eq!(args[0], "-p");
        assert_eq!(args[3], "--model");
        assert_eq!(args[4], "haiku");
        assert!(args.contains(&"--settings".to_owned()));
        assert!(args.contains(&DISABLE_DEEP_LINK_SETTINGS.to_owned()));
        assert!(args.contains(&"--no-session-persistence".to_owned()));
        assert!(args.contains(&"--strict-mcp-config".to_owned()));
        assert_eq!(
            args.iter()
                .filter(|arg| *arg == "--setting-sources")
                .count(),
            1
        );
        let args = warm_arg_values("claude-sonnet-4-5");
        assert_eq!(args[4], "claude-sonnet-4-5");
    }
}

#[cfg(test)]
mod cleanup_tests {
    use super::CredentialFileCleanup;

    #[test]
    fn r7_2_credential_file_removed_on_drop() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join(".credentials.json");
        std::fs::write(&file, "{}").expect("write");
        {
            let _cleanup = CredentialFileCleanup(&file);
            assert!(file.exists());
        }
        assert!(!file.exists());
    }
}
