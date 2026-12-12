use crate::settings::Settings;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const ANTIGRAVITY_PROFILES_FILE: &str = "antigravity-account-profiles.json";
const ANTIGRAVITY_LEDGER_FILE: &str = "antigravity-message-ledger.json";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    pub used_percent: f64,
    pub window_minutes: Option<i64>,
    pub resets_at_ms: Option<i64>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaGroup {
    pub label: String,
    pub session: Option<Window>,
    pub weekly: Option<Window>,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Quota {
    pub session: Option<Window>,
    pub weekly: Option<Window>,
    pub updated_at_ms: i64,
    pub error: Option<String>,
    #[serde(default)]
    pub available_reset_credits: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_group: Option<QuotaGroup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
}
pub type Quotas = BTreeMap<String, Quota>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQuotaEntry {
    pub account_id: String,
    pub account_label: String,
    pub is_active: bool,
    pub last_seen_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<Quota>,
}

fn default_profiles_version() -> u32 {
    1
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityAccountProfiles {
    #[serde(default = "default_profiles_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_account_id: Option<String>,
    #[serde(default)]
    pub accounts: Vec<AccountQuotaEntry>,
}

pub fn mask_email_label(raw_email: &str) -> Option<String> {
    let trimmed = raw_email.trim().trim_matches('"').trim();
    let email_lower = trimmed.to_ascii_lowercase();
    let (local, domain) = email_lower.split_once('@')?;
    if local.is_empty()
        || domain.is_empty()
        || !domain.contains('.')
        || email_lower.chars().any(|c| c.is_control() || c.is_whitespace())
        || local.starts_with('/')
        || local.starts_with('\\')
    {
        return None;
    }
    if local.contains("***") {
        return Some(email_lower);
    }
    let clean_local = local;
    let prefix_len = if clean_local.chars().count() > 2 { 2 } else { 1 };
    let prefix: String = clean_local.chars().take(prefix_len).collect();
    Some(format!("{prefix}***@{domain}"))
}

fn fallback_scope_label(scope: &str) -> String {
    let short: String = scope.chars().take(7).collect();
    format!("账号 {short}")
}

fn antigravity_app_data_dir() -> PathBuf {
    if let Some(override_dir) = std::env::var_os("ANTIGRAVITY_APP_DATA_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        return override_dir;
    }
    if cfg!(target_os = "macos") {
        return crate::settings::user_home()
            .join("Library")
            .join("Application Support")
            .join("Antigravity");
    }
    if cfg!(target_os = "linux") {
        return std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::settings::user_home().join(".config"))
            .join("Antigravity");
    }
    std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(|p| PathBuf::from(p).join("Antigravity"))
        .unwrap_or_else(|| {
            crate::settings::user_home()
                .join("AppData")
                .join("Roaming")
                .join("Antigravity")
        })
}

fn read_scope_token(app_data_dir: &Path) -> Option<String> {
    let scope_path = app_data_dir.join("credential-user-scope");
    let meta = std::fs::metadata(&scope_path).ok()?;
    if !meta.is_file() || meta.len() > 256 {
        return None;
    }
    let raw = std::fs::read_to_string(&scope_path).ok()?;
    let scope = raw.trim();
    if !(3..=64).contains(&scope.len())
        || !scope
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(scope.to_string())
}

fn read_masked_label_from_app_storage(app_data_dir: &Path, scope: &str) -> String {
    let storage_path = app_data_dir.join("app_storage.json");
    let label = std::fs::metadata(&storage_path)
        .ok()
        .filter(|meta| meta.is_file() && meta.len() <= 16 * 1024 * 1024)
        .and_then(|_| std::fs::read(&storage_path).ok())
        .map(zeroize::Zeroizing::new)
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|json| {
            json.get("agy.onboarding.lastLoginUsername")
                .and_then(Value::as_str)
                .and_then(mask_email_label)
        });
    label.unwrap_or_else(|| fallback_scope_label(scope))
}

pub fn read_antigravity_account_from_dir(
    app_data_dir: &Path,
    cache: &mut Option<(String, String, String)>,
) -> Option<(String, String)> {
    let scope = read_scope_token(app_data_dir)?;
    if let Some((cached_scope, cached_id, cached_label)) = cache.as_ref() {
        if cached_scope == &scope {
            return Some((cached_id.clone(), cached_label.clone()));
        }
    }
    let account_id = format!("agy_{scope}");
    let account_label = read_masked_label_from_app_storage(app_data_dir, &scope);
    *cache = Some((scope, account_id.clone(), account_label.clone()));
    Some((account_id, account_label))
}

pub fn read_antigravity_account_from_files() -> Option<(String, String)> {
    static CACHE: OnceLock<Mutex<Option<(String, String, String)>>> = OnceLock::new();
    let dir = antigravity_app_data_dir();
    let mutex = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    read_antigravity_account_from_dir(&dir, &mut guard)
}

fn is_legacy_sha256_account_id(account_id: &str) -> bool {
    account_id
        .strip_prefix("agy_")
        .is_some_and(|rest| rest.len() == 16 && rest.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn migrate_ledger_account_id(cache_dir: &Path, old_id: &str, new_id: &str) {
    let ledger_path = cache_dir.join(ANTIGRAVITY_LEDGER_FILE);
    let Ok(bytes) = std::fs::read(&ledger_path) else {
        return;
    };
    let Ok(mut root) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    let mut changed = false;
    if let Some(messages) = root.get_mut("messages").and_then(Value::as_object_mut) {
        for value in messages.values_mut() {
            if value.as_str() == Some(old_id) {
                *value = Value::String(new_id.to_string());
                changed = true;
            }
        }
    }
    if !changed {
        return;
    }
    if let Ok(encoded) = serde_json::to_vec(&root) {
        let temp = ledger_path.with_extension(format!("migrate.{}.tmp", std::process::id()));
        if std::fs::write(&temp, encoded).is_ok()
            && std::fs::rename(&temp, &ledger_path).is_err()
        {
            let _ = std::fs::remove_file(&temp);
        }
    }
}

fn migrate_legacy_entry_if_needed(
    cache_dir: &Path,
    entries: &mut [AccountQuotaEntry],
    quotas: &mut Quotas,
    new_account_id: &str,
    account_label: &str,
) -> bool {
    if is_legacy_sha256_account_id(new_account_id)
        || entries.iter().any(|e| e.account_id == new_account_id)
    {
        return false;
    }
    let matching_indices: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            is_legacy_sha256_account_id(&e.account_id) && e.account_label == account_label
        })
        .map(|(idx, _)| idx)
        .collect();
    if matching_indices.len() != 1 {
        return false;
    }
    let idx = matching_indices[0];
    let old_id = entries[idx].account_id.clone();
    entries[idx].account_id = new_account_id.to_string();
    if let Some(q) = entries[idx].quota.as_mut() {
        q.account_id = Some(new_account_id.to_string());
    }
    if let Some(live_q) = quotas.get_mut("antigravity") {
        if live_q.account_id.as_deref() == Some(old_id.as_str()) {
            live_q.account_id = Some(new_account_id.to_string());
        }
    }
    migrate_ledger_account_id(cache_dir, &old_id, new_account_id);
    true
}

