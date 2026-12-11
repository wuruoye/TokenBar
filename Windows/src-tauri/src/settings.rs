use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

fn default_platform_sync_scopes() -> BTreeMap<String, String> {
    BTreeMap::from([("antigravity".to_string(), "account".to_string())])
}

fn default_companion_mode() -> String {
    "taskbar".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Settings {
    pub refresh_seconds: u64,
    pub recent_limit: usize,
    pub theme: String,
    pub show_codex: bool,
    pub show_claude: bool,
    pub show_grok: bool,
    pub show_antigravity: bool,
    pub autostart: bool,
    pub codex_home: String,
    pub claude_home: String,
    pub grok_home: String,
    pub antigravity_home: String,
    pub codex_binary: String,
    pub memory_enabled: bool,
    pub sync_enabled: bool,
    pub sync_endpoint: String,
    pub sync_device_name: String,
    pub sync_all_devices: bool,
    pub taskbar_enabled: bool,
    pub taskbar_platform: String,
    pub taskbar_position: String,
    pub uses_weekday_weekly_pacing: bool,
    pub show_companion: bool,
    pub notify_cache_expiry: bool,
    #[serde(default = "default_platform_sync_scopes")]
    pub platform_sync_scopes: BTreeMap<String, String>,
    #[serde(default = "default_companion_mode")]
    pub companion_mode: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            refresh_seconds: 300,
            recent_limit: 10,
            theme: "system".into(),
            show_codex: true,
            show_claude: true,
            show_grok: true,
            show_antigravity: true,
            autostart: false,
            codex_home: String::new(),
            claude_home: String::new(),
            grok_home: String::new(),
            antigravity_home: String::new(),
            codex_binary: String::new(),
            memory_enabled: false,
            sync_enabled: false,
            sync_endpoint: String::new(),
            sync_device_name: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows".into()),
            sync_all_devices: true,
            taskbar_enabled: true,
            taskbar_platform: "all".into(),
            taskbar_position: "left-inner".into(),
            uses_weekday_weekly_pacing: false,
            show_companion: true,
            notify_cache_expiry: true,
            platform_sync_scopes: default_platform_sync_scopes(),
            companion_mode: default_companion_mode(),
        }
    }
}

impl Settings {
    pub fn is_platform_enabled(&self, platform: &str) -> bool {
        match platform {
            "codex" => self.show_codex,
            "claude" => self.show_claude,
            "grok" => self.show_grok,
            "antigravity" => self.show_antigravity,
            _ => false,
        }
    }

