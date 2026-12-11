use serde::{Deserialize, Serialize};
use std::path::Path;
use tokenbar_helper::ActivitySnapshot;
use zeroize::{Zeroize, Zeroizing};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Remote {
    pub device_id: String,
    pub device_name: String,
    pub snapshot: ActivitySnapshot,
}

#[cfg(windows)]
pub(super) fn crypt(input: &[u8], protect: bool) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        },
    };
    if input.is_empty() || input.len() > 65 * 1024 * 1024 {
        return Err("同步凭据大小无效。".into());
    }
    let source = CRYPT_INTEGER_BLOB {
        cbData: input.len() as u32,
        pbData: input.as_ptr() as *mut _,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // DPAPI binds the encrypted token to the current Windows user.
    unsafe {
        let ok = if protect {
            CryptProtectData(
                &source,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &source,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err("Windows 无法保护或解密同步凭据。".into());
        }
        let bytes = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let copy = bytes.to_vec();
        bytes.zeroize();
        LocalFree(output.pbData.cast());
        Ok(copy)
    }
}
#[cfg(not(windows))]
pub(super) fn crypt(_: &[u8], _: bool) -> Result<Vec<u8>, String> {
    Err("同步凭据存储需要 Windows DPAPI。".into())
}

pub fn save_token(dir: &Path, token: String) -> Result<(), String> {
    let token = Zeroizing::new(token);
    if !(32..=512).contains(&token.len())
        || !token.is_ascii()
        || token.chars().any(char::is_whitespace)
    {
        return Err("同步访问令牌须为 32–512 个不含空白的 ASCII 字符。".into());
    }
    let protected = crypt(token.as_bytes(), true)?;
    let temp = dir.join("sync-token.tmp");
    std::fs::write(&temp, protected).map_err(|_| "无法保存同步凭据。")?;
    std::fs::rename(temp, dir.join("sync-token.protected")).map_err(|_| "无法保存同步凭据。".into())
}
pub fn has_token(dir: &Path) -> bool {
    dir.join("sync-token.protected").is_file()
}

fn totals_tokens(totals: &tokenbar_helper::ActivityTotals) -> i64 {
    let t = &totals.tokens;
    t.input
        .saturating_add(t.output)
        .saturating_add(t.cache_read)
        .saturating_add(t.cache_write)
        .saturating_add(t.reasoning)
}

fn compatible_remote_snapshots<'a>(
    local: &'a ActivitySnapshot,
    remotes: &'a [Remote],
    latest_day: Option<&str>,
) -> Vec<&'a ActivitySnapshot> {
    let Some(latest_day) = latest_day else {
        return Vec::new();
    };
    let mut newest_by_device: std::collections::BTreeMap<String, &'a Remote> =
        std::collections::BTreeMap::new();
    for remote in remotes {
        let key = remote.device_id.to_ascii_lowercase();
        let replace = newest_by_device
            .get(&key)
            .is_none_or(|prev| remote.snapshot.generated_at_ms > prev.snapshot.generated_at_ms);
        if replace {
            newest_by_device.insert(key, remote);
        }
    }
    newest_by_device
        .into_values()
        .map(|remote| &remote.snapshot)
        .filter(|snapshot| {
            snapshot.schema_version > 0
                && snapshot.timezone == local.timezone
                && snapshot.days.iter().map(|day| day.date.as_str()).max() == Some(latest_day)
        })
        .collect()
}