/// Reconciles the local static file identity (`credential-user-scope` + `app_storage.json`)
/// into `entries` and `quotas` without making any `language_server` RPC calls.
/// Returns `true` if the active account changed, a legacy entry was migrated, or profiles were initialized.
pub fn reconcile_antigravity_account_from_files(
    cache_dir: &Path,
    entries: &mut Vec<AccountQuotaEntry>,
    quotas: &mut Quotas,
    account_id: String,
    account_label: String,
    now_ms: i64,
) -> bool {
    let migrated =
        migrate_legacy_entry_if_needed(cache_dir, entries, quotas, &account_id, &account_label);
    let already_active = entries
        .iter()
        .find(|e| e.is_active)
        .is_some_and(|e| e.account_id == account_id && e.account_label == account_label);
    let quota_tagged = quotas
        .get("antigravity")
        .and_then(|q| q.account_id.as_deref())
        == Some(account_id.as_str());

    if already_active && quota_tagged && !migrated {
        return false;
    }

    // If this is the very first time tagging an existing untagged local quota (single account bootstrap),
    // preserve that existing local quota as this account's initial cached quota.
    let bootstrap_quota = if entries.is_empty() {
        quotas
            .get("antigravity")
            .filter(|q| q.account_id.is_none() && (q.session.is_some() || q.weekly.is_some()))
            .cloned()
    } else {
        None
    };

    let switched = apply_antigravity_account_update(
        entries,
        quotas,
        account_id,
        account_label,
        bootstrap_quota.as_ref(),
        None,
        now_ms,
    );
    let _ = save_antigravity_accounts(cache_dir, entries);
    switched || migrated || !quota_tagged
}

pub fn sort_account_entries(entries: &mut [AccountQuotaEntry]) {
    entries.sort_by(|left, right| {
        right
            .is_active
            .cmp(&left.is_active)
            .then_with(|| right.last_seen_at_ms.cmp(&left.last_seen_at_ms))
            .then_with(|| left.account_id.cmp(&right.account_id))
    });
}

pub fn load_antigravity_accounts(dir: &Path) -> Vec<AccountQuotaEntry> {
    let path = dir.join(ANTIGRAVITY_PROFILES_FILE);
    let Some(mut profiles) = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<AntigravityAccountProfiles>(&bytes).ok())
    else {
        return Vec::new();
    };
    if let Some(active_id) = profiles.active_account_id.as_deref() {
        for entry in &mut profiles.accounts {
            entry.is_active = entry.account_id == active_id;
        }
    }
    sort_account_entries(&mut profiles.accounts);
    profiles.accounts
}

pub fn save_antigravity_accounts(dir: &Path, entries: &[AccountQuotaEntry]) -> Result<(), String> {
    let mut sorted = entries.to_vec();
    sort_account_entries(&mut sorted);
    let active_account_id = sorted
        .iter()
        .find(|entry| entry.is_active)
        .map(|entry| entry.account_id.clone());
    let payload = AntigravityAccountProfiles {
        version: 1,
        active_account_id,
        accounts: sorted,
    };
    let bytes = serde_json::to_vec_pretty(&payload).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir).map_err(|_| "无法创建配置目录。".to_string())?;
    let temp = dir.join(format!("antigravity-account-profiles.{}.tmp", std::process::id()));
    std::fs::write(&temp, bytes).map_err(|_| "无法写入账号档案。".to_string())?;
    if std::fs::rename(&temp, dir.join(ANTIGRAVITY_PROFILES_FILE)).is_err() {
        let _ = std::fs::remove_file(&temp);
        return Err("无法保存账号档案。".into());
    }
    Ok(())
}

pub fn apply_antigravity_account_update(
    entries: &mut Vec<AccountQuotaEntry>,
    quotas: &mut Quotas,
    account_id: String,
    account_label: String,
    fresh_quota: Option<&Quota>,
    error: Option<&str>,
    now_ms: i64,
) -> bool {
    let prev_active = entries
        .iter()
        .find(|entry| entry.is_active)
        .map(|entry| entry.account_id.clone());
    for entry in entries.iter_mut() {
        entry.is_active = false;
    }

    let clean_cached = fresh_quota
        .filter(|q| q.session.is_some() || q.weekly.is_some())
        .map(|q| {
            let mut copy = q.clone();
            copy.error = None;
            copy.account_id = Some(account_id.clone());
            copy.account_label = Some(account_label.clone());
            copy
        });

    if let Some(existing) = entries.iter_mut().find(|e| e.account_id == account_id) {
        existing.account_label = account_label.clone();
        existing.is_active = true;
        existing.last_seen_at_ms = now_ms;
        if let Some(cached) = clean_cached {
            existing.quota = Some(cached);
        }
    } else {
        entries.push(AccountQuotaEntry {
            account_id: account_id.clone(),
            account_label: account_label.clone(),
            is_active: true,
            last_seen_at_ms: now_ms,
            quota: clean_cached,
        });
    }

    let cached_for_active = entries
        .iter()
        .find(|e| e.account_id == account_id)
        .and_then(|e| e.quota.clone());
    sort_account_entries(entries);
    let switched = prev_active.as_deref() != Some(account_id.as_str());

    if let Some(q) = fresh_quota {
        let mut live = q.clone();
        live.account_id = Some(account_id);
        live.account_label = Some(account_label);
        quotas.insert("antigravity".to_owned(), live);
    } else {
        let current_matches = quotas
            .get("antigravity")
            .and_then(|q| q.account_id.as_deref())
            == Some(account_id.as_str());
        if switched || !current_matches {
            let mut replacement = cached_for_active.unwrap_or_else(|| Quota {
                updated_at_ms: now_ms,
                ..Default::default()
            });
            replacement.account_id = Some(account_id);
            replacement.account_label = Some(account_label);
            replacement.error = error.map(str::to_string);
            quotas.insert("antigravity".to_owned(), replacement);
        } else if let Some(err) = error {
            quotas.entry("antigravity".to_owned()).or_default().error = Some(err.to_string());
        }
    }

    switched
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|v| v.is_finite())
}
fn date(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|v| v.timestamp_millis())
}
fn codex_window(value: &Value) -> Option<Window> {
    Some(Window {
        used_percent: number(
            value
                .get("usedPercent")
                .or_else(|| value.get("used_percent"))?,
        )
        .filter(|v| (0.0..=100.0).contains(v))?,
        window_minutes: value
            .get("windowDurationMins")
            .or_else(|| value.get("windowDurationMinutes"))
            .or_else(|| value.get("window_minutes"))
            .and_then(number)
            .map(|v| v as i64),
        resets_at_ms: value
            .get("resetsAt")
            .or_else(|| value.get("resets_at"))
            .and_then(number)
            .map(|v| (v * 1000.0) as i64),
    })
}
fn parse_codex(limits: &Value, sampled_at_ms: i64) -> Option<Quota> {
    if limits["limit_id"].as_str().is_some_and(|id| id != "codex") {
        return None;
    }
    let mut quota = Quota {
        updated_at_ms: sampled_at_ms,
        ..Default::default()
    };
    for (key, fallback_weekly) in [("primary", false), ("secondary", true)] {
        if let Some(window) = limits.get(key).and_then(codex_window) {
            let weekly = match window.window_minutes {
                Some(10080) => true,
                Some(300) => false,
                None => fallback_weekly,
                _ => continue,
            };
            if weekly {
                quota.weekly = Some(window);
            } else {
                quota.session = Some(window);
            }
        }
    }
    if quota.session.is_none() && quota.weekly.is_none() {
        return None;
    }
    Some(quota)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack.len() >= needle.len()
        && haystack.windows(needle.len()).any(|w| w == needle)
}