    pub fn first_enabled_platform(&self) -> Option<&'static str> {
        ["codex", "claude", "grok", "antigravity"]
            .into_iter()
            .find(|platform| self.is_platform_enabled(platform))
    }

    pub fn actively_monitors_codex_memory(&self) -> bool {
        self.show_codex && self.memory_enabled
    }

    pub fn effective_sync_scope(&self, platform: &str) -> &str {
        if platform == "antigravity" {
            match self.platform_sync_scopes.get(platform).map(String::as_str) {
                Some("account") | None => return "account",
                Some("local") => return "local",
                Some("all") => {
                    return if self.sync_enabled { "all" } else { "local" };
                }
                Some(_) => return "account",
            }
        }
        if !self.sync_enabled {
            return "local";
        }
        if let Some(scope) = self.platform_sync_scopes.get(platform) {
            if matches!(scope.as_str(), "account" | "local" | "all") {
                return scope.as_str();
            }
        }
        if self.sync_all_devices {
            "all"
        } else {
            "local"
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !["codex", "claude", "grok", "antigravity", "all"].contains(&self.taskbar_platform.as_str())
            || !["left-inner", "left", "right"].contains(&self.taskbar_position.as_str())
        {
            return Err("任务栏显示设置无效。".into());
        }
        if !["taskbar", "floating"].contains(&self.companion_mode.as_str()) {
            return Err("任务提醒展示方式无效。".into());
        }
        for (platform, scope) in &self.platform_sync_scopes {
            if !["codex", "claude", "grok", "antigravity"].contains(&platform.as_str())
                || !["account", "local", "all"].contains(&scope.as_str())
            {
                return Err("平台统计范围设置无效。".into());
            }
        }
        if self.taskbar_enabled
            && self.taskbar_platform != "all"
            && !self.is_platform_enabled(&self.taskbar_platform)
        {
            return Err("请先开启对应平台的显示，再将它放入任务栏。".into());
        }
        if !(60..=3600).contains(&self.refresh_seconds) || !(5..=100).contains(&self.recent_limit) {
            return Err("刷新间隔须为 60–3600 秒，会话数量须为 5–100。".into());
        }
        if !["system", "dark", "light"].contains(&self.theme.as_str()) {
            return Err("无效的主题。".into());
        }
        for path in [&self.codex_home, &self.claude_home, &self.grok_home, &self.antigravity_home] {
            if !path.is_empty() && (!Path::new(path).is_absolute() || !Path::new(path).is_dir()) {
                return Err("数据目录须为存在的绝对路径。".into());
            }
        }
        if !self.codex_binary.is_empty() {
            let path = Path::new(&self.codex_binary);
            if !path.is_absolute()
                || !path.is_file()
                || !path
                    .extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case("exe"))
            {
                return Err("Codex 路径须指向现有的 .exe 文件。".into());
            }
        }
        if self.sync_enabled {
            tokenbar_sync::sync_client::Endpoint::parse(&self.sync_endpoint)
                .map_err(|_| "同步地址须为 HTTPS 服务地址；本机回环地址可使用 HTTP。")?;
            tokenbar_sync::config::tokenbar_sync_device_name(&self.sync_device_name)
                .map_err(|_| "设备名称无效。")?;
        }
        Ok(())
    }

    pub fn root(&self, platform: &str) -> PathBuf {
        let (custom, key, name) = match platform {
            "claude" => (&self.claude_home, "CLAUDE_CONFIG_DIR", ".claude"),
            "grok" => (&self.grok_home, "GROK_HOME", ".grok"),
            "antigravity" => (&self.antigravity_home, "ANTIGRAVITY_HOME", ".gemini/antigravity"),
            _ => (&self.codex_home, "CODEX_HOME", ".codex"),
        };
        if !custom.is_empty() {
            return PathBuf::from(custom);
        }
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| user_home().join(name))
    }
}

pub fn user_home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

pub fn load(dir: &Path) -> Result<Settings, String> {
    let path = dir.join("settings.json");
    if !path.exists() {
        return Ok(Settings::default());
    }
    let bytes = std::fs::read(&path).map_err(|_| "无法读取设置文件。")?;
    let raw: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| "设置文件格式无效。")?;
    let needs_migration = raw
        .as_object()
        .is_some_and(|obj| !obj.contains_key("companionMode"));
    let mut settings: Settings =
        serde_json::from_value(raw).map_err(|_| "设置文件格式无效。")?;
    if needs_migration {
        settings.taskbar_position = "left-inner".into();
        settings.companion_mode = "taskbar".into();
        settings
            .platform_sync_scopes
            .entry("antigravity".into())
            .or_insert_with(|| "account".into());
        let _ = save(dir, &settings);
        crate::diagnostics::record(
            "settings-migrated-companion-mode",
            serde_json::json!({
                "taskbarPosition": &settings.taskbar_position,
                "companionMode": &settings.companion_mode,
            }),
        );
    }
    // Paths can become unavailable between launches. Validate those when saving.
    Ok(settings)
}