pub fn displayed_today(dashboard: &crate::Dashboard, platform: &str) -> Option<i64> {
    let local = dashboard.snapshot.as_ref()?;
    let latest = local.days.iter().map(|day| day.date.as_str()).max();
    let scope = dashboard.settings.effective_sync_scope(platform);

    if platform == "antigravity" && scope == "account" {
        let active_id = dashboard
            .quotas
            .get("antigravity")
            .and_then(|q| q.account_id.as_deref())
            .or_else(|| {
                local
                    .sources
                    .iter()
                    .find(|s| s.platform == "antigravity")
                    .and_then(|s| s.active_account_id.as_deref())
            })
            .map(str::trim)
            .filter(|id| !id.is_empty());

        if let Some(active_id) = active_id {
            let mut found = false;
            let mut sum = 0i64;
            if let Some(local_source) = local.sources.iter().find(|s| s.platform == platform) {
                found = true;
                if local_source.accounts.is_empty() {
                    sum = sum.saturating_add(totals_tokens(&local_source.today));
                } else if let Some(acct) = local_source
                    .accounts
                    .iter()
                    .find(|a| a.account_id == active_id)
                {
                    sum = sum.saturating_add(totals_tokens(&acct.today));
                }
            }
            if dashboard.settings.sync_enabled {
                for remote in
                    compatible_remote_snapshots(local, &dashboard.remote_snapshots, latest)
                {
                    if let Some(remote_source) =
                        remote.sources.iter().find(|s| s.platform == platform)
                    {
                        if let Some(acct) = remote_source
                            .accounts
                            .iter()
                            .find(|a| a.account_id == active_id)
                        {
                            found = true;
                            sum = sum.saturating_add(totals_tokens(&acct.today));
                        }
                    }
                }
            }
            return found.then_some(sum);
        }
    }

    let mut snapshots = vec![local];
    if scope == "all" && dashboard.settings.sync_enabled {
        snapshots.extend(compatible_remote_snapshots(
            local,
            &dashboard.remote_snapshots,
            latest,
        ));
    }
    let totals: Vec<_> = snapshots
        .iter()
        .filter_map(|snapshot| snapshot.sources.iter().find(|s| s.platform == platform))
        .collect();
    if totals.is_empty() {
        return None;
    }
    Some(
        totals
            .into_iter()
            .fold(0i64, |sum, source| sum.saturating_add(totals_tokens(&source.today))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{quota::Quota, settings::Settings, Dashboard};
    use tokenbar_helper::{
        desktop_tasks::DesktopTaskSnapshot, AccountActivitySnapshot, ActivitySourceSnapshot,
        ActivityTotals, DailySummary, TokenBreakdown, SCHEMA_VERSION,
    };

    fn totals(tokens: i64) -> ActivityTotals {
        ActivityTotals {
            tokens: TokenBreakdown {
                input: tokens,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            ..Default::default()
        }
    }

    fn day(date: &str, tokens: i64) -> DailySummary {
        DailySummary {
            date: date.into(),
            tokens: TokenBreakdown {
                input: tokens,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            cost_usd: 0.0,
            average_generation_tokens_per_second: None,
            generation_metrics: None,
            average_time_to_first_token_ms: None,
            first_token_sample_count: 0,
            request_count: 1,
            session_count: 1,
            models: Vec::new(),
        }
    }

    fn snapshot_with_agy(
        total: i64,
        active_account_id: Option<&str>,
        accounts: Vec<(&str, i64)>,
    ) -> ActivitySnapshot {
        ActivitySnapshot {
            schema_version: SCHEMA_VERSION,
            generated_at_ms: 1_795_860_000_000,
            timezone: "UTC".into(),
            today: totals(total),
            range_totals: None,
            weekly_since_reset: None,
            sessions: Vec::new(),
            days: vec![day("2026-11-28", total)],
            sources: vec![ActivitySourceSnapshot {
                platform: "antigravity".into(),
                today: totals(total),
                range_totals: None,
                weekly_since_reset: None,
                days: vec![day("2026-11-28", total)],
                active_account_id: active_account_id.map(str::to_string),
                accounts: accounts
                    .into_iter()
                    .map(|(id, t)| AccountActivitySnapshot {
                        account_id: id.into(),
                        account_label: format!("{id}@example.com"),
                        today: totals(t),
                        range_totals: None,
                        weekly_since_reset: None,
                        days: vec![day("2026-11-28", t)],
                    })
                    .collect(),
            }],
            memory_usage: None,
            pricing_catalog: None,
        }
    }

    #[test]
    fn displayed_today_merges_same_account_and_isolates_other_accounts_and_legacy_remotes() {
        let mut settings = Settings::default();
        settings.sync_enabled = true;
        let mut quotas = crate::quota::Quotas::new();
        quotas.insert(
            "antigravity".into(),
            Quota {
                account_id: Some("agy_acct_a".into()),
                account_label: Some("al***@gmail.com".into()),
                ..Default::default()
            },
        );

        let mut dashboard = Dashboard {
            settings,
            snapshot: Some(snapshot_with_agy(
                1_500,
                Some("agy_acct_a"),
                vec![("agy_acct_a", 1_000), ("agy_acct_b", 500)],
            )),
            quotas,
            refreshing: false,
            error: None,
            memory_status: String::new(),
            remote_snapshots: vec![
                // Same account on Mac -> merged (+700)
                Remote {
                    device_id: "mac-same".into(),
                    device_name: "MacBook".into(),
                    snapshot: snapshot_with_agy(
                        700,
                        Some("agy_acct_a"),
                        vec![("agy_acct_a", 700)],
                    ),
                },
                // Different account on Linux -> isolated
                Remote {
                    device_id: "linux-diff".into(),
                    device_name: "Linux".into(),
                    snapshot: snapshot_with_agy(
                        9_000,
                        Some("agy_acct_b"),
                        vec![("agy_acct_b", 9_000)],
                    ),
                },
                // Unupgraded legacy client without accounts -> isolated
                Remote {
                    device_id: "legacy-win".into(),
                    device_name: "OldPC".into(),
                    snapshot: snapshot_with_agy(4_000, None, Vec::new()),
                },
            ],
            sync_status: String::new(),
            desktop_tasks: DesktopTaskSnapshot::default(),
        };

        // Default "account" scope: 1_000 (local A) + 700 (remote Mac A) = 1_700.
        assert_eq!(displayed_today(&dashboard, "antigravity"), Some(1_700));

        // Switch local active account to B: 500 (local B) + 9_000 (remote Linux B) = 9_500.
        dashboard.quotas.get_mut("antigravity").unwrap().account_id = Some("agy_acct_b".into());
        assert_eq!(displayed_today(&dashboard, "antigravity"), Some(9_500));

        // "local" scope sums all local accounts on this machine (1_500), ignoring remotes.
        dashboard
            .settings
            .platform_sync_scopes
            .insert("antigravity".into(), "local".into());
        assert_eq!(displayed_today(&dashboard, "antigravity"), Some(1_500));

        // "all" scope sums local + all compatible remotes (1_500 + 700 + 9_000 + 4_000 = 15_200).
        dashboard
            .settings
            .platform_sync_scopes
            .insert("antigravity".into(), "all".into());
        assert_eq!(displayed_today(&dashboard, "antigravity"), Some(15_200));
    }
}