fn codex_files(root: &Path, files: &mut Vec<(PathBuf, u64, SystemTime)>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            codex_files(&entry.path(), files);
        } else if kind.is_file() && entry.path().extension().is_some_and(|e| e == "jsonl") {
            if let Ok(meta) = entry.metadata() {
                files.push((
                    entry.path(),
                    meta.len(),
                    meta.modified().unwrap_or(UNIX_EPOCH),
                ));
            }
        }
    }
}

fn codex_record(line: &[u8], now_ms: i64) -> Option<Quota> {
    if !contains_bytes(line, b"token_count") || !contains_bytes(line, b"rate_limits") {
        return None;
    }
    let entry: Value = serde_json::from_slice(line).ok()?;
    if entry["type"] != "event_msg" || entry["payload"]["type"] != "token_count" {
        return None;
    }
    let sampled_at = date(&entry["timestamp"])?;
    if sampled_at <= 0 || sampled_at > now_ms + 60_000 {
        return None;
    }
    parse_codex(&entry["payload"]["rate_limits"], sampled_at)
}

fn codex_file_quota_cached(
    path: &Path,
    len: u64,
    modified: SystemTime,
    now_ms: i64,
) -> Option<Quota> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (u64, u128, Option<Quota>)>>> = OnceLock::new();
    let mtime_ns = modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_len, cached_mtime, cached_quota)) = guard.get(path) {
            if *cached_len == len
                && *cached_mtime == mtime_ns
                && cached_quota
                    .as_ref()
                    .is_none_or(|q| q.updated_at_ms <= now_ms + 60_000)
            {
                return cached_quota.clone();
            }
        }
    }
    let parsed = codex_file_quota(path, now_ms);
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 512 {
            guard.clear();
        }
        guard.insert(path.to_path_buf(), (len, mtime_ns, parsed.clone()));
    }
    parsed
}

fn codex_file_quota(path: &Path, now_ms: i64) -> Option<Quota> {
    let mut file = File::open(path).ok()?;
    let mut end = file.metadata().ok()?.len();
    let mut carry = Vec::new();
    // Walk backwards in bounded chunks, keeping a line that straddles two chunks.
    while end > 0 {
        let start = end.saturating_sub(256 * 1024);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = vec![0; (end - start) as usize];
        file.read_exact(&mut bytes).ok()?;
        bytes.extend_from_slice(&carry);
        let first_complete = if start == 0 {
            0
        } else if let Some(newline) = bytes.iter().position(|b| *b == b'\n') {
            newline + 1
        } else {
            carry = bytes;
            end = start;
            continue;
        };
        for line in bytes[first_complete..].split(|b| *b == b'\n').rev() {
            if let Some(quota) = codex_record(line, now_ms) {
                return Some(quota);
            }
        }
        carry = bytes[..first_complete.saturating_sub(1)].to_vec();
        end = start;
    }
    None
}

async fn codex(settings: &Settings) -> Result<Quota, String> {
    let root = settings.root("codex");
    tokio::task::spawn_blocking(move || {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut files = Vec::new();
        for folder in ["sessions", "archived_sessions"] {
            codex_files(&root.join(folder), &mut files);
        }
        files.sort_by(|a, b| b.2.cmp(&a.2));
        let mut latest: Option<Quota> = None;
        for (path, len, modified) in files {
            let modified_ms = modified
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            if latest
                .as_ref()
                .is_some_and(|q| modified_ms < q.updated_at_ms as u128)
            {
                break;
            }
            if let Some(quota) = codex_file_quota_cached(&path, len, modified, now_ms) {
                if latest
                    .as_ref()
                    .is_none_or(|old| quota.updated_at_ms > old.updated_at_ms)
                {
                    latest = Some(quota);
                }
            }
        }
        let mut quota = latest.ok_or("Codex 本地日志中没有额度记录；使用 Codex 后会更新。")?;
        for window in [&mut quota.session, &mut quota.weekly] {
            if window
                .as_ref()
                .is_some_and(|w| w.resets_at_ms.is_some_and(|t| t <= now_ms))
            {
                *window = None;
            }
        }
        if quota.session.is_none() && quota.weekly.is_none() {
            return Err("Codex 本地额度窗口已过期；等待 Codex 写入新记录。".into());
        }
        Ok(quota)
    })
    .await
    .map_err(|_| "无法读取 Codex 本地额度。".to_string())?
}