/// Import sync configuration created inside the Codex packaged-app cache when
/// the unpackaged Windows client is launched from Explorer. Windows can give a
/// packaged parent and an unpackaged child different LocalAppData views even
/// though both paths print the same. Only migrate when the target has no sync
/// credential, so an explicit target configuration always wins.
pub fn migrate_from_packaged_peer(dir: &Path) {
    let target = match load(dir) {
        Ok(value) => value,
        Err(_) => return,
    };
    if target.sync_enabled && crate::sync::has_token(dir) {
        return;
    }
    let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else {
        return;
    };
    let packages = local.join("Packages");
    let Ok(entries) = fs::read_dir(packages) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("OpenAI.Codex_") {
            continue;
        }
        let source_dir = entry
            .path()
            .join("LocalCache")
            .join("Local")
            .join("com.wuruoye.tokenbar.windows");
        let Ok(source) = load(&source_dir) else {
            continue;
        };
        if !source.sync_enabled || !crate::sync::has_token(&source_dir) {
            continue;
        }
        let mut merged = target.clone();
        merged.sync_enabled = true;
        merged.sync_endpoint = source.sync_endpoint;
        merged.sync_device_name = source.sync_device_name;
        merged.sync_all_devices = source.sync_all_devices;
        let mut copied = true;
        for file in ["sync-token.protected", "device.json", "sync-state.protected"] {
            if let Err(error) = copy_file(&source_dir.join(file), &dir.join(file)) {
                crate::diagnostics::record(
                    "sync-migration-failed",
                    serde_json::json!({"step":file,"error":error.to_string()}),
                );
                copied = false;
                break;
            }
        }
        if !copied {
            continue;
        }
        if let Err(error) = save(dir, &merged) {
            crate::diagnostics::record(
                "sync-migration-failed",
                serde_json::json!({"step":"settings","error":error}),
            );
            continue;
        }
        crate::diagnostics::record("sync-migration-complete", serde_json::json!({}));
        break;
    }
}

fn copy_file(source: &Path, target: &Path) -> std::io::Result<()> {
    let bytes = fs::read(source)?;
    if bytes.len() > 64 * 1024 * 1024 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "sync migration file exceeds 64 MiB",
        ));
    }
    let temp = target.with_extension(format!("migrate-{}.tmp", std::process::id()));
    fs::write(&temp, bytes)?;
    fs::rename(temp, target)
}

pub fn save(dir: &Path, settings: &Settings) -> Result<(), String> {
    let data = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir).map_err(|_| "无法创建设置目录。")?;
    let temp = dir.join("settings.tmp");
    std::fs::write(&temp, data).map_err(|_| "无法写入设置。")?;
    std::fs::rename(temp, dir.join("settings.json")).map_err(|_| "无法保存设置。".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_legacy_settings_once_and_preserves_subsequent_edits() {
        let dir = std::env::temp_dir().join(format!("tokenbar-settings-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("settings.json"),
            r#"{"taskbarPosition":"right","syncEnabled":true,"syncAllDevices":true}"#,
        )
        .unwrap();

        let migrated = load(&dir).unwrap();
        assert_eq!(migrated.taskbar_position, "left-inner");
        assert_eq!(migrated.companion_mode, "taskbar");
        assert_eq!(migrated.effective_sync_scope("antigravity"), "account");
        assert_eq!(migrated.effective_sync_scope("codex"), "all");

        let mut edited = migrated;
        edited.taskbar_position = "right".into();
        edited.companion_mode = "floating".into();
        edited.platform_sync_scopes.insert("antigravity".into(), "all".into());
        edited.platform_sync_scopes.insert("codex".into(), "local".into());
        save(&dir, &edited).unwrap();

        let reloaded = load(&dir).unwrap();
        assert_eq!(reloaded.taskbar_position, "right");
        assert_eq!(reloaded.companion_mode, "floating");
        assert_eq!(reloaded.effective_sync_scope("antigravity"), "all");
        assert_eq!(reloaded.effective_sync_scope("codex"), "local");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_companion_mode_and_platform_scopes() {
        let mut settings = Settings::default();
        assert!(settings.validate().is_ok());
        assert_eq!(settings.effective_sync_scope("antigravity"), "account");

        settings.platform_sync_scopes.insert("antigravity".into(), "local".into());
        assert!(settings.validate().is_ok());
        assert_eq!(settings.effective_sync_scope("antigravity"), "local");

        settings.companion_mode = "invalid".into();
        assert!(settings.validate().is_err());

        settings.companion_mode = "taskbar".into();
        settings.platform_sync_scopes.insert("unknown".into(), "local".into());
        assert!(settings.validate().is_err());

        settings.platform_sync_scopes.clear();
        settings.platform_sync_scopes.insert("antigravity".into(), "bad".into());
        assert!(settings.validate().is_err());
    }
}