async fn claude(cache_dir: &Path) -> Result<Quota, String> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let fresh =
        |sampled_at: i64| sampled_at > 0 && (-60_000..30 * 60_000).contains(&(now_ms - sampled_at));
    let appdata = std::env::var_os("APPDATA")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::settings::user_home().join("AppData/Roaming"));
    let desktop = tokio::fs::read(appdata.join("Claude/plan-usage-history.json"))
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|history| {
            let sample = history["samples"]
                .as_array()?
                .iter()
                .filter_map(|sample| Some((sample["t"].as_i64()?, sample)))
                .filter(|(timestamp, _)| fresh(*timestamp))
                .max_by_key(|(timestamp, _)| *timestamp)?
                .1;
            let mut payload = serde_json::json!({});
            for (source, target) in [("fh", "five_hour"), ("sd", "seven_day")] {
                if let Some(usage) = number(&sample["u"][source]) {
                    payload[target] = serde_json::json!({"utilization": usage});
                }
            }
            parse_claude(&payload, sample["t"].as_i64()?).ok()
        });
    let status_line = tokio::fs::read(cache_dir.join("claude-rate-limits.json"))
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|payload| {
            let timestamp = number(&payload["_cached_at_ms"])?;
            if timestamp <= 0.0 || timestamp > (now_ms + 60_000) as f64 {
                return None;
            }
            parse_claude(&payload, timestamp as i64).ok()
        });
    let Some(mut quota) = desktop else {
        return status_line
            .filter(|q| fresh(q.updated_at_ms))
            .ok_or_else(|| "没有近期的 Claude 本地额度记录；等待 Claude 写入用量缓存。".into());
    };
    if let Some(observed) = status_line {
        let include_observed = fresh(observed.updated_at_ms);
        for (current, observed) in [
            (&mut quota.session, observed.session),
            (&mut quota.weekly, observed.weekly),
        ] {
            if let Some(window) = current {
                if let Some(reset) = observed.as_ref().and_then(|w| w.resets_at_ms) {
                    if reset > now_ms
                        && window
                            .window_minutes
                            .is_some_and(|minutes| reset - now_ms <= minutes * 60_000)
                    {
                        window.resets_at_ms = Some(reset);
                    }
                }
            } else if include_observed {
                *current = observed;
            }
        }
    }
    Ok(quota)
}

fn parse_claude(payload: &Value, sampled_at_ms: i64) -> Result<Quota, String> {
    let window = |key: &str, minutes| {
        let value = payload.get(key)?;
        Some(Window {
            used_percent: number(&value["utilization"])?.clamp(0.0, 100.0),
            window_minutes: Some(minutes),
            resets_at_ms: date(&value["resets_at"]),
        })
    };
    let quota = Quota {
        session: window("five_hour", 300),
        weekly: window("seven_day", 10080),
        updated_at_ms: sampled_at_ms,
        ..Default::default()
    };
    if quota.session.is_none() && quota.weekly.is_none() {
        return Err("Claude 未返回额度窗口。".into());
    }
    Ok(quota)
}

async fn grok(settings: &Settings) -> Result<Quota, String> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(settings.root("grok").join("logs/unified.jsonl"))
        .await
        .map_err(|_| "未找到 Grok 用量日志，请在 Grok Build 中运行 /usage。")?;
    // Read the tail only; the unified log can be large.
    let length = file
        .metadata()
        .await
        .map_err(|_| "无法读取 Grok 日志。")?
        .len();
    file.seek(std::io::SeekFrom::Start(
        length.saturating_sub(4 * 1024 * 1024),
    ))
    .await
    .map_err(|_| "无法读取 Grok 日志。")?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .await
        .map_err(|_| "无法读取 Grok 日志。")?;
    let record = bytes
        .split(|b| *b == b'\n')
        .rev()
        .filter(|line| contains_bytes(line, b"billing: fetched credits config"))
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .find(|v| v["msg"] == "billing: fetched credits config")
        .ok_or("Grok 日志中没有近期额度，请运行 /usage。")?;
    parse_grok(&record)
}
fn parse_grok(record: &Value) -> Result<Quota, String> {
    let config = &record["ctx"]["config"];
    let used = number(&config["creditUsagePercent"])
        .or_else(|| {
            let limit = number(&config["monthlyLimit"]["val"])?;
            if limit <= 0.0 {
                return None;
            }
            Some(number(&config["used"]["val"])? / limit * 100.0)
        })
        .ok_or("Grok 额度数据无效。")?;
    let end = date(&config["currentPeriod"]["end"]).or_else(|| date(&config["billingPeriodEnd"]));
    let minutes = end
        .zip(date(&config["currentPeriod"]["start"]))
        .map(|(end, start)| (end - start) / 60000)
        .filter(|v| *v > 0);
    Ok(Quota {
        session: None,
        weekly: Some(Window {
            used_percent: used.clamp(0.0, 100.0),
            window_minutes: minutes,
            resets_at_ms: end,
        }),
        updated_at_ms: date(&record["ts"]).ok_or("Grok 本地额度记录缺少采样时间。")?,
        ..Default::default()
    })
}

fn extract_csrf_token(content: &str) -> Option<String> {
    let mut last = None;
    for line in content.lines() {
        if let Some(pos) = line.rfind("--csrf_token ") {
            let rest = &line[pos + "--csrf_token ".len()..];
            let token: String = rest
                .chars()
                .take_while(|c| c.is_ascii_hexdigit() || *c == '-')
                .collect();
            if token.len() == 36 {
                last = Some(token);
            }
        }
    }
    last
}

fn extract_server_ports(content: &str) -> (Option<u16>, Option<u16>) {
    let prefix = "listening on random port at ";
    let mut https_port = None;
    let mut http_port = None;
    for line in content.lines() {
        let Some(pos) = line.find(prefix) else {
            continue;
        };
        let rest = &line[pos + prefix.len()..];
        let Some(space_pos) = rest.find(" for HTTP") else {
            continue;
        };
        let Ok(port) = rest[..space_pos].trim().parse::<u16>() else {
            continue;
        };
        if port == 0 {
            continue;
        }
        let proto_tail = &rest[space_pos + " for HTTP".len()..];
        if proto_tail.starts_with('S') || proto_tail.starts_with('s') {
            https_port = Some(port);
        } else {
            http_port = Some(port);
        }
    }
    (https_port, http_port)
}

fn compact_group_label(display_name: Option<&str>) -> String {
    let Some(trimmed) = display_name.map(str::trim).filter(|s| !s.is_empty()) else {
        return "Claude & GPT".into();
    };
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("claude") && lower.contains("gpt") {
        "Claude & GPT".into()
    } else {
        trimmed.into()
    }
}

fn parse_antigravity(payload: &Value) -> Result<Quota, String> {
    let groups = payload
        .get("response")
        .and_then(|r| r.get("groups"))
        .and_then(|g| g.as_array())
        .ok_or("Antigravity 返回了无法解析的额度数据。")?;

    let non_empty: Vec<&Value> = groups
        .iter()
        .filter(|g| {
            g.get("buckets")
                .and_then(|b| b.as_array())
                .is_some_and(|b| !b.is_empty())
        })
        .collect();
    if non_empty.is_empty() {
        return Err("Antigravity 未提供额度资源池。".into());
    }

    let primary_index = non_empty
        .iter()
        .position(|group| {
            let has_gemini_bucket = group
                .get("buckets")
                .and_then(|b| b.as_array())
                .is_some_and(|buckets| {
                    buckets.iter().any(|b| {
                        b.get("bucketId")
                            .and_then(|id| id.as_str())
                            .is_some_and(|id| id.to_ascii_lowercase().starts_with("gemini"))
                    })
                });
            let has_gemini_name = group
                .get("displayName")
                .and_then(|name| name.as_str())
                .is_some_and(|name| name.to_ascii_lowercase().contains("gemini"));
            has_gemini_bucket || has_gemini_name
        })
        .unwrap_or(0);

    let primary = non_empty[primary_index];
    let secondary = non_empty
        .iter()
        .enumerate()
        .find(|(idx, _)| *idx != primary_index)
        .map(|(_, g)| *g);

    let window_in_group = |group: &Value, window_name: &str, minutes: i64| -> Option<Window> {
        let bucket = group
            .get("buckets")?
            .as_array()?
            .iter()
            .find(|b| b.get("window").and_then(|w| w.as_str()) == Some(window_name))?;
        let remaining = number(&bucket["remainingFraction"])?.clamp(0.0, 1.0);
        Some(Window {
            used_percent: (1.0 - remaining) * 100.0,
            window_minutes: Some(minutes),
            resets_at_ms: date(&bucket["resetTime"]),
        })
    };

    let secondary_group = secondary.and_then(|group| {
        let session = window_in_group(group, "5h", 300);
        let weekly = window_in_group(group, "weekly", 10080);
        if session.is_none() && weekly.is_none() {
            return None;
        }
        Some(QuotaGroup {
            label: compact_group_label(group.get("displayName").and_then(|n| n.as_str())),
            session,
            weekly,
        })
    });

    let quota = Quota {
        session: window_in_group(primary, "5h", 300),
        weekly: window_in_group(primary, "weekly", 10080),
        updated_at_ms: chrono::Utc::now().timestamp_millis(),
        secondary_group,
        ..Default::default()
    };
    if quota.session.is_none() && quota.weekly.is_none() {
        return Err("Antigravity 未返回额度窗口。".into());
    }
    Ok(quota)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonEndpoint {
    pub pid: u32,
    pub https_port: Option<u16>,
    pub http_port: Option<u16>,
    pub token: String,
}

fn is_language_server_executable_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    stem == "language_server" || stem.starts_with("language_server_")
}

#[cfg(windows)]
pub fn is_language_server_process(pid: u32) -> bool {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{
            GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
    };
    const STILL_ACTIVE_EXIT_CODE: u32 = 259;

    if pid == 0 {
        return false;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut exit_code = 0u32;
        let alive =
            GetExitCodeProcess(handle, &mut exit_code) != 0 && exit_code == STILL_ACTIVE_EXIT_CODE;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let has_path = alive
            && QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len)
                != 0;
        CloseHandle(handle);
        if !has_path {
            return false;
        }
        let full_path = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&full_path)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_language_server_executable_name)
    }
}

#[cfg(not(windows))]
pub fn is_language_server_process(pid: u32) -> bool {
    pid > 0
}

#[cfg(windows)]
pub fn has_running_language_server() -> bool {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
    };

    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot.is_null() || snapshot as isize == -1 {
            return false;
        }
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut found = false;
        let mut ok = Process32FirstW(snapshot, &mut entry) != 0;
        while ok {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if is_language_server_executable_name(&name)
                && is_language_server_process(entry.th32ProcessID)
            {
                found = true;
                break;
            }
            ok = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
        found
    }
}

#[cfg(not(windows))]
pub fn has_running_language_server() -> bool {
    true
}

fn parse_valid_port(value: &Value) -> Option<u16> {
    value
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p > 0)
}

fn daemon_endpoints_with(
    dir: &Path,
    mut is_valid_pid: impl FnMut(u32) -> bool,
) -> Vec<DaemonEndpoint> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut candidates: Vec<(PathBuf, SystemTime, bool)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() || meta.len() > 64 * 1024 {
                return None;
            }
            let is_hub = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("hub_"));
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            Some((path, modified, is_hub))
        })
        .collect();

    candidates.sort_by(|a, b| {
        if a.2 != b.2 {
            b.2.cmp(&a.2)
        } else {
            b.1.cmp(&a.1)
        }
    });

    let mut seen = HashSet::new();
    let mut endpoints = Vec::new();
    for (path, _, _) in candidates {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let Some(pid) = record["pid"]
            .as_u64()
            .and_then(|p| u32::try_from(p).ok())
            .filter(|&p| p > 0)
        else {
            continue;
        };
        if !is_valid_pid(pid) {
            continue;
        }
        let https_port = parse_valid_port(&record["httpsPort"]);
        let http_port = parse_valid_port(&record["httpPort"]);
        if https_port.is_none() && http_port.is_none() {
            continue;
        }
        let Some(token) = record["csrfToken"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        if seen.insert((https_port, http_port)) {
            endpoints.push(DaemonEndpoint {
                pid,
                https_port,
                http_port,
                token,
            });
        }
    }
    endpoints
}

pub fn active_daemon_endpoints(dir: &Path) -> Vec<DaemonEndpoint> {
    daemon_endpoints_with(dir, is_language_server_process)
}

const ANTIGRAVITY_QUOTA_PATH: &str =
    "/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary";

enum AntigravityAttemptError {
    ServerUnavailable,
    RequestFailed(String),
}

async fn fetch_antigravity_url(
    client: &reqwest::Client,
    url: String,
    token: &str,
) -> Result<Quota, AntigravityAttemptError> {
    let response = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("Connect-Protocol-Version", "1")
        .header("Connection", "close")
        .header("x-codeium-csrf-token", token)
        .body("{}")
        .send()
        .await
        .map_err(|_| AntigravityAttemptError::ServerUnavailable)?;

    if !response.status().is_success() {
        return Err(AntigravityAttemptError::RequestFailed(format!(
            "Antigravity 额度查询失败（HTTP {}）。",
            response.status().as_u16()
        )));
    }
    let payload: Value = response
        .json()
        .await
        .map_err(|_| AntigravityAttemptError::RequestFailed("Antigravity 额度响应无效。".into()))?;
    parse_antigravity(&payload).map_err(AntigravityAttemptError::RequestFailed)
}

async fn fetch_antigravity_daemon_endpoint(
    https_client: &reqwest::Client,
    http_client: &reqwest::Client,
    endpoint: &DaemonEndpoint,
) -> Result<Quota, AntigravityAttemptError> {
    if let Some(https_port) = endpoint.https_port {
        let url = format!("https://127.0.0.1:{https_port}{ANTIGRAVITY_QUOTA_PATH}");
        match fetch_antigravity_url(https_client, url, &endpoint.token).await {
            Ok(quota) => return Ok(quota),
            Err(AntigravityAttemptError::RequestFailed(err)) => {
                return Err(AntigravityAttemptError::RequestFailed(err));
            }
            Err(AntigravityAttemptError::ServerUnavailable) => {}
        }
    }
    let Some(http_port) = endpoint.http_port else {
        return Err(AntigravityAttemptError::ServerUnavailable);
    };
    let url = format!("http://127.0.0.1:{http_port}{ANTIGRAVITY_QUOTA_PATH}");
    fetch_antigravity_url(http_client, url, &endpoint.token).await
}

fn build_loopback_client(accept_loopback_self_signed: bool) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .pool_max_idle_per_host(0);
    if accept_loopback_self_signed {
        builder = builder.danger_accept_invalid_certs(true);
    }
    builder
        .build()
        .map_err(|_| "无法初始化额度请求。".to_string())
}

fn loopback_clients() -> Result<(&'static reqwest::Client, &'static reqwest::Client), String> {
    static CLIENTS: OnceLock<Result<(reqwest::Client, reqwest::Client), String>> = OnceLock::new();
    match CLIENTS.get_or_init(|| {
        Ok((build_loopback_client(true)?, build_loopback_client(false)?))
    }) {
        Ok((https, http)) => Ok((https, http)),
        Err(err) => Err(err.clone()),
    }
}

async fn antigravity(settings: &Settings) -> Result<Quota, String> {
    let file_identity = read_antigravity_account_from_files();
    let attach_identity = |mut quota: Quota| {
        if let Some((account_id, account_label)) = file_identity.clone() {
            quota.account_id = Some(account_id);
            quota.account_label = Some(account_label);
        }
        quota
    };

    let (https_client, http_client) = loopback_clients()?;

    let daemon_dir = settings.root("antigravity").join("daemon");
    let endpoints = active_daemon_endpoints(&daemon_dir);
    crate::diagnostics::record(
        "antigravity-quota-endpoints",
        serde_json::json!({ "liveDaemonCount": endpoints.len() }),
    );
    let mut daemon_error: Option<String> = None;
    for endpoint in &endpoints {
        match fetch_antigravity_daemon_endpoint(https_client, http_client, endpoint).await {
            Ok(quota) => return Ok(attach_identity(quota)),
            Err(AntigravityAttemptError::ServerUnavailable) => continue,
            Err(AntigravityAttemptError::RequestFailed(err)) => {
                if daemon_error.is_none() {
                    daemon_error = Some(err);
                }
            }
        }
    }

    if daemon_dir.is_dir() || !has_running_language_server() {
        return Err(daemon_error.unwrap_or_else(|| {
            "Antigravity 本地服务未运行，请打开 Antigravity 以刷新额度。".into()
        }));
    }

    let log_dir = std::env::var_os("ANTIGRAVITY_LOG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("APPDATA")
                .filter(|v| !v.is_empty())
                .map(|p| PathBuf::from(p).join("Antigravity").join("logs"))
        })
        .unwrap_or_else(|| {
            crate::settings::user_home()
                .join("AppData")
                .join("Roaming")
                .join("Antigravity")
                .join("logs")
        });

    let Ok(main_log_bytes) = tokio::fs::read(log_dir.join("main.log")).await else {
        return Err("未找到 Antigravity 本地日志，请先启动一次 Antigravity。".into());
    };
    let Ok(server_log_bytes) = tokio::fs::read(log_dir.join("language_server.log")).await else {
        return Err("未找到 Antigravity 本地日志，请先启动一次 Antigravity。".into());
    };

    let main_log = String::from_utf8_lossy(&main_log_bytes);
    let server_log = String::from_utf8_lossy(&server_log_bytes);

    let Some(token) = extract_csrf_token(&main_log) else {
        return Err("Antigravity 本地服务未运行，请打开 Antigravity 以刷新额度。".into());
    };
    let (https_port, http_port) = extract_server_ports(&server_log);
    if https_port.is_none() && http_port.is_none() {
        return Err("Antigravity 本地服务未运行，请打开 Antigravity 以刷新额度。".into());
    }
    let fallback_endpoint = DaemonEndpoint {
        pid: 0,
        https_port,
        http_port,
        token,
    };

    match fetch_antigravity_daemon_endpoint(https_client, http_client, &fallback_endpoint).await {
        Ok(quota) => Ok(attach_identity(quota)),
        Err(AntigravityAttemptError::ServerUnavailable) => {
            Err("Antigravity 本地服务未运行，请打开 Antigravity 以刷新额度。".into())
        }
        Err(AntigravityAttemptError::RequestFailed(err)) => Err(err),
    }
}

pub type LastAttempts = BTreeMap<&'static str, i64>;

pub const PANEL_OPEN_QUOTA_COOLDOWN_MS: i64 = 60_000;
pub const TASK_COMPLETE_QUOTA_COOLDOWN_MS: i64 = 15_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RefreshTrigger {
    Timer,
    TaskCompleted,
    PanelOpened,
    Manual,
}

pub fn due_platforms(
    settings: &Settings,
    tasks: &tokenbar_helper::desktop_tasks::DesktopTaskSnapshot,
    local: Option<&tokenbar_helper::ActivitySnapshot>,
    attempts: &LastAttempts,
    now_ms: i64,
    trigger: RefreshTrigger,
) -> Vec<&'static str> {
    let interval_ms = settings.refresh_seconds.clamp(60, 3600) as i64 * 1000;
    let recent = (now_ms - interval_ms)..=now_ms;
    [
        ("codex", settings.show_codex),
        ("claude", settings.show_claude),
        ("grok", settings.show_grok),
        ("antigravity", settings.show_antigravity),
    ]
    .into_iter()
    .filter_map(|(platform, enabled)| {
        if !enabled {
            return None;
        }
        let last = attempts
            .get(platform)
            .copied()
            .filter(|&t| t <= now_ms)
            .unwrap_or(0);
        match trigger {
            RefreshTrigger::Manual => Some(platform),
            RefreshTrigger::PanelOpened => {
                (now_ms - last >= PANEL_OPEN_QUOTA_COOLDOWN_MS).then_some(platform)
            }
            RefreshTrigger::TaskCompleted => {
                (now_ms - last >= TASK_COMPLETE_QUOTA_COOLDOWN_MS).then_some(platform)
            }
            RefreshTrigger::Timer => {
                if platform == "antigravity" || now_ms - last < interval_ms {
                    return None;
                }
                let running = recent.contains(&tasks.generated_at_ms)
                    && tasks
                        .by_platform
                        .get(platform)
                        .is_some_and(|c| c.running > 0 || c.background > 0);
                let recent_session = local.is_some_and(|s| {
                    s.sessions.iter().any(|session| {
                        session.platform == platform
                            && recent.contains(&session.ended_at_ms)
                            && session.ended_at_ms > last
                    })
                });
                (running || recent_session).then_some(platform)
            }
        }
    })
    .collect()
}

async fn selected(
    enabled: bool,
    read: impl std::future::Future<Output = Result<Quota, String>>,
) -> Option<Result<Quota, String>> {
    if enabled { Some(read.await) } else { None }
}

pub async fn refresh(
    settings: &Settings,
    quotas: &mut Quotas,
    antigravity_accounts: &mut Vec<AccountQuotaEntry>,
    cache_dir: &Path,
    platforms: &[&str],
) {
    let (codex, claude, grok, antigravity) = tokio::join!(
        selected(platforms.contains(&"codex"), codex(settings)),
        selected(platforms.contains(&"claude"), claude(cache_dir)),
        selected(platforms.contains(&"grok"), grok(settings)),
        selected(platforms.contains(&"antigravity"), antigravity(settings)),
    );
    for (name, result) in [("codex", codex), ("claude", claude), ("grok", grok)] {
        match result {
            Some(Ok(quota)) => {
                quotas.insert(name.to_owned(), quota);
            }
            Some(Err(error)) => {
                quotas.entry(name.to_owned()).or_default().error = Some(error);
            }
            None => {}
        }
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    match antigravity {
        Some(Ok(mut quota)) => {
            if let (Some(acct_id), Some(acct_label)) =
                (quota.account_id.clone(), quota.account_label.clone())
            {
                let _ = migrate_legacy_entry_if_needed(
                    cache_dir,
                    antigravity_accounts,
                    quotas,
                    &acct_id,
                    &acct_label,
                );
                let switched = apply_antigravity_account_update(
                    antigravity_accounts,
                    quotas,
                    acct_id.clone(),
                    acct_label.clone(),
                    Some(&quota),
                    None,
                    quota.updated_at_ms.max(now_ms),
                );
                let _ = save_antigravity_accounts(cache_dir, antigravity_accounts);
                if switched {
                    crate::diagnostics::record(
                        "antigravity-account-switched",
                        serde_json::json!({
                            "activeAccountId": acct_id,
                            "accountLabel": acct_label,
                        }),
                    );
                }
            } else {
                if let Some(active) = antigravity_accounts.iter().find(|e| e.is_active) {
                    quota.account_id = Some(active.account_id.clone());
                    quota.account_label = Some(active.account_label.clone());
                }
                quotas.insert("antigravity".to_owned(), quota);
            }
        }
        Some(Err(error)) => {
            if let Some((acct_id, acct_label)) = read_antigravity_account_from_files() {
                let _ = migrate_legacy_entry_if_needed(
                    cache_dir,
                    antigravity_accounts,
                    quotas,
                    &acct_id,
                    &acct_label,
                );
                let switched = apply_antigravity_account_update(
                    antigravity_accounts,
                    quotas,
                    acct_id.clone(),
                    acct_label.clone(),
                    None,
                    Some(&error),
                    now_ms,
                );
                let _ = save_antigravity_accounts(cache_dir, antigravity_accounts);
                if switched {
                    crate::diagnostics::record(
                        "antigravity-account-switched",
                        serde_json::json!({
                            "activeAccountId": acct_id,
                            "accountLabel": acct_label,
                            "quotaError": true,
                        }),
                    );
                }
            } else {
                quotas.entry("antigravity".to_owned()).or_default().error = Some(error);
            }
        }
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_static_scope_and_masks_app_storage_email_with_scope_caching() {
        let dir =
            std::env::temp_dir().join(format!("tokenbar-agy-static-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(dir.join("credential-user-scope"), "u1a4e7cf31fbefe06\n").unwrap();
        std::fs::write(
            dir.join("app_storage.json"),
            r#"{"agy.onboarding.lastLoginUsername":"  SiYuan@Gmail.com "}"#,
        )
        .unwrap();

        let mut cache = None;
        let (id1, label1) = read_antigravity_account_from_dir(&dir, &mut cache).unwrap();
        assert_eq!(id1, "agy_u1a4e7cf31fbefe06");
        assert_eq!(label1, "si***@gmail.com");

        // When credential-user-scope is unchanged, app_storage.json is NOT re-parsed.
        std::fs::write(
            dir.join("app_storage.json"),
            r#"{"agy.onboarding.lastLoginUsername":"other@domain.org"}"#,
        )
        .unwrap();
        let (id_cached, label_cached) =
            read_antigravity_account_from_dir(&dir, &mut cache).unwrap();
        assert_eq!(id_cached, "agy_u1a4e7cf31fbefe06");
        assert_eq!(label_cached, "si***@gmail.com");

        // When credential-user-scope changes, app_storage.json IS re-read once.
        std::fs::write(dir.join("credential-user-scope"), "u9988776655443322").unwrap();
        std::fs::write(
            dir.join("app_storage.json"),
            r#"{"agy.onboarding.lastLoginUsername":"ab@domain.org"}"#,
        )
        .unwrap();
        let (id2, label2) = read_antigravity_account_from_dir(&dir, &mut cache).unwrap();
        assert_eq!(id2, "agy_u9988776655443322");
        assert_eq!(label2, "a***@domain.org");

        // Fallback label when app_storage.json has no valid email.
        std::fs::write(dir.join("credential-user-scope"), "ufedcba9876543210").unwrap();
        let _ = std::fs::remove_file(dir.join("app_storage.json"));
        let (id3, label3) = read_antigravity_account_from_dir(&dir, &mut cache).unwrap();
        assert_eq!(id3, "agy_ufedcba9876543210");
        assert_eq!(label3, "账号 ufedcba");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_accounts_replaces_active_quota_and_migrates_legacy_sha256_profile() {
        let dir = std::env::temp_dir().join(format!("tokenbar-agy-profiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut entries = Vec::new();
        let mut quotas = Quotas::new();

        let quota_a = Quota {
            weekly: Some(Window {
                used_percent: 3.0,
                window_minutes: Some(10_080),
                resets_at_ms: Some(1_800_000_000_000),
            }),
            updated_at_ms: 1_000,
            ..Default::default()
        };
        apply_antigravity_account_update(
            &mut entries,
            &mut quotas,
            "agy_0123456789abcdef".into(),
            "si***@gmail.com".into(),
            Some(&quota_a),
            None,
            1_000,
        );
        std::fs::write(
            dir.join(ANTIGRAVITY_LEDGER_FILE),
            r#"{"version":1,"messages":{"antigravity:conv-1:1":"agy_0123456789abcdef"}}"#,
        )
        .unwrap();

        // Smooth migration from legacy 16-hex SHA256 ID to static scope ID (`agy_u1a4e7cf31fbefe06`)
        assert!(reconcile_antigravity_account_from_files(
            &dir,
            &mut entries,
            &mut quotas,
            "agy_u1a4e7cf31fbefe06".into(),
            "si***@gmail.com".into(),
            1_500,
        ));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].account_id, "agy_u1a4e7cf31fbefe06");
        assert_eq!(
            quotas["antigravity"].account_id.as_deref(),
            Some("agy_u1a4e7cf31fbefe06")
        );
        let ledger_text = std::fs::read_to_string(dir.join(ANTIGRAVITY_LEDGER_FILE)).unwrap();
        assert!(ledger_text.contains("agy_u1a4e7cf31fbefe06"));
        assert!(!ledger_text.contains("agy_0123456789abcdef"));

        // Switching to uncached account B via file watcher clears A's 3% (97% remaining) from live quota while keeping A's cache.
        assert!(reconcile_antigravity_account_from_files(
            &dir,
            &mut entries,
            &mut quotas,
            "agy_u9999888877776666".into(),
            "bo***@gmail.com".into(),
            2_000,
        ));
        assert_eq!(
            quotas["antigravity"].account_id.as_deref(),
            Some("agy_u9999888877776666")
        );
        assert!(quotas["antigravity"].weekly.is_none());

        let reloaded = load_antigravity_accounts(&dir);
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded[0].account_id, "agy_u9999888877776666");
        assert!(reloaded[0].is_active);
        assert_eq!(reloaded[1].account_id, "agy_u1a4e7cf31fbefe06");
        assert!(!reloaded[1].is_active);
        assert_eq!(
            reloaded[1]
                .quota
                .as_ref()
                .unwrap()
                .weekly
                .as_ref()
                .unwrap()
                .resets_at_ms,
            Some(1_800_000_000_000)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_endpoints_rejects_dead_or_unverified_pids_and_parses_https_http_ports() {
        let dir = std::env::temp_dir().join(format!("tokenbar-agy-daemon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(
            dir.join("hub_49325.json"),
            r#"{"pid":44244,"httpsPort":49324,"httpPort":49325,"csrfToken":"11111111-2222-3333-4444-555555555555"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("hub_60000.json"),
            r#"{"pid":99999,"httpsPort":59999,"httpPort":60000,"csrfToken":"deadbeef-dead-beef-dead-beefdeadbeef"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("ls_no_pid.json"),
            r#"{"httpPort":51000,"csrfToken":"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"}"#,
        )
        .unwrap();

        let endpoints = daemon_endpoints_with(&dir, |pid| pid == 44244);
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].pid, 44244);
        assert_eq!(endpoints[0].https_port, Some(49324));
        assert_eq!(endpoints[0].http_port, Some(49325));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn antigravity_quota_never_runs_on_timer_and_respects_event_cooldowns() {
        let settings = Settings::default();
        let mut tasks = tokenbar_helper::desktop_tasks::DesktopTaskSnapshot {
            generated_at_ms: 100_000,
            ..Default::default()
        };
        tasks.by_platform.insert(
            "antigravity".into(),
            tokenbar_helper::desktop_tasks::DesktopPlatformCounts {
                running: 1,
                background: 0,
                unread: 0,
            },
        );
        let mut attempts = LastAttempts::new();

        // Even with an active Antigravity task and zero prior attempts, Timer never queries Antigravity.
        let timer_due = due_platforms(
            &settings,
            &tasks,
            None,
            &attempts,
            100_000,
            RefreshTrigger::Timer,
        );
        assert!(!timer_due.contains(&"antigravity"));

        // TaskCompleted triggers Antigravity and enforces 15s cooldown.
        let completed_due = due_platforms(
            &settings,
            &tasks,
            None,
            &attempts,
            100_000,
            RefreshTrigger::TaskCompleted,
        );
        assert!(completed_due.contains(&"antigravity"));
        attempts.insert("antigravity", 100_000);
        assert!(!due_platforms(
            &settings,
            &tasks,
            None,
            &attempts,
            110_000,
            RefreshTrigger::TaskCompleted,
        )
        .contains(&"antigravity"));
        assert!(due_platforms(
            &settings,
            &tasks,
            None,
            &attempts,
            115_000,
            RefreshTrigger::TaskCompleted,
        )
        .contains(&"antigravity"));

        // PanelOpened enforces 60s cooldown while Manual always refreshes.
        assert!(!due_platforms(
            &settings,
            &tasks,
            None,
            &attempts,
            150_000,
            RefreshTrigger::PanelOpened,
        )
        .contains(&"antigravity"));
        assert!(due_platforms(
            &settings,
            &tasks,
            None,
            &attempts,
            160_000,
            RefreshTrigger::PanelOpened,
        )
        .contains(&"antigravity"));
        assert!(due_platforms(
            &settings,
            &tasks,
            None,
            &attempts,
            105_000,
            RefreshTrigger::Manual,
        )
        .contains(&"antigravity"));
    }
}
